//! Direct `tokio::net` Local IPC server & client with 4-byte BE length-prefixed
//! JSON-RPC 2.0 framing (16 MiB cap), mandatory `ipc.hello` handshake (500 ms
//! timeout), and server push notifications.

use crate::host::lock::{canonical_project_root, read_ipc_metadata};
use crate::host::{
    HostError, HostKind, IPC_HANDSHAKE_TIMEOUT, IPC_PROTOCOL_VERSION, MAX_IPC_FRAME_LEN,
    PIPE_BUSY_RETRY_DEADLINE,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::codec::{Framed, LengthDelimitedCodec};
use tracing::debug;

#[cfg(windows)]
use crate::host::security_win::UserOnlySecurityAttributes;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions};

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

const ERROR_CODE_VERSION_MISMATCH: i64 = -32001;
#[cfg(windows)]
const WIN_ERROR_PIPE_BUSY: i32 = 231;

/// Handshake payload exchanged via `ipc.hello` on every new Local IPC connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcHello {
    pub protocol_version: u32,
    pub project_root: String,
    pub host_kind: HostKind,
    pub pid: u32,
    pub hirn_version: String,
}

/// Server-side notification subscription state per connection.
#[derive(Debug, Default)]
pub struct ConnectionSubscription {
    pub data_methods: Option<Vec<String>>,
    pub data_doc: Option<String>,
    pub sync_events: bool,
}

impl ConnectionSubscription {
    /// Check whether a `data.subscription.event` notification matches this connection's filter.
    pub fn matches_data_notification(&self, notification: &Value) -> bool {
        let Some(ref methods) = self.data_methods else {
            return false;
        };
        let Some(event) = notification.get("params").and_then(|p| p.get("event")) else {
            return false;
        };
        if let Some(ref doc_filter) = self.data_doc {
            let doc_match = event
                .get("doc_path")
                .and_then(Value::as_str)
                .is_some_and(|p| p == doc_filter)
                || event
                    .get("handles")
                    .and_then(Value::as_array)
                    .is_some_and(|hs| {
                        hs.iter().any(|h| {
                            h.get("doc_path").and_then(Value::as_str) == Some(doc_filter.as_str())
                        })
                    });
            if !doc_match {
                return false;
            }
        }
        let op = event.get("operation").and_then(Value::as_str).unwrap_or("");
        methods.is_empty()
            || methods.iter().any(|m| {
                m == "*"
                    || m == "data.query"
                    || m.ends_with(op)
                    || (op == "externalEdit" && m == "data.mutate")
                    || (op == "remoteUpdate" && m == "data.mutate")
                    || (op == "schemaReloaded" && m == "data.query")
            })
    }
}

/// Boxed `Send` future returned by [`IpcRequestHandler::handle_request`].
pub type RpcHandlerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Value, (i64, String)>> + Send + 'a>>;

/// Handler invoked by [`IpcServer`] for each post-handshake JSON-RPC 2.0 request.
pub trait IpcRequestHandler: Send + Sync + 'static {
    fn handle_request<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        sub: &'a mut ConnectionSubscription,
    ) -> RpcHandlerFuture<'a>;

    fn subscribe_data_events(&self) -> Option<broadcast::Receiver<Value>> {
        None
    }

    fn subscribe_sync_events(&self) -> Option<broadcast::Receiver<Value>> {
        None
    }
}

/// Unified platform-native Local IPC stream implementing `AsyncRead + AsyncWrite`.
enum LocalStream {
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(windows)]
    PipeServer(NamedPipeServer),
    #[cfg(windows)]
    PipeClient(NamedPipeClient),
}

impl AsyncRead for LocalStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for LocalStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

fn ipc_codec() -> LengthDelimitedCodec {
    LengthDelimitedCodec::builder()
        .length_field_length(4)
        .big_endian()
        .max_frame_length(MAX_IPC_FRAME_LEN)
        .new_codec()
}

/// Cross-platform Local IPC server bound to a single Project endpoint.
pub struct IpcServer {
    endpoint: String,
    #[cfg(unix)]
    socket_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Bind and start serving on `endpoint` with the current [`IPC_PROTOCOL_VERSION`].
    ///
    /// **Caller invariant:** MUST hold `.hirn/host.lock` for this Project before
    /// calling `bind` (on Unix, stale `.sock` cleanup runs on `ECONNREFUSED`).
    pub fn bind(
        endpoint: String,
        canonical_root: PathBuf,
        host_kind: HostKind,
        handler: Arc<dyn IpcRequestHandler>,
    ) -> io::Result<Self> {
        Self::bind_with_protocol_version(
            endpoint,
            canonical_root,
            host_kind,
            IPC_PROTOCOL_VERSION,
            handler,
        )
    }

    /// Bind with an explicit `protocol_version` (useful for version-skew tests).
    pub fn bind_with_protocol_version(
        endpoint: String,
        canonical_root: PathBuf,
        host_kind: HostKind,
        protocol_version: u32,
        handler: Arc<dyn IpcRequestHandler>,
    ) -> io::Result<Self> {
        let hello = IpcHello {
            protocol_version,
            project_root: crate::host::lock::display_canonical_path(&canonical_root),
            host_kind,
            pid: std::process::id(),
            hirn_version: env!("CARGO_PKG_VERSION").to_string(),
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let socket_path = PathBuf::from(&endpoint);
            let parent = socket_path.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent directory")
            })?;
            let uid = crate::host::lock::current_uid();
            crate::host::lock::ensure_private_socket_dir(parent, uid)?;

            // Clean up stale Unix `.sock` on ECONNREFUSED strictly while holding host.lock.
            if socket_path.exists() {
                match std::os::unix::net::UnixStream::connect(&socket_path) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            format!("live socket already bound at {}", socket_path.display()),
                        ));
                    }
                    Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(&socket_path)?;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }

            let listener = UnixListener::bind(&socket_path)?;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

            let task = tokio::spawn(run_unix_accept_loop(
                listener,
                hello,
                handler,
                shutdown_rx,
            ));
            Ok(Self {
                endpoint,
                socket_path,
                shutdown_tx,
                accept_task: Some(task),
            })
        }

        #[cfg(windows)]
        {
            let sa = UserOnlySecurityAttributes::current_user_only()?;
            // First instance uses FILE_FLAG_FIRST_PIPE_INSTANCE and PIPE_REJECT_REMOTE_CLIENTS.
            // Call reject_remote_clients(true) AFTER pipe_mode(PipeMode::Byte) defensively.
            // SAFETY: `sa.as_raw_ptr()` remains valid for the duration of this synchronous call.
            let first_server = unsafe {
                ServerOptions::new()
                    .pipe_mode(PipeMode::Byte)
                    .first_pipe_instance(true)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(&endpoint, sa.as_raw_ptr())?
            };

            let pipe_name = endpoint.clone();
            let task = tokio::spawn(run_windows_accept_loop(
                pipe_name,
                first_server,
                sa,
                hello,
                handler,
                shutdown_rx,
            ));
            Ok(Self {
                endpoint,
                shutdown_tx,
                accept_task: Some(task),
            })
        }
    }

    /// Return the bound OS endpoint string.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Stop accepting new connections and shut down the accept loop cleanly.
    pub async fn shutdown(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            task.abort();
            let _ = task.await;
        }
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(unix)]
async fn run_unix_accept_loop(
    listener: UnixListener,
    hello: IpcHello,
    handler: Arc<dyn IpcRequestHandler>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let h = hello.clone();
                        let handler = Arc::clone(&handler);
                        tokio::spawn(async move {
                            let _ = handle_server_connection(LocalStream::Unix(stream), h, handler).await;
                        });
                    }
                    Err(err) => {
                        debug!(%err, "Unix IPC accept error");
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
async fn run_windows_accept_loop(
    pipe_name: String,
    mut server: NamedPipeServer,
    sa: UserOnlySecurityAttributes,
    hello: IpcHello,
    handler: Arc<dyn IpcRequestHandler>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            connected = server.connect() => {
                if let Err(err) = connected {
                    debug!(%err, "Windows named pipe accept error");
                    break;
                }
                let conn = server;
                // Rollover-before-spawn: create the next listening instance BEFORE
                // spawning the connected client task to prevent ERROR_FILE_NOT_FOUND gaps.
                // SAFETY: `sa` outlives this loop and its descriptor is immutable.
                let next = unsafe {
                    ServerOptions::new()
                        .pipe_mode(PipeMode::Byte)
                        .first_pipe_instance(false)
                        .reject_remote_clients(true)
                        .create_with_security_attributes_raw(&pipe_name, sa.as_raw_ptr())
                };
                match next {
                    Ok(instance) => server = instance,
                    Err(err) => {
                        debug!(%err, "failed creating rollover named pipe instance");
                        break;
                    }
                }
                let h = hello.clone();
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = handle_server_connection(LocalStream::PipeServer(conn), h, handler).await;
                });
            }
        }
    }
}

async fn handle_server_connection(
    stream: LocalStream,
    server_hello: IpcHello,
    handler: Arc<dyn IpcRequestHandler>,
) -> io::Result<()> {
    let framed = Framed::new(stream, ipc_codec());
    let (mut sink, mut reader) = framed.split::<tokio_util::bytes::Bytes>();

    // Mandatory ipc.hello handshake within 500 ms.
    let first_frame = tokio::time::timeout(IPC_HANDSHAKE_TIMEOUT, reader.next())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ipc.hello handshake timed out"))?;
    let Some(Ok(bytes)) = first_frame else {
        return Ok(());
    };
    let req: Value = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    if method != "ipc.hello" {
        let resp = jsonrpc_error(id, -32600, "first IPC request must be ipc.hello");
        sink.send(serde_json::to_vec(&resp)?.into()).await?;
        return Ok(());
    }
    let client_version = req
        .get("params")
        .and_then(|p| p.get("protocol_version"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    if client_version != server_hello.protocol_version {
        let msg = format!(
            "IPC protocol version mismatch: running {} host (PID {}) speaks v{}, client requires v{} — restart host or upgrade CLI",
            server_hello.host_kind,
            server_hello.pid,
            server_hello.protocol_version,
            client_version
        );
        let resp = jsonrpc_error(id, ERROR_CODE_VERSION_MISMATCH, &msg);
        sink.send(serde_json::to_vec(&resp)?.into()).await?;
        let _ = sink.flush().await;
        return Ok(());
    }
    let hello_resp = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": server_hello,
    });
    sink.send(serde_json::to_vec(&hello_resp)?.into()).await?;
    debug!(client_version, host_kind = %server_hello.host_kind, "IPC client handshake accepted");

    // Dedicated writer task serializes responses and pushed notifications cleanly.
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if sink.send(frame.into()).await.is_err() {
                break;
            }
        }
    });

    let sub = Arc::new(Mutex::new(ConnectionSubscription::default()));
    let mut data_rx = handler.subscribe_data_events();
    let mut sync_rx = handler.subscribe_sync_events();

    let data_forwarder = data_rx.take().map(|mut rx| {
        let tx = out_tx.clone();
        let sub = Arc::clone(&sub);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        let matched = sub.lock().await.matches_data_notification(&notif);
                        if matched
                            && let Ok(bytes) = serde_json::to_vec(&notif)
                            && tx.send(bytes).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    });

    let sync_forwarder = sync_rx.take().map(|mut rx| {
        let tx = out_tx.clone();
        let sub = Arc::clone(&sub);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        let enabled = sub.lock().await.sync_events;
                        if enabled
                            && let Ok(bytes) = serde_json::to_vec(&notif)
                            && tx.send(bytes).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    });

    // Dispatch requests concurrently so heavy spawn_blocking work (e.g. data.rebuild)
    // never blocks concurrent fast calls (e.g. sync.status).
    while let Some(frame_res) = reader.next().await {
        let bytes = match frame_res {
            Ok(b) => b,
            Err(err) => {
                debug!(%err, "IPC read error");
                break;
            }
        };
        let req: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(err) => {
                let resp = jsonrpc_error(None, -32700, &err.to_string());
                if let Ok(b) = serde_json::to_vec(&resp) {
                    let _ = out_tx.send(b).await;
                }
                continue;
            }
        };
        let id = req.get("id").cloned();
        let Some(method) = req.get("method").and_then(Value::as_str).map(str::to_string) else {
            let resp = jsonrpc_error(id, -32600, "missing method");
            if let Ok(b) = serde_json::to_vec(&resp) {
                let _ = out_tx.send(b).await;
            }
            continue;
        };
        let params = req.get("params").cloned().unwrap_or(Value::Null);
        debug!(%method, "IPC request received");
        let handler = Arc::clone(&handler);
        let out_tx = out_tx.clone();
        let sub = Arc::clone(&sub);
        tokio::spawn(async move {
            let mut local_sub = ConnectionSubscription::default();
            let result = {
                // Only lock sub briefly for subscription updates; snapshot current sub.
                if matches!(
                    method.as_str(),
                    "data.subscribe" | "data.unsubscribe" | "sync.subscribe" | "sync.unsubscribe"
                ) {
                    let mut guard = sub.lock().await;
                    handler.handle_request(&method, params, &mut guard).await
                } else {
                    handler
                        .handle_request(&method, params, &mut local_sub)
                        .await
                }
            };
            if let Some(req_id) = id {
                let resp = match result {
                    Ok(val) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": val,
                    }),
                    Err((code, msg)) => jsonrpc_error(Some(req_id), code, &msg),
                };
                if let Ok(b) = serde_json::to_vec(&resp) {
                    let _ = out_tx.send(b).await;
                }
            }
        });
    }

    debug!("IPC client disconnected");
    if let Some(t) = data_forwarder {
        t.abort();
    }
    if let Some(t) = sync_forwarder {
        t.abort();
    }
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

fn jsonrpc_error(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

/// Async Local IPC client with `ipc.hello` version check and notification demux.
#[derive(Clone)]
pub struct IpcClient {
    server_hello: IpcHello,
    out_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    next_id: Arc<AtomicI64>,
    notifications_tx: broadcast::Sender<Value>,
    _reader_task: Arc<AbortOnDrop>,
    _writer_task: Arc<AbortOnDrop>,
}

struct AbortOnDrop(JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl IpcClient {
    /// Connect to a Project's derived Local IPC endpoint and complete the
    /// mandatory `ipc.hello` handshake within [`IPC_HANDSHAKE_TIMEOUT`].
    pub async fn connect_project(project_root: &Path) -> Result<Self, HostError> {
        let canonical = canonical_project_root(project_root)?;
        let endpoint = crate::host::lock::derive_endpoint_from_canonical(&canonical)?;
        Self::connect(&endpoint, &canonical).await
    }

    /// Connect directly to `endpoint` for `canonical_root` with `ERROR_PIPE_BUSY`
    /// retry (Windows) and mandatory `ipc.hello` validation.
    pub async fn connect(endpoint: &str, canonical_root: &Path) -> Result<Self, HostError> {
        let hirn_dir = canonical_root.join(".hirn");
        let stream = connect_raw_stream(endpoint, &hirn_dir).await?;
        let framed = Framed::new(stream, ipc_codec());
        let (mut sink, mut reader) = framed.split::<tokio_util::bytes::Bytes>();

        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "ipc.hello",
            "params": {
                "protocol_version": IPC_PROTOCOL_VERSION,
                "project_root": crate::host::lock::display_canonical_path(canonical_root),
                "hirn_version": env!("CARGO_PKG_VERSION"),
            }
        });

        let meta_hint = read_ipc_metadata(&hirn_dir);
        let (hint_kind, hint_pid) = meta_hint
            .as_ref()
            .map(|m| (m.host_kind.to_string(), m.pid))
            .unwrap_or_else(|| ("unknown".to_string(), 0));

        let handshake = async {
            let bytes = serde_json::to_vec(&hello_req)?;
            sink.send(bytes.into()).await?;
            let frame = reader
                .next()
                .await
                .ok_or(HostError::ConnectionClosed)?
                .map_err(HostError::Io)?;
            let resp: Value = serde_json::from_slice(&frame)?;
            Ok::<Value, HostError>(resp)
        };

        let resp = tokio::time::timeout(IPC_HANDSHAKE_TIMEOUT, handshake)
            .await
            .map_err(|_| HostError::HostTimeout {
                host_kind: hint_kind.clone(),
                pid: hint_pid,
                timeout_ms: IPC_HANDSHAKE_TIMEOUT.as_millis() as u64,
            })??;

        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("handshake rejected")
                .to_string();
            if code == ERROR_CODE_VERSION_MISMATCH {
                return Err(HostError::VersionMismatch {
                    host_kind: hint_kind,
                    pid: hint_pid,
                    host_version: 0,
                    client_version: IPC_PROTOCOL_VERSION,
                });
            }
            return Err(HostError::Rpc { code, message: msg });
        }

        let result = resp
            .get("result")
            .cloned()
            .ok_or_else(|| HostError::Protocol("ipc.hello missing result".into()))?;
        let server_hello: IpcHello = serde_json::from_value(result)?;
        if server_hello.protocol_version != IPC_PROTOCOL_VERSION {
            return Err(HostError::VersionMismatch {
                host_kind: server_hello.host_kind.to_string(),
                pid: server_hello.pid,
                host_version: server_hello.protocol_version,
                client_version: IPC_PROTOCOL_VERSION,
            });
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (notifications_tx, _) = broadcast::channel(256);

        let writer_task = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if sink.send(frame.into()).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let notif_tx = notifications_tx.clone();
        let reader_task = tokio::spawn(async move {
            while let Some(Ok(frame)) = reader.next().await {
                let Ok(val) = serde_json::from_slice::<Value>(&frame) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(Value::as_i64) {
                    if let Some(tx) = pending_reader.lock().await.remove(&id) {
                        let _ = tx.send(val);
                    }
                } else {
                    let _ = notif_tx.send(val);
                }
            }
            // Fail all in-flight waiters on disconnect.
            pending_reader.lock().await.clear();
        });

        Ok(Self {
            server_hello,
            out_tx,
            pending,
            next_id: Arc::new(AtomicI64::new(1)),
            notifications_tx,
            _reader_task: Arc::new(AbortOnDrop(reader_task)),
            _writer_task: Arc::new(AbortOnDrop(writer_task)),
        })
    }

    /// Return the validated server handshake info.
    pub fn server_hello(&self) -> &IpcHello {
        &self.server_hello
    }

    /// Subscribe to server-pushed JSON-RPC 2.0 notifications.
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<Value> {
        self.notifications_tx.subscribe()
    }

    /// Invoke a JSON-RPC 2.0 method on the connected host.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, HostError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let bytes = serde_json::to_vec(&req)?;
        if self.out_tx.send(bytes).await.is_err() {
            self.pending.lock().await.remove(&id);
            return Err(HostError::ConnectionClosed);
        }

        let resp = rx.await.map_err(|_| HostError::ConnectionClosed)?;
        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("IPC RPC error")
                .to_string();
            return Err(HostError::Rpc { code, message });
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Invoke a JSON-RPC 2.0 method with an explicit timeout.
    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HostError> {
        tokio::time::timeout(timeout, self.call(method, params))
            .await
            .map_err(|_| HostError::HostTimeout {
                host_kind: self.server_hello.host_kind.to_string(),
                pid: self.server_hello.pid,
                timeout_ms: timeout.as_millis() as u64,
            })?
    }
}

async fn connect_raw_stream(endpoint: &str, _hirn_dir: &Path) -> Result<LocalStream, HostError> {
    #[cfg(unix)]
    {
        match UnixStream::connect(endpoint).await {
            Ok(s) => Ok(LocalStream::Unix(s)),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Err(HostError::NotRunning {
                    endpoint: endpoint.to_string(),
                })
            }
            Err(err) => Err(HostError::Io(err)),
        }
    }

    #[cfg(windows)]
    {
        let deadline = Instant::now() + PIPE_BUSY_RETRY_DEADLINE;
        let mut backoff = Duration::from_millis(10);
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(LocalStream::PipeClient(client)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(HostError::NotRunning {
                        endpoint: endpoint.to_string(),
                    });
                }
                Err(err) if err.raw_os_error() == Some(WIN_ERROR_PIPE_BUSY) => {
                    if Instant::now() >= deadline {
                        return Err(HostError::PipeBusy {
                            timeout_ms: PIPE_BUSY_RETRY_DEADLINE.as_millis() as u64,
                        });
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff + Duration::from_millis(5)).min(Duration::from_millis(25));
                }
                Err(err) => return Err(HostError::Io(err)),
            }
        }
    }
}
