//! Concrete async `SyncEngine` implementing ADR 0003's stateless LAN sync
//! protocol over any [`DeviceTransport`].
//!
//! - Uses `KeyStore` + `DeviceRoster` + registered
//!   `Arc<Mutex<hirn_data::DataBackend>>` Projects (zero redundant wrapper trait).
//! - Runs all synchronous `DataBackend` work via `tokio::task::spawn_blocking`.
//! - Never holds `Mutex<DataBackend>` or `RwLock<DeviceRoster>` across `.await`.
//! - Multiplexes one device-level control stream (`Hello`) and one dedicated
//!   `data-sync` stream per mutually registered Project Slug with
//!   smaller-`DeviceId` tie-breaking.

use crate::error::SyncEngineError;
use crate::identity::{DeviceId, DeviceKeypair, KeyStore};
use crate::roster::{DeviceRole, DeviceRoster};
use crate::transport::{
    ChannelStream, DeviceAddr, DeviceConnection, DeviceTransport,
};
use crate::wire::{ChannelId, ControlMsg, DataSyncMsg, PROTOCOL_VERSION, ProjectSyncMsg};
use hirn_data::{AssetKind, DataBackend, DataEvent, DocId, DocPath, EventOrigin, RemoteApplyReport};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

/// Plain, `Serialize`-friendly events emitted by [`SyncEngine`] for CLI,
/// Tauri channels, and future Flutter FFI hosts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncEvent {
    PeerConnected {
        device_id: DeviceId,
    },
    PeerDisconnected {
        device_id: DeviceId,
        reason: String,
    },
    RosterUpdated {
        active_peers: Vec<DeviceId>,
        revoked_peers: Vec<DeviceId>,
    },
    RemoteProjectAvailable {
        device_id: DeviceId,
        slug: String,
    },
    ProjectSynced {
        device_id: DeviceId,
        slug: String,
        updated_docs: usize,
        deleted_docs: usize,
        #[serde(default)]
        updated_paths: Vec<String>,
        #[serde(default)]
        renamed_paths: Vec<(String, String)>,
        #[serde(default)]
        deleted_paths: Vec<String>,
        #[serde(default)]
        updated_schemas: Vec<String>,
        #[serde(default)]
        deleted_schemas: Vec<String>,
    },
    ProjectPushed {
        device_id: DeviceId,
        slug: String,
        doc_paths: Vec<String>,
        schema_paths: Vec<String>,
        manifest_bytes: usize,
        total_bytes: usize,
    },
    ConflictDetected {
        slug: String,
        canonical: String,
        conflict: String,
    },
    PairingCompleted {
        device_id: DeviceId,
        label: String,
        role: DeviceRole,
    },
    PairingTicketOpened {
        expires_at_unix_ms: u64,
        addrs: Vec<String>,
    },
    PairingTicketClosed {
        reason: String,
    },
    PeerRevoked {
        device_id: DeviceId,
        reason: Option<String>,
    },
    PeerDiscovered {
        device_id: DeviceId,
        addrs: Vec<String>,
        trusted: bool,
    },
}

struct RegisteredProject {
    backend: Arc<Mutex<DataBackend>>,
    listener_id: Option<u64>,
}

struct PeerState {
    conn: Arc<dyn DeviceConnection>,
    control_tx: mpsc::Sender<ControlMsg>,
    remote_projects: BTreeSet<String>,
    project_streams: HashMap<String, ProjectStreamSlot>,
}

const DOC_VECTOR_CHUNK_SIZE: usize = 2000;

enum LocalChange {
    Doc { slug: String, doc_id: DocId },
    Manifest { slug: String },
    FullProject { slug: String },
}

struct ProjectStreamSlot {
    opened_locally: bool,
    tx: mpsc::Sender<ProjectSyncMsg>,
    sync_state: Arc<Mutex<StreamSyncState>>,
    abort_handle: tokio::task::AbortHandle,
}

#[derive(Default)]
struct StreamSyncState {
    last_sent_manifest_vv: Option<Vec<u8>>,
    last_replied_peer_manifest_vv: Option<Vec<u8>>,
    last_sent_doc_vv: HashMap<String, Vec<u8>>,
    last_replied_peer_doc_vv: HashMap<String, Vec<u8>>,
}

/// Async peer-to-peer synchronization engine coordinating Device Connections,
/// signed Device Roster replication, Project Slug discovery, stateless Loro
/// `VersionVector` exchange, and `blake3`-verified `schema.toml` sync.
#[derive(Clone)]
pub struct SyncEngine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    local_id: DeviceId,
    #[allow(dead_code)]
    keypair: DeviceKeypair,
    transport: Arc<dyn DeviceTransport>,
    roster: Arc<RwLock<DeviceRoster>>,
    roster_path: Option<PathBuf>,
    projects: RwLock<HashMap<String, RegisteredProject>>,
    peers: tokio::sync::RwLock<HashMap<DeviceId, PeerState>>,
    events_tx: broadcast::Sender<SyncEvent>,
    local_change_tx: mpsc::UnboundedSender<LocalChange>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl SyncEngine {
    /// Construct a new `SyncEngine` backed by `key_store`, `transport`, and
    /// `roster`.
    ///
    /// Pass `roster_path: Some(path)` to auto-persist the signed Device Roster
    /// whenever remote records are accepted.
    pub fn new(
        key_store: &dyn KeyStore,
        transport: Arc<dyn DeviceTransport>,
        roster: Arc<RwLock<DeviceRoster>>,
        roster_path: Option<PathBuf>,
    ) -> Result<Self, SyncEngineError> {
        let keypair = key_store.load_or_generate()?;
        let local_id = transport.local_device_id();
        let (events_tx, _) = broadcast::channel(256);
        let (local_change_tx, local_change_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let inner = Arc::new(EngineInner {
            local_id,
            keypair,
            transport,
            roster,
            roster_path,
            projects: RwLock::new(HashMap::new()),
            peers: tokio::sync::RwLock::new(HashMap::new()),
            events_tx,
            local_change_tx,
            shutdown_tx,
            tasks: Mutex::new(Vec::new()),
        });

        let engine = Self {
            inner: inner.clone(),
        };

        // Spawn local-change fan-out task.
        let change_engine = engine.clone();
        let change_shutdown = shutdown_rx.clone();
        let change_task = tokio::spawn(async move {
            change_engine
                .run_local_change_loop(local_change_rx, change_shutdown)
                .await;
        });
        inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .push(change_task);

        Ok(engine)
    }

    /// Return the local Device's `DeviceId`.
    pub fn local_device_id(&self) -> DeviceId {
        self.inner.local_id
    }

    /// Subscribe to plain `Serialize`-friendly [`SyncEvent`]s.
    pub fn subscribe(&self) -> broadcast::Receiver<SyncEvent> {
        self.inner.events_tx.subscribe()
    }

    /// Emit a [`SyncEvent`] externally (e.g. `PairingCompleted` from host runtime).
    pub fn emit_event(&self, event: SyncEvent) {
        let _ = self.inner.events_tx.send(event);
    }

    /// Return the list of currently registered local Project Slugs.
    pub fn project_slugs(&self) -> Vec<String> {
        let mut slugs: Vec<String> = self
            .inner
            .projects
            .read()
            .expect("projects lock poisoned")
            .keys()
            .cloned()
            .collect();
        slugs.sort();
        slugs
    }

    /// Return the currently connected remote Device IDs.
    pub async fn connected_peers(&self) -> Vec<DeviceId> {
        self.inner.peers.read().await.keys().copied().collect()
    }

    /// Access the shared [`DeviceRoster`].
    pub fn roster(&self) -> Arc<RwLock<DeviceRoster>> {
        self.inner.roster.clone()
    }

    /// Register a Project `DataBackend` under its immutable `Project Slug` and
    /// wire a `DataEvent` listener so local/external changes trigger sync
    /// automatically.
    ///
    /// If already registered, replaces the backend handle cleanly.
    pub async fn register_project(
        &self,
        slug: impl Into<String>,
        backend: Arc<Mutex<DataBackend>>,
    ) -> Result<(), SyncEngineError> {
        let slug = slug.into();
        let change_tx = self.inner.local_change_tx.clone();
        let listener_slug = slug.clone();
        let listener_backend = backend.clone();
        let listener_id = tokio::task::spawn_blocking(move || {
            let mut guard = listener_backend
                .lock()
                .expect("DataBackend lock poisoned");
            guard.add_change_listener(move |event| {
                let change = match event {
                    DataEvent::DocUpdated { doc_id, origin, .. }
                        if *origin != EventOrigin::RemoteSync =>
                    {
                        LocalChange::Doc {
                            slug: listener_slug.clone(),
                            doc_id: doc_id.clone(),
                        }
                    }
                    DataEvent::DocRenamed { origin, .. }
                    | DataEvent::DocDeleted { origin, .. }
                    | DataEvent::FileWritten { origin, .. }
                    | DataEvent::SchemaReloaded { origin }
                        if *origin != EventOrigin::RemoteSync =>
                    {
                        LocalChange::Manifest {
                            slug: listener_slug.clone(),
                        }
                    }
                    _ => return,
                };
                let _ = change_tx.send(change);
            })
        })
        .await
        .map_err(|e| SyncEngineError::Join(e.to_string()))?;

        let old = {
            let mut projects = self.inner.projects.write().expect("projects lock poisoned");
            projects.insert(
                slug.clone(),
                RegisteredProject {
                    backend,
                    listener_id: Some(listener_id),
                },
            )
        };
        if let Some(prev) = old
            && let Some(prev_id) = prev.listener_id
        {
            let prev_backend = prev.backend;
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut guard) = prev_backend.lock() {
                    guard.remove_change_listener(prev_id);
                }
            })
            .await;
        }

        // Notify connected peers idempotently via updated Hello.
        debug!(%slug, listener_id, "registered project with SyncEngine");
        self.broadcast_hello().await;
        // Also open/sync project streams with peers that already advertised this slug.
        let matching_peers: Vec<DeviceId> = self
            .inner
            .peers
            .read()
            .await
            .iter()
            .filter(|(_, p)| p.remote_projects.contains(&slug))
            .map(|(id, _)| *id)
            .collect();
        for peer_id in matching_peers {
            self.ensure_project_stream(peer_id, &slug).await;
        }
        Ok(())
    }

    /// Unregister a Project Slug and detach its `DataEvent` listener.
    pub async fn unregister_project(&self, slug: &str) -> bool {
        let removed = self
            .inner
            .projects
            .write()
            .expect("projects lock poisoned")
            .remove(slug);
        if let Some(proj) = removed {
            if let Some(id) = proj.listener_id {
                let backend = proj.backend;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(mut guard) = backend.lock() {
                        guard.remove_change_listener(id);
                    }
                })
                .await;
            }
            // Tear down active project streams for this slug.
            let mut peers = self.inner.peers.write().await;
            for peer in peers.values_mut() {
                if let Some(slot) = peer.project_streams.remove(slug) {
                    slot.abort_handle.abort();
                }
            }
            drop(peers);
            debug!(%slug, "unregistered project from SyncEngine");
            self.broadcast_hello().await;
            true
        } else {
            false
        }
    }

    /// Signal that a registered Project experienced a local change (Markdown
    /// edit, delete, rename, or `schema.toml` update).
    pub fn notify_local_change(&self, slug: &str) -> Result<(), SyncEngineError> {
        let exists = self
            .inner
            .projects
            .read()
            .expect("projects lock poisoned")
            .contains_key(slug);
        if !exists {
            return Err(SyncEngineError::UnknownProject(slug.to_string()));
        }
        let _ = self.inner.local_change_tx.send(LocalChange::FullProject {
            slug: slug.to_string(),
        });
        Ok(())
    }

    /// Trigger an immediate stateless `VersionVector` sync round for `slug`
    /// across all connected peers that also host `slug`.
    pub async fn sync_project_now(&self, slug: &str) -> Result<(), SyncEngineError> {
        let backend = self
            .project_backend(slug)
            .ok_or_else(|| SyncEngineError::UnknownProject(slug.to_string()))?;
        let (manifest_vv, doc_vectors) = snapshot_project_vectors(backend).await?;

        let slots: Vec<(mpsc::Sender<ProjectSyncMsg>, Arc<Mutex<StreamSyncState>>)> = self
            .inner
            .peers
            .read()
            .await
            .values()
            .filter_map(|p| {
                p.project_streams
                    .get(slug)
                    .map(|s| (s.tx.clone(), s.sync_state.clone()))
            })
            .collect();

        debug!(%slug, peer_count = slots.len(), doc_count = doc_vectors.len(), manifest_vv_bytes = manifest_vv.len(), "triggering sync_project_now");
        for (tx, sync_state) in slots {
            {
                let mut st = sync_state.lock().expect("stream sync state lock poisoned");
                st.last_sent_manifest_vv = Some(manifest_vv.clone());
                for (doc_id, vv) in &doc_vectors {
                    st.last_sent_doc_vv.insert(doc_id.clone(), vv.clone());
                }
            }
            let _ = tx
                .send(ProjectSyncMsg::ManifestState {
                    version_vector: manifest_vv.clone(),
                })
                .await;
            for chunk in doc_vectors.chunks(DOC_VECTOR_CHUNK_SIZE) {
                let _ = tx
                    .send(ProjectSyncMsg::DocVectors {
                        vectors: chunk.to_vec(),
                    })
                    .await;
            }
        }
        Ok(())
    }

    /// Broadcast an updated `ControlMsg::Hello` (roster + project slugs) to all
    /// connected peers.
    pub async fn broadcast_hello(&self) {
        let hello = self.build_hello();
        let senders: Vec<mpsc::Sender<ControlMsg>> = self
            .inner
            .peers
            .read()
            .await
            .values()
            .map(|p| p.control_tx.clone())
            .collect();
        for tx in senders {
            let _ = tx.send(hello.clone()).await;
        }
    }

    /// Start the background accept loop receiving incoming authenticated
    /// `DeviceConnection`s from `transport`.
    pub fn start(&self) {
        let engine = self.clone();
        let mut shutdown_rx = self.inner.shutdown_tx.subscribe();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    res = engine.inner.transport.accept() => {
                        match res {
                            Ok(conn) => {
                                let e = engine.clone();
                                tokio::spawn(async move {
                                    e.handle_connection(conn).await;
                                });
                            }
                            Err(err) => {
                                debug!(%err, "transport accept loop ended");
                                break;
                            }
                        }
                    }
                }
            }
        });
        self.inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .push(handle);
    }

    /// Dial a paired Device and attach the resulting `DeviceConnection` to the
    /// sync engine.
    pub async fn connect_peer(&self, peer: &DeviceAddr) -> Result<DeviceId, SyncEngineError> {
        debug!(peer = %peer.device_id, addrs = ?peer.addrs, "dialing peer");
        let conn = self.inner.transport.connect(peer).await?;
        let remote_id = conn.remote_device_id();
        debug!(peer = %remote_id, "connected to peer, attaching connection");
        self.attach_connection(conn).await;
        Ok(remote_id)
    }

    /// Immediately disconnect a peer (e.g. after Revocation or local unpair).
    pub async fn disconnect_peer(&self, device_id: &DeviceId, reason: &str) {
        let removed = self.inner.peers.write().await.remove(device_id);
        if let Some(peer) = removed {
            debug!(peer = %device_id, %reason, "disconnecting peer");
            for (_, slot) in peer.project_streams {
                slot.abort_handle.abort();
            }
            peer.conn.close(reason);
            let _ = self.inner.events_tx.send(SyncEvent::PeerDisconnected {
                device_id: *device_id,
                reason: reason.to_string(),
            });
        }
    }

    /// Shut down the sync engine, detach listeners, close peer connections, and
    /// stop background tasks cleanly.
    pub async fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);

        // Close all active peer connections and abort their project streams.
        let peers: Vec<(DeviceId, PeerState)> =
            self.inner.peers.write().await.drain().collect();
        for (_, peer) in peers {
            for (_, slot) in peer.project_streams {
                slot.abort_handle.abort();
            }
            peer.conn.close("engine shutdown");
        }

        // Detach listeners from registered backends.
        let listeners: Vec<(Arc<Mutex<DataBackend>>, u64)> = self
            .inner
            .projects
            .read()
            .expect("projects lock poisoned")
            .values()
            .filter_map(|p| p.listener_id.map(|id| (p.backend.clone(), id)))
            .collect();
        for (backend, id) in listeners {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut guard) = backend.lock() {
                    guard.remove_change_listener(id);
                }
            })
            .await;
        }

        self.inner.transport.shutdown().await;

        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .drain(..)
            .collect();
        for task in tasks {
            task.abort();
        }
    }

    // ── Internal connection lifecycle ───────────────────────────────────

    async fn handle_connection(&self, conn: Arc<dyn DeviceConnection>) {
        self.attach_connection(conn).await;
    }

    async fn attach_connection(&self, conn: Arc<dyn DeviceConnection>) {
        let remote_id = conn.remote_device_id();
        if conn.is_closed() {
            return;
        }
        {
            let roster = self.inner.roster.read().expect("roster lock poisoned");
            if roster.is_revoked(&remote_id) || !roster.is_trusted_for_sync(&remote_id) {
                conn.close("unauthorized or revoked");
                return;
            }
        }

        // Guard against attaching the same live connection twice.
        {
            let peers = self.inner.peers.read().await;
            if let Some(existing) = peers.get(&remote_id)
                && Arc::ptr_eq(&existing.conn, &conn)
            {
                return;
            }
        }

        let (control_tx, control_rx) = mpsc::channel::<ControlMsg>(32);

        // Register peer entry, replacing any closed or superseded connection.
        {
            let mut peers = self.inner.peers.write().await;
            if let Some(prev) = peers.insert(
                remote_id,
                PeerState {
                    conn: conn.clone(),
                    control_tx: control_tx.clone(),
                    remote_projects: BTreeSet::new(),
                    project_streams: HashMap::new(),
                },
            ) {
                if !Arc::ptr_eq(&prev.conn, &conn) && !prev.conn.is_closed() {
                    let prev_initiator = if prev.conn.initiated_locally() {
                        self.inner.local_id
                    } else {
                        remote_id
                    };
                    let new_initiator = if conn.initiated_locally() {
                        self.inner.local_id
                    } else {
                        remote_id
                    };
                    if new_initiator <= prev_initiator {
                        for (_, slot) in prev.project_streams {
                            slot.abort_handle.abort();
                        }
                        prev.conn.close("replaced by winning connection");
                    } else {
                        // Existing won; restore prev and close candidate.
                        peers.insert(remote_id, prev);
                        conn.close("duplicate connection");
                        return;
                    }
                } else {
                    for (_, slot) in prev.project_streams {
                        slot.abort_handle.abort();
                    }
                }
            }
        }

        debug!(
            peer = %remote_id,
            initiated_locally = conn.initiated_locally(),
            "attached peer connection"
        );
        let _ = self.inner.events_tx.send(SyncEvent::PeerConnected {
            device_id: remote_id,
        });

        let mut control_rx_opt = Some(control_rx);

        // Smaller DeviceId initiates the single control stream; larger accepts it.
        if self.inner.local_id < remote_id
            && let Some(rx) = control_rx_opt.take()
        {
            let engine = self.clone();
            let c = conn.clone();
            let hello = self.build_hello();
            let handle = tokio::spawn(async move {
                match c.open_channel(ChannelId::DataSync).await {
                    Ok(stream) => {
                        engine
                            .run_control_stream(remote_id, c, stream, Some(hello), rx)
                            .await;
                    }
                    Err(err) => {
                        debug!(%remote_id, %err, "failed to open control stream");
                        engine.on_connection_lost(remote_id, &c, err.to_string()).await;
                    }
                }
            });
            self.inner
                .tasks
                .lock()
                .expect("tasks lock poisoned")
                .push(handle);
        }

        // Accept incoming Channel streams (control stream on larger DeviceId,
        // plus per-Project data-sync streams on both sides).
        let engine = self.clone();
        let c = conn.clone();
        let handle = tokio::spawn(async move {
            loop {
                match c.accept_channel().await {
                    Ok(mut stream) => {
                        if stream.channel_id != ChannelId::DataSync {
                            debug!(
                                %remote_id,
                                ch = ?stream.channel_id,
                                "ignoring non-data-sync channel in v1"
                            );
                            continue;
                        }
                        let first_msg: DataSyncMsg = match stream.recv_msg().await {
                            Ok(m) => m,
                            Err(err) => {
                                debug!(%remote_id, %err, "failed reading initial data-sync frame");
                                continue;
                            }
                        };
                        match first_msg {
                            DataSyncMsg::Control(hello) => {
                                engine.handle_hello(remote_id, &c, hello).await;
                                if let Some(rx) = control_rx_opt.take() {
                                    let reply_hello = engine.build_hello();
                                    let e = engine.clone();
                                    let conn_clone = c.clone();
                                    tokio::spawn(async move {
                                        e.run_control_stream(
                                            remote_id,
                                            conn_clone,
                                            stream,
                                            Some(reply_hello),
                                            rx,
                                        )
                                        .await;
                                    });
                                } else {
                                    // Extra control stream; handle updates idempotently.
                                    let e = engine.clone();
                                    let conn_clone = c.clone();
                                    tokio::spawn(async move {
                                        let (_, mut recv) = (stream.send, stream.recv);
                                        while let Ok(bytes) = recv.recv_frame().await {
                                            if let Ok(DataSyncMsg::Control(msg)) =
                                                crate::wire::decode_message(&bytes)
                                            {
                                                e.handle_hello(remote_id, &conn_clone, msg).await;
                                            }
                                        }
                                    });
                                }
                            }
                            DataSyncMsg::Project(ProjectSyncMsg::OpenProject { project_slug }) => {
                                engine
                                    .handle_incoming_project_stream(
                                        remote_id,
                                        c.clone(),
                                        project_slug,
                                        stream,
                                    )
                                    .await;
                            }
                            DataSyncMsg::Project(other) => {
                                debug!(%remote_id, ?other, "expected OpenProject as first frame");
                            }
                        }
                    }
                    Err(err) => {
                        engine
                            .on_connection_lost(remote_id, &c, err.to_string())
                            .await;
                        break;
                    }
                }
            }
        });
        self.inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .push(handle);
    }

    async fn on_connection_lost(
        &self,
        remote_id: DeviceId,
        conn: &Arc<dyn DeviceConnection>,
        reason: String,
    ) {
        let removed = {
            let mut peers = self.inner.peers.write().await;
            if peers
                .get(&remote_id)
                .is_some_and(|p| Arc::ptr_eq(&p.conn, conn))
            {
                peers.remove(&remote_id)
            } else {
                None
            }
        };
        if let Some(peer) = removed {
            debug!(peer = %remote_id, %reason, "peer connection lost");
            for (_, slot) in peer.project_streams {
                slot.abort_handle.abort();
            }
            let _ = self.inner.events_tx.send(SyncEvent::PeerDisconnected {
                device_id: remote_id,
                reason,
            });
        }
    }

    async fn run_control_stream(
        &self,
        remote_id: DeviceId,
        conn: Arc<dyn DeviceConnection>,
        stream: ChannelStream,
        initial_hello: Option<ControlMsg>,
        mut outbound_rx: mpsc::Receiver<ControlMsg>,
    ) {
        let (_, mut send, mut recv) = stream.split();

        let writer = tokio::spawn(async move {
            if let Some(hello) = initial_hello
                && let Ok(bytes) = crate::wire::encode_message(&DataSyncMsg::Control(hello))
                && send.send_frame(&bytes).await.is_err()
            {
                return;
            }
            while let Some(msg) = outbound_rx.recv().await {
                let Ok(bytes) = crate::wire::encode_message(&DataSyncMsg::Control(msg)) else {
                    continue;
                };
                if send.send_frame(&bytes).await.is_err() {
                    break;
                }
            }
        });

        while let Ok(bytes) = recv.recv_frame().await {
            match crate::wire::decode_message::<DataSyncMsg>(&bytes) {
                Ok(DataSyncMsg::Control(hello)) => {
                    self.handle_hello(remote_id, &conn, hello).await;
                }
                Ok(other) => {
                    debug!(%remote_id, ?other, "unexpected message on control stream");
                }
                Err(err) => {
                    warn!(%remote_id, %err, "failed decoding control frame");
                    break;
                }
            }
        }
        writer.abort();
        if conn.is_closed() {
            self.on_connection_lost(remote_id, &conn, "control stream closed".into())
                .await;
        }
    }

    fn build_hello(&self) -> ControlMsg {
        let roster_records = self
            .inner
            .roster
            .read()
            .expect("roster lock poisoned")
            .records()
            .to_vec();
        let project_slugs = self.project_slugs();
        ControlMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            roster_records,
            project_slugs,
        }
    }

    async fn handle_hello(
        &self,
        remote_id: DeviceId,
        conn: &Arc<dyn DeviceConnection>,
        msg: ControlMsg,
    ) {
        let ControlMsg::Hello {
            protocol_version,
            roster_records,
            project_slugs,
        } = msg;

        if protocol_version != PROTOCOL_VERSION {
            warn!(%remote_id, protocol_version, "closing peer due to protocol version mismatch");
            conn.close("protocol version mismatch");
            self.on_connection_lost(remote_id, conn, "protocol version mismatch".into())
                .await;
            return;
        }

        // Merge signed Device Roster records and immediately disconnect any
        // connected peer (remote_id or another peer) that is now revoked/untrusted.
        debug!(
            peer = %remote_id,
            protocol_version,
            roster_records = roster_records.len(),
            project_slugs = ?project_slugs,
            "received Hello"
        );
        let (
            accepted,
            roster_snapshot,
            newly_untrusted_peers,
            newly_revoked,
            active_peers,
            revoked_peers,
        ) = {
            let mut roster = self.inner.roster.write().expect("roster lock poisoned");
            let previously_revoked: BTreeSet<DeviceId> = roster
                .entries()
                .into_iter()
                .filter(|e| e.revoked)
                .map(|e| e.device_id)
                .collect();
            let (accepted, errs) = roster.merge_records(roster_records);
            if !errs.is_empty() {
                debug!(%remote_id, count = errs.len(), "rejected invalid/unauthorized roster records");
            }
            let revoked = roster.is_revoked(&remote_id);
            let trusted = roster.is_trusted_for_sync(&remote_id);
            let active = roster.active_peers();
            let newly_revoked: Vec<(DeviceId, Option<String>)> = roster
                .entries()
                .into_iter()
                .filter(|e| e.revoked && !previously_revoked.contains(&e.device_id))
                .map(|e| (e.device_id, e.revoke_reason.clone()))
                .collect();
            let rev_list: Vec<DeviceId> = roster
                .entries()
                .into_iter()
                .filter(|e| e.revoked)
                .map(|e| e.device_id)
                .collect();
            let snap = (accepted > 0).then(|| roster.clone());
            let should_drop_remote = revoked || !trusted;
            let drop_list = if should_drop_remote {
                vec![remote_id]
            } else {
                Vec::new()
            };
            (accepted, snap, drop_list, newly_revoked, active, rev_list)
        };

        let mut should_disconnect_remote = !newly_untrusted_peers.is_empty();
        let mut to_disconnect = Vec::new();
        if accepted > 0 {
            if let (Some(path), Some(snap)) = (&self.inner.roster_path, roster_snapshot) {
                let path = path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(err) = snap.save_to_path(&path) {
                        warn!(%err, path = %path.display(), "failed persisting merged roster");
                    }
                })
                .await;
            }
            for (revoked_id, reason) in newly_revoked {
                debug!(peer = %revoked_id, ?reason, "learned peer revocation from Hello");
                let _ = self.inner.events_tx.send(SyncEvent::PeerRevoked {
                    device_id: revoked_id,
                    reason,
                });
            }
            let _ = self.inner.events_tx.send(SyncEvent::RosterUpdated {
                active_peers,
                revoked_peers,
            });

            // Check ALL currently connected peers against the updated roster.
            let connected_ids: Vec<DeviceId> =
                self.inner.peers.read().await.keys().copied().collect();
            {
                let roster = self.inner.roster.read().expect("roster lock poisoned");
                for peer_id in connected_ids {
                    if roster.is_revoked(&peer_id) || !roster.is_trusted_for_sync(&peer_id) {
                        if peer_id == remote_id {
                            should_disconnect_remote = true;
                        } else {
                            to_disconnect.push(peer_id);
                        }
                    }
                }
            }
        }

        for peer_id in to_disconnect {
            warn!(%peer_id, "disconnecting already-connected peer after roster merge (revoked/untrusted)");
            self.disconnect_peer(&peer_id, "peer revoked").await;
        }

        if should_disconnect_remote {
            warn!(%remote_id, "disconnecting peer after roster merge (revoked/untrusted)");
            conn.close("peer revoked");
            self.on_connection_lost(remote_id, conn, "peer revoked".into())
                .await;
            if accepted > 0 {
                self.broadcast_hello().await;
            }
            return;
        }

        // Propagate newly accepted roster records transitively to remaining peers.
        if accepted > 0 {
            self.broadcast_hello().await;
        }

        // Track remote Project Slugs & emit RemoteProjectAvailable for new remote-only slugs.
        let mut to_open = Vec::new();
        let mut remote_only = Vec::new();
        {
            let local_slugs: BTreeSet<String> = self
                .inner
                .projects
                .read()
                .expect("projects lock poisoned")
                .keys()
                .cloned()
                .collect();
            let mut peers = self.inner.peers.write().await;
            if let Some(peer) = peers.get_mut(&remote_id)
                && Arc::ptr_eq(&peer.conn, conn)
            {
                for slug in &project_slugs {
                    let is_new = peer.remote_projects.insert(slug.clone());
                    if local_slugs.contains(slug) {
                        to_open.push(slug.clone());
                    } else if is_new {
                        remote_only.push(slug.clone());
                    }
                }
            }
        }

        for slug in remote_only {
            let _ = self.inner.events_tx.send(SyncEvent::RemoteProjectAvailable {
                device_id: remote_id,
                slug,
            });
        }

        // Open dedicated per-Project data-sync stream for mutually registered slugs
        // (smaller DeviceId initiates).
        if self.inner.local_id < remote_id {
            for slug in to_open {
                self.ensure_project_stream(remote_id, &slug).await;
            }
        }
    }

    async fn ensure_project_stream(&self, remote_id: DeviceId, slug: &str) {
        let conn = {
            let peers = self.inner.peers.read().await;
            let Some(peer) = peers.get(&remote_id) else {
                return;
            };
            if peer.project_streams.contains_key(slug) {
                return;
            }
            peer.conn.clone()
        };

        // Only open if this Device is the smaller DeviceId (tie-break rule per ADR 0003).
        if self.inner.local_id >= remote_id {
            return;
        }
        let Some(backend) = self.project_backend(slug) else {
            return;
        };

        let Ok(mut stream) = conn.open_channel(ChannelId::DataSync).await else {
            debug!(%remote_id, %slug, "failed opening per-project stream");
            return;
        };
        debug!(%remote_id, %slug, "opening outbound per-project sync stream");
        if stream
            .send_msg(&DataSyncMsg::Project(ProjectSyncMsg::OpenProject {
                project_slug: slug.to_string(),
            }))
            .await
            .is_err()
        {
            return;
        }
        self.install_project_stream(remote_id, conn, slug.to_string(), backend, stream, true)
            .await;
    }

    async fn handle_incoming_project_stream(
        &self,
        remote_id: DeviceId,
        conn: Arc<dyn DeviceConnection>,
        slug: String,
        stream: ChannelStream,
    ) {
        let Some(backend) = self.project_backend(&slug) else {
            debug!(%remote_id, %slug, "ignoring OpenProject for unregistered local slug");
            return;
        };
        debug!(%remote_id, %slug, "accepted incoming per-project sync stream");
        self.install_project_stream(remote_id, conn, slug, backend, stream, false)
            .await;
    }

    async fn install_project_stream(
        &self,
        remote_id: DeviceId,
        conn: Arc<dyn DeviceConnection>,
        slug: String,
        backend: Arc<Mutex<DataBackend>>,
        stream: ChannelStream,
        opened_locally: bool,
    ) {
        let (tx, rx) = mpsc::channel::<ProjectSyncMsg>(128);

        // Deterministic tie-breaking per ADR 0003: smaller DeviceId's stream wins.
        let new_opener = if opened_locally {
            self.inner.local_id
        } else {
            remote_id
        };

        let mut peers = self.inner.peers.write().await;
        let Some(peer) = peers.get_mut(&remote_id) else {
            return;
        };
        if !Arc::ptr_eq(&peer.conn, &conn) {
            return;
        }

        if let Some(existing) = peer.project_streams.get(&slug) {
            let existing_opener = if existing.opened_locally {
                self.inner.local_id
            } else {
                remote_id
            };
            if new_opener > existing_opener {
                trace!(%remote_id, %slug, "dropping duplicate project stream (tie-break)");
                return;
            }
            if let Some(prev) = peer.project_streams.remove(&slug) {
                prev.abort_handle.abort();
            }
        }

        let engine = self.clone();
        let slug_clone = slug.clone();
        let tx_clone = tx.clone();
        let sync_state = Arc::new(Mutex::new(StreamSyncState::default()));
        let stream_sync_state = sync_state.clone();
        let handle = tokio::spawn(async move {
            engine
                .run_project_stream(
                    remote_id,
                    slug_clone,
                    backend,
                    stream,
                    tx_clone,
                    rx,
                    stream_sync_state,
                )
                .await;
        });
        let abort_handle = handle.abort_handle();
        trace!(%remote_id, %slug, opened_locally, "installed per-project sync stream");
        peer.project_streams.insert(
            slug,
            ProjectStreamSlot {
                opened_locally,
                tx,
                sync_state,
                abort_handle,
            },
        );
        self.inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .push(handle);
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_project_stream(
        &self,
        remote_id: DeviceId,
        slug: String,
        backend: Arc<Mutex<DataBackend>>,
        stream: ChannelStream,
        outbound_tx: mpsc::Sender<ProjectSyncMsg>,
        mut outbound_rx: mpsc::Receiver<ProjectSyncMsg>,
        sync_state: Arc<Mutex<StreamSyncState>>,
    ) {
        let (_, mut send, mut recv) = stream.split();

        let writer_state = sync_state.clone();
        let writer = tokio::spawn(async move {
            while let Some(msg) = outbound_rx.recv().await {
                {
                    let mut st = writer_state.lock().expect("stream sync state lock poisoned");
                    match &msg {
                        ProjectSyncMsg::ManifestState { version_vector } => {
                            st.last_sent_manifest_vv = Some(version_vector.clone());
                        }
                        ProjectSyncMsg::DocVectors { vectors } => {
                            for (doc_id, vv) in vectors {
                                st.last_sent_doc_vv.insert(doc_id.clone(), vv.clone());
                            }
                        }
                        _ => {}
                    }
                }
                let Ok(bytes) = crate::wire::encode_message(&DataSyncMsg::Project(msg)) else {
                    continue;
                };
                if send.send_frame(&bytes).await.is_err() {
                    break;
                }
            }
        });

        // Kick off stateless VersionVector exchange immediately on stream start.
        if let Ok((manifest_vv, doc_vectors)) = snapshot_project_vectors(backend.clone()).await {
            let _ = outbound_tx
                .send(ProjectSyncMsg::ManifestState {
                    version_vector: manifest_vv,
                })
                .await;
            for chunk in doc_vectors.chunks(DOC_VECTOR_CHUNK_SIZE) {
                let _ = outbound_tx
                    .send(ProjectSyncMsg::DocVectors {
                        vectors: chunk.to_vec(),
                    })
                    .await;
            }
        }

        while let Ok(bytes) = recv.recv_frame().await {
            let msg = match crate::wire::decode_message::<DataSyncMsg>(&bytes) {
                Ok(DataSyncMsg::Project(p)) => p,
                Ok(_) => continue,
                Err(err) => {
                    warn!(%remote_id, %slug, %err, "failed decoding project sync frame");
                    break;
                }
            };
            self.handle_project_msg(
                remote_id,
                &slug,
                backend.clone(),
                msg,
                &outbound_tx,
                &sync_state,
            )
            .await;
        }

        writer.abort();
        let mut peers = self.inner.peers.write().await;
        if let Some(peer) = peers.get_mut(&remote_id)
            && peer
                .project_streams
                .get(&slug)
                .is_some_and(|s| s.tx.same_channel(&outbound_tx))
        {
            peer.project_streams.remove(&slug);
        }
    }

    async fn handle_project_msg(
        &self,
        remote_id: DeviceId,
        slug: &str,
        backend: Arc<Mutex<DataBackend>>,
        msg: ProjectSyncMsg,
        outbound_tx: &mpsc::Sender<ProjectSyncMsg>,
        sync_state: &Arc<Mutex<StreamSyncState>>,
    ) {
        match msg {
            ProjectSyncMsg::OpenProject { .. } => {}
            ProjectSyncMsg::ManifestState { version_vector } => {
                trace!(peer = %remote_id, %slug, peer_vv_bytes = version_vector.len(), "received ManifestState");
                let b = backend.clone();
                let peer_vv = version_vector.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let guard = b.lock().expect("DataBackend lock poisoned");
                    let local_vv = guard.manifest_version_vector()?;
                    if local_vv == peer_vv {
                        return Ok::<_, hirn_data::Error>((local_vv, Vec::new()));
                    }
                    let updates = if !hirn_data::version_vector_includes(&peer_vv, &local_vv) {
                        guard.export_manifest_updates(&peer_vv)?
                    } else {
                        Vec::new()
                    };
                    Ok::<_, hirn_data::Error>((local_vv, updates))
                })
                .await;
                if let Ok(Ok((local_vv, updates))) = res {
                    if !updates.is_empty() {
                        let delta_bytes = updates.len();
                        let _ = outbound_tx
                            .send(ProjectSyncMsg::ManifestDelta { updates })
                            .await;
                        debug!(peer = %remote_id, %slug, delta_bytes, "sending ManifestDelta");
                        let _ = self.inner.events_tx.send(SyncEvent::ProjectPushed {
                            device_id: remote_id,
                            slug: slug.to_string(),
                            doc_paths: Vec::new(),
                            schema_paths: Vec::new(),
                            manifest_bytes: delta_bytes,
                            total_bytes: delta_bytes,
                        });
                    }
                    // Reply only when the peer actually holds manifest ops we are missing.
                    let should_reply_vv = if !hirn_data::version_vector_includes(
                        &local_vv,
                        &version_vector,
                    ) {
                        let mut st = sync_state.lock().expect("stream sync state lock poisoned");
                        let changed_from_last_reply = st.last_replied_peer_manifest_vv.as_deref()
                            != Some(version_vector.as_slice());
                        let already_sent_current =
                            st.last_sent_manifest_vv.as_deref() == Some(local_vv.as_slice());
                        if changed_from_last_reply || !already_sent_current {
                            st.last_replied_peer_manifest_vv = Some(version_vector);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if should_reply_vv {
                        let _ = outbound_tx
                            .send(ProjectSyncMsg::ManifestState {
                                version_vector: local_vv,
                            })
                            .await;
                    }
                }
            }
            ProjectSyncMsg::ManifestDelta { updates } => {
                debug!(peer = %remote_id, %slug, bytes = updates.len(), "received ManifestDelta");
                let b = backend.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let mut guard = b.lock().expect("DataBackend lock poisoned");
                    let report = guard.apply_remote_manifest_updates(&updates)?;
                    let entries = guard.manifest_entries()?;
                    Ok::<_, hirn_data::Error>((report, entries))
                })
                .await;
                match res {
                    Ok(Ok((report, entries))) => {
                        debug!(
                            peer = %remote_id,
                            %slug,
                            updated = report.updated_docs.len(),
                            renamed = report.renamed_docs.len(),
                            deleted = report.deleted_docs.len(),
                            missing_docs = report.missing_docs.len(),
                            missing_schemas = report.missing_schemas.len(),
                            deleted_schemas = report.deleted_schemas.len(),
                            conflicts = report.conflicts.len(),
                            "applied ManifestDelta"
                        );
                        self.emit_report_events(remote_id, slug, &report);

                        let mut need_docs: Vec<(String, Vec<u8>)> = Vec::new();
                        for doc_id in &report.missing_docs {
                            need_docs.push((doc_id.as_str().to_string(), Vec::new()));
                        }
                        for doc in entries.docs {
                            if !doc.deleted
                                && !doc.has_local_state
                                && !need_docs.iter().any(|(id, _)| id == doc.doc_id.as_str())
                            {
                                need_docs.push((doc.doc_id.as_str().to_string(), Vec::new()));
                            }
                        }
                        if !need_docs.is_empty() {
                            debug!(peer = %remote_id, %slug, count = need_docs.len(), "requesting missing docs via DocVectors");
                            let _ = outbound_tx
                                .send(ProjectSyncMsg::DocVectors { vectors: need_docs })
                                .await;
                        }
                        for (schema_path, _hash) in report.missing_schemas {
                            debug!(peer = %remote_id, %slug, path = %schema_path, "requesting missing schema");
                            let _ = outbound_tx
                                .send(ProjectSyncMsg::NeedSchema {
                                    path: schema_path.as_str().to_string(),
                                })
                                .await;
                        }
                    }
                    Ok(Err(err)) => warn!(%remote_id, %slug, %err, "apply_remote_manifest_updates failed"),
                    Err(err) => warn!(%remote_id, %slug, %err, "spawn_blocking failed"),
                }
            }
            ProjectSyncMsg::DocVectors { vectors } => {
                trace!(peer = %remote_id, %slug, count = vectors.len(), "received DocVectors");
                let b = backend.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let guard = b.lock().expect("DataBackend lock poisoned");
                    let path_by_id: HashMap<String, String> = guard
                        .manifest_entries()
                        .map(|entries| {
                            entries
                                .docs
                                .into_iter()
                                .map(|d| (d.doc_id.as_str().to_string(), d.path.as_str().to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut deltas = Vec::new();
                    let mut sent_meta: Vec<(String, bool, usize)> = Vec::new();
                    let mut reply_vectors = Vec::new();
                    for (doc_id_str, peer_vv) in vectors {
                        let doc_id = DocId::new(doc_id_str.clone());
                        let display_path = path_by_id
                            .get(&doc_id_str)
                            .cloned()
                            .unwrap_or_else(|| doc_id_str.clone());
                        if peer_vv.is_empty() {
                            if let Ok(Some(bytes)) = guard.export_doc_snapshot(&doc_id)
                                && !bytes.is_empty()
                            {
                                sent_meta.push((display_path, true, bytes.len()));
                                deltas.push(ProjectSyncMsg::DocDelta {
                                    doc_id: doc_id_str,
                                    is_snapshot: true,
                                    bytes,
                                });
                            }
                        } else if let Ok(Some(local_vv)) = guard.doc_version_vector(&doc_id) {
                            if local_vv == peer_vv {
                                continue;
                            }
                            if !hirn_data::version_vector_includes(&peer_vv, &local_vv)
                                && let Ok(Some(bytes)) =
                                    guard.export_doc_updates(&doc_id, &peer_vv)
                                && !bytes.is_empty()
                            {
                                sent_meta.push((display_path, false, bytes.len()));
                                deltas.push(ProjectSyncMsg::DocDelta {
                                    doc_id: doc_id_str.clone(),
                                    is_snapshot: false,
                                    bytes,
                                });
                            }
                            if !hirn_data::version_vector_includes(&local_vv, &peer_vv) {
                                reply_vectors.push((doc_id_str, peer_vv, local_vv));
                            }
                        } else {
                            // Peer has a doc we do not yet hold locally.
                            reply_vectors.push((doc_id_str, peer_vv, Vec::new()));
                        }
                    }
                    (deltas, sent_meta, reply_vectors)
                })
                .await;
                if let Ok((deltas, sent_meta, reply_vectors)) = res {
                    let mut pushed_paths = Vec::new();
                    let mut total_bytes = 0usize;
                    for delta in deltas {
                        let _ = outbound_tx.send(delta).await;
                    }
                    for (p, is_snapshot, bytes) in sent_meta {
                        debug!(peer = %remote_id, %slug, path = %p, is_snapshot, bytes, "sending DocDelta");
                        total_bytes += bytes;
                        if !pushed_paths.contains(&p) {
                            pushed_paths.push(p);
                        }
                    }
                    if !pushed_paths.is_empty() {
                        let _ = self.inner.events_tx.send(SyncEvent::ProjectPushed {
                            device_id: remote_id,
                            slug: slug.to_string(),
                            doc_paths: pushed_paths,
                            schema_paths: Vec::new(),
                            manifest_bytes: 0,
                            total_bytes,
                        });
                    }
                    let mut to_send = Vec::new();
                    {
                        let mut st = sync_state.lock().expect("stream sync state lock poisoned");
                        for (doc_id, peer_vv, local_vv) in reply_vectors {
                            let changed_from_last_reply =
                                st.last_replied_peer_doc_vv.get(&doc_id).map(Vec::as_slice)
                                    != Some(peer_vv.as_slice());
                            let already_sent_current =
                                st.last_sent_doc_vv.get(&doc_id).map(Vec::as_slice)
                                    == Some(local_vv.as_slice());
                            if local_vv.is_empty() || changed_from_last_reply || !already_sent_current {
                                if !local_vv.is_empty() {
                                    st.last_replied_peer_doc_vv.insert(doc_id.clone(), peer_vv);
                                }
                                to_send.push((doc_id, local_vv));
                            }
                        }
                    }
                    if !to_send.is_empty() {
                        let _ = outbound_tx
                            .send(ProjectSyncMsg::DocVectors { vectors: to_send })
                            .await;
                    }
                }
            }
            ProjectSyncMsg::DocDelta {
                doc_id,
                is_snapshot,
                bytes,
            } => {
                debug!(peer = %remote_id, %slug, %doc_id, is_snapshot, bytes = bytes.len(), "received DocDelta");
                let b = backend.clone();
                let doc_id_val = DocId::new(doc_id.clone());
                let res = tokio::task::spawn_blocking(move || {
                    let mut guard = b.lock().expect("DataBackend lock poisoned");
                    let before_mvv = guard.manifest_version_vector().unwrap_or_default();
                    let report = guard.apply_remote_doc_updates(&doc_id_val, &bytes)?;
                    let after_mvv = guard.manifest_version_vector().unwrap_or_default();
                    Ok::<_, hirn_data::Error>((report, before_mvv != after_mvv, after_mvv))
                })
                .await;
                match res {
                    Ok(Ok((report, manifest_changed, after_mvv))) => {
                        debug!(
                            peer = %remote_id,
                            %slug,
                            %doc_id,
                            updated = report.updated_docs.len(),
                            renamed = report.renamed_docs.len(),
                            deleted = report.deleted_docs.len(),
                            conflicts = report.conflicts.len(),
                            manifest_changed,
                            "applied DocDelta"
                        );
                        self.emit_report_events(remote_id, slug, &report);
                        for (schema_path, _) in report.missing_schemas {
                            let _ = outbound_tx
                                .send(ProjectSyncMsg::NeedSchema {
                                    path: schema_path.as_str().to_string(),
                                })
                                .await;
                        }
                        if manifest_changed || !report.conflicts.is_empty() {
                            let _ = outbound_tx
                                .send(ProjectSyncMsg::ManifestState {
                                    version_vector: after_mvv,
                                })
                                .await;
                        }
                    }
                    Ok(Err(err)) => {
                        warn!(%remote_id, %slug, %doc_id, %err, "apply_remote_doc_updates failed")
                    }
                    Err(err) => warn!(%remote_id, %slug, %doc_id, %err, "spawn_blocking failed"),
                }
            }
            ProjectSyncMsg::NeedSchema { path } => {
                debug!(peer = %remote_id, %slug, %path, "received NeedSchema");
                let b = backend.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let guard = b.lock().expect("DataBackend lock poisoned");
                    read_validated_schema(guard.root(), &path)
                })
                .await;
                if let Ok(Ok(Some((norm_path, blake3_hex, bytes)))) = res {
                    let schema_bytes = bytes.len();
                    let _ = outbound_tx
                        .send(ProjectSyncMsg::SchemaFile {
                            path: norm_path.clone(),
                            blake3_hex: blake3_hex.clone(),
                            bytes,
                        })
                        .await;
                    debug!(
                        peer = %remote_id,
                        %slug,
                        path = %norm_path,
                        bytes = schema_bytes,
                        blake3 = &blake3_hex[..12],
                        "sending SchemaFile"
                    );
                    let _ = self.inner.events_tx.send(SyncEvent::ProjectPushed {
                        device_id: remote_id,
                        slug: slug.to_string(),
                        doc_paths: Vec::new(),
                        schema_paths: vec![norm_path],
                        manifest_bytes: 0,
                        total_bytes: schema_bytes,
                    });
                }
            }
            ProjectSyncMsg::SchemaFile {
                path,
                blake3_hex,
                bytes,
            } => {
                debug!(peer = %remote_id, %slug, %path, bytes = bytes.len(), blake3 = %&blake3_hex[..blake3_hex.len().min(12)], "received SchemaFile");
                let actual = blake3::hash(&bytes).to_hex().to_string();
                if actual != blake3_hex {
                    warn!(%remote_id, %slug, %path, expected = %blake3_hex, %actual, "rejecting SchemaFile with blake3 mismatch");
                    return;
                }
                let b = backend.clone();
                let path_clone = path.clone();
                let res = tokio::task::spawn_blocking(move || {
                    if !is_schema_filename(&path_clone) {
                        return Ok(false);
                    }
                    let rel = DocPath::new(&path_clone);
                    let mut guard = b.lock().expect("DataBackend lock poisoned");
                    let entries = guard.manifest_entries()?;
                    let matches_manifest = entries.assets.iter().any(|a| {
                        a.kind == AssetKind::Schema
                            && !a.deleted
                            && a.path == rel
                            && a.blake3 == blake3_hex
                    });
                    if !matches_manifest {
                        return Ok(false);
                    }
                    guard.write_file_under_echo_guard(&rel, &bytes, AssetKind::Schema)?;
                    Ok::<_, hirn_data::Error>(true)
                })
                .await;
                match res {
                    Ok(Ok(true)) => {
                        let _ = self.inner.events_tx.send(SyncEvent::ProjectSynced {
                            device_id: remote_id,
                            slug: slug.to_string(),
                            updated_docs: 1,
                            deleted_docs: 0,
                            updated_paths: Vec::new(),
                            renamed_paths: Vec::new(),
                            deleted_paths: Vec::new(),
                            updated_schemas: vec![path],
                            deleted_schemas: Vec::new(),
                        });
                    }
                    Ok(Ok(false)) => {
                        debug!(%remote_id, %slug, %path, "ignored unsolicited or stale SchemaFile");
                    }
                    Ok(Err(err)) => warn!(%remote_id, %slug, %path, %err, "failed writing SchemaFile"),
                    Err(err) => warn!(%remote_id, %slug, %path, %err, "spawn_blocking failed"),
                }
            }
        }
    }

    fn emit_report_events(&self, remote_id: DeviceId, slug: &str, report: &RemoteApplyReport) {
        for (canonical, conflict) in &report.conflicts {
            let _ = self.inner.events_tx.send(SyncEvent::ConflictDetected {
                slug: slug.to_string(),
                canonical: canonical.as_str().to_string(),
                conflict: conflict.as_str().to_string(),
            });
        }
        let updated_docs = report.updated_docs.len() + report.renamed_docs.len();
        let deleted_docs = report.deleted_docs.len() + report.deleted_schemas.len();
        if updated_docs > 0 || deleted_docs > 0 {
            let _ = self.inner.events_tx.send(SyncEvent::ProjectSynced {
                device_id: remote_id,
                slug: slug.to_string(),
                updated_docs,
                deleted_docs,
                updated_paths: report
                    .updated_docs
                    .iter()
                    .map(|p| p.as_str().to_string())
                    .collect(),
                renamed_paths: report
                    .renamed_docs
                    .iter()
                    .map(|(from, to)| (from.as_str().to_string(), to.as_str().to_string()))
                    .collect(),
                deleted_paths: report
                    .deleted_docs
                    .iter()
                    .map(|p| p.as_str().to_string())
                    .collect(),
                updated_schemas: Vec::new(),
                deleted_schemas: report
                    .deleted_schemas
                    .iter()
                    .map(|p| p.as_str().to_string())
                    .collect(),
            });
        }
    }

    fn project_backend(&self, slug: &str) -> Option<Arc<Mutex<DataBackend>>> {
        self.inner
            .projects
            .read()
            .expect("projects lock poisoned")
            .get(slug)
            .map(|p| p.backend.clone())
    }

    async fn run_local_change_loop(
        &self,
        mut rx: mpsc::UnboundedReceiver<LocalChange>,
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
                Some(first) = rx.recv() => {
                    let mut full_slugs: BTreeSet<String> = BTreeSet::new();
                    let mut manifest_slugs: BTreeSet<String> = BTreeSet::new();
                    let mut doc_batches: std::collections::BTreeMap<String, BTreeSet<DocId>> =
                        std::collections::BTreeMap::new();

                    let mut record = |change: LocalChange| match change {
                        LocalChange::FullProject { slug } => {
                            full_slugs.insert(slug);
                        }
                        LocalChange::Manifest { slug } => {
                            manifest_slugs.insert(slug);
                        }
                        LocalChange::Doc { slug, doc_id } => {
                            doc_batches.entry(slug).or_default().insert(doc_id);
                        }
                    };
                    record(first);
                    while let Ok(extra) = rx.try_recv() {
                        record(extra);
                    }

                    for slug in &full_slugs {
                        trace!(%slug, "full project sync signaled");
                        let _ = self.sync_project_now(slug).await;
                    }

                    let targeted_slugs: BTreeSet<String> = manifest_slugs
                        .union(&doc_batches.keys().cloned().collect())
                        .filter(|s| !full_slugs.contains(*s))
                        .cloned()
                        .collect();

                    for slug in targeted_slugs {
                        let doc_ids: Vec<DocId> = doc_batches
                            .remove(&slug)
                            .map(|s| s.into_iter().collect())
                            .unwrap_or_default();
                        trace!(%slug, docs = doc_ids.len(), "targeted local change signaled");
                        let _ = self.sync_local_changes(&slug, &doc_ids).await;
                    }
                }
                else => break,
            }
        }
    }

    async fn sync_local_changes(
        &self,
        slug: &str,
        doc_ids: &[DocId],
    ) -> Result<(), SyncEngineError> {
        let Some(backend) = self.project_backend(slug) else {
            return Ok(());
        };
        let ids = doc_ids.to_vec();
        let (manifest_vv, doc_vectors) = tokio::task::spawn_blocking(move || {
            let guard = backend.lock().expect("DataBackend lock poisoned");
            let manifest_vv = guard.manifest_version_vector()?;
            let mut doc_vectors = Vec::with_capacity(ids.len());
            for doc_id in ids {
                if let Some(vv) = guard.doc_version_vector(&doc_id)? {
                    doc_vectors.push((doc_id.as_str().to_string(), vv));
                }
            }
            Ok::<_, hirn_data::Error>((manifest_vv, doc_vectors))
        })
        .await
        .map_err(|e| SyncEngineError::Join(e.to_string()))?
        .map_err(SyncEngineError::Data)?;

        let slots: Vec<(mpsc::Sender<ProjectSyncMsg>, Arc<Mutex<StreamSyncState>>)> = self
            .inner
            .peers
            .read()
            .await
            .values()
            .filter_map(|p| {
                p.project_streams
                    .get(slug)
                    .map(|s| (s.tx.clone(), s.sync_state.clone()))
            })
            .collect();

        for (tx, sync_state) in slots {
            let (send_manifest, filtered_docs) = {
                let mut st = sync_state.lock().expect("stream sync state lock poisoned");
                let send_manifest =
                    st.last_sent_manifest_vv.as_deref() != Some(manifest_vv.as_slice());
                if send_manifest {
                    st.last_sent_manifest_vv = Some(manifest_vv.clone());
                }
                let mut filtered = Vec::new();
                for (doc_id, vv) in &doc_vectors {
                    let already_sent =
                        st.last_sent_doc_vv.get(doc_id).map(Vec::as_slice) == Some(vv.as_slice());
                    if !already_sent {
                        st.last_sent_doc_vv.insert(doc_id.clone(), vv.clone());
                        filtered.push((doc_id.clone(), vv.clone()));
                    }
                }
                (send_manifest, filtered)
            };
            if send_manifest {
                let _ = tx
                    .send(ProjectSyncMsg::ManifestState {
                        version_vector: manifest_vv.clone(),
                    })
                    .await;
            }
            for chunk in filtered_docs.chunks(DOC_VECTOR_CHUNK_SIZE) {
                let _ = tx
                    .send(ProjectSyncMsg::DocVectors {
                        vectors: chunk.to_vec(),
                    })
                    .await;
            }
        }
        Ok(())
    }
}

async fn snapshot_project_vectors(
    backend: Arc<Mutex<DataBackend>>,
) -> Result<(Vec<u8>, Vec<(String, Vec<u8>)>), SyncEngineError> {
    tokio::task::spawn_blocking(move || {
        let guard = backend.lock().expect("DataBackend lock poisoned");
        guard.project_sync_vectors()
    })
    .await
    .map_err(|e| SyncEngineError::Join(e.to_string()))?
    .map_err(SyncEngineError::Data)
}

fn is_schema_filename(path: &str) -> bool {
    let rel = DocPath::new(path);
    let file_name = rel.as_str().rsplit('/').next().unwrap_or(rel.as_str());
    file_name.eq_ignore_ascii_case("schema.toml")
        && !rel
            .as_str()
            .split('/')
            .any(|c| c == ".hirn" || c == ".git" || c == "..")
}

fn read_validated_schema(
    root: &Path,
    path: &str,
) -> Result<Option<(String, String, Vec<u8>)>, hirn_data::Error> {
    if !is_schema_filename(path) {
        return Ok(None);
    }
    let rel = DocPath::new(path);
    let fs_path = rel.to_fs_path(root);
    if !fs_path.is_file() {
        return Ok(None);
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|e| hirn_data::Error::io(root, e))?;
    let canonical_file =
        std::fs::canonicalize(&fs_path).map_err(|e| hirn_data::Error::io(&fs_path, e))?;
    if !canonical_file.starts_with(&canonical_root) {
        return Ok(None);
    }
    let bytes = std::fs::read(&canonical_file).map_err(|e| hirn_data::Error::io(&canonical_file, e))?;
    let blake3_hex = blake3::hash(&bytes).to_hex().to_string();
    Ok(Some((rel.as_str().to_string(), blake3_hex, bytes)))
}
