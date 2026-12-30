//! `HostSession`: unified Project session for CLI and Tauri Desktop (ADR 0004).
//!
//! Opens an in-process [`HostRuntime`] if `.hirn/host.lock` is free, OR
//! transparently attaches as a Local IPC client if another host (e.g.
//! `hirn start` or Desktop) already owns `.hirn/host.lock`.

use crate::engine::SyncEvent;
use crate::host::ipc::IpcClient;
use crate::host::runtime::HostRuntime;
use crate::host::{HostConfig, HostError};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::broadcast;

/// Mode under which a [`HostSession`] is attached to a Project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSessionMode {
    /// This process owns `.hirn/host.lock` and runs `HostRuntime` in-process.
    InProcess,
    /// Another host owns `.hirn/host.lock`; this session routes over Local IPC.
    IpcClient,
}

enum SessionBackend {
    InProcess(Arc<HostRuntime>),
    Ipc(IpcClient),
}

/// Uniform API over either an in-process [`HostRuntime`] or an attached
/// [`IpcClient`]. Designed for both CLI callers and Slice 4 Tauri Desktop.
pub struct HostSession {
    inner: SessionBackend,
}

impl HostSession {
    /// Open `project_root`: win `.hirn/host.lock` to run in-process, or
    /// transparently attach to the live host over Local IPC.
    pub async fn open(
        project_root: impl AsRef<Path>,
        config: HostConfig,
    ) -> Result<Self, HostError> {
        let root = project_root.as_ref();
        match HostRuntime::start(root, config).await {
            Ok(runtime) => Ok(Self {
                inner: SessionBackend::InProcess(runtime),
            }),
            Err(HostError::HostAlreadyRunning { .. }) => {
                let client = IpcClient::connect_project(root).await?;
                Ok(Self {
                    inner: SessionBackend::Ipc(client),
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Return whether this session runs in-process or as an attached IPC client.
    pub fn mode(&self) -> HostSessionMode {
        match self.inner {
            SessionBackend::InProcess(_) => HostSessionMode::InProcess,
            SessionBackend::Ipc(_) => HostSessionMode::IpcClient,
        }
    }

    /// Invoke a `data.*` JSON-RPC 2.0 method against the Project host.
    pub async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, HostError> {
        match &self.inner {
            SessionBackend::InProcess(rt) => rt.rpc_call(method, params).await,
            SessionBackend::Ipc(client) => client.call(method, params).await,
        }
    }

    /// Invoke a host-level `sync.*` method (`sync.status`, `sync.pair`,
    /// `sync.join`, `sync.revoke`).
    pub async fn sync_command(&self, method: &str, params: Value) -> Result<Value, HostError> {
        match &self.inner {
            SessionBackend::InProcess(rt) => rt.sync_command(method, params).await,
            SessionBackend::Ipc(client) => client.call(method, params).await,
        }
    }

    /// Subscribe to `ChangeNotification` JSON-RPC events.
    pub async fn subscribe_changes(&self) -> Result<broadcast::Receiver<Value>, HostError> {
        match &self.inner {
            SessionBackend::InProcess(rt) => Ok(rt.subscribe_change_notifications()),
            SessionBackend::Ipc(client) => {
                let rx = client.subscribe_notifications();
                client
                    .call("data.subscribe", json!({}))
                    .await?;
                Ok(rx)
            }
        }
    }

    /// Subscribe to plain `Serialize`-friendly [`SyncEvent`]s.
    pub async fn subscribe_sync_events(&self) -> Result<broadcast::Receiver<SyncEvent>, HostError> {
        match &self.inner {
            SessionBackend::InProcess(rt) => Ok(rt.subscribe_sync_events()),
            SessionBackend::Ipc(client) => {
                let mut raw_rx = client.subscribe_notifications();
                client.call("sync.subscribe", json!({})).await?;
                let (tx, rx) = broadcast::channel(128);
                tokio::spawn(async move {
                    loop {
                        match raw_rx.recv().await {
                            Ok(msg) => {
                                if msg.get("method").and_then(Value::as_str) == Some("sync.event")
                                    && let Some(ev) = msg
                                        .get("params")
                                        .and_then(|p| p.get("event"))
                                        .cloned()
                                    && let Ok(parsed) = serde_json::from_value::<SyncEvent>(ev)
                                {
                                    let _ = tx.send(parsed);
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
                Ok(rx)
            }
        }
    }

    /// Access the underlying in-process `HostRuntime`, if running in-process.
    pub fn in_process_runtime(&self) -> Option<&Arc<HostRuntime>> {
        match &self.inner {
            SessionBackend::InProcess(rt) => Some(rt),
            SessionBackend::Ipc(_) => None,
        }
    }

    /// Close this session (shuts down the in-process runtime if owned; detaches
    /// cleanly if attached as an IPC client without stopping the remote host).
    pub async fn shutdown(&self) {
        if let SessionBackend::InProcess(rt) = &self.inner {
            rt.shutdown().await;
        }
    }
}
