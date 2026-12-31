//! `HostRuntime`: owns `.hirn/host.lock`, `Arc<Mutex<DataBackend>>`, local file
//! watcher, `SyncEngine` (`IrohTransport`), `RpcServer`, and Local IPC server.

use crate::engine::{SyncEngine, SyncEvent};
use crate::host::ipc::{ConnectionSubscription, IpcRequestHandler, IpcServer};
use crate::host::lock::{
    IpcMetadata, acquire_host_lock, canonical_project_root, derive_endpoint_from_canonical,
    read_ipc_metadata, write_ipc_metadata,
};
use crate::host::{HostConfig, HostError, HostKind};
use crate::identity::{DeviceId, DeviceKeypair, FileKeyStore, KeyStore, hirn_home_dir};
use crate::pairing::{PairingTicket, now_unix_ms};
use crate::roster::{DeviceRole, DeviceRoster};
use crate::transport::{DeviceAddr, DiscoveryUpdate, IrohTransport, IrohTransportConfig};
use hirn_data::rpc::RpcServer;
use hirn_data::{DataBackend, DataEvent, DocPath, EventOrigin, FileEventKind};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Long-running per-Project host coordinating single-writer storage, file
/// watching, LAN-first P2P sync, and Local IPC for CLI & Desktop clients.
pub struct HostRuntime {
    canonical_root: PathBuf,
    endpoint: String,
    slug: String,
    host_kind: HostKind,
    local_device_id: DeviceId,
    hirn_home: PathBuf,
    roster_path: PathBuf,
    keypair: DeviceKeypair,
    roster: Arc<RwLock<DeviceRoster>>,
    backend: Arc<Mutex<DataBackend>>,
    rpc: Arc<RpcServer>,
    transport: IrohTransport,
    engine: SyncEngine,
    ipc_server: Mutex<Option<IpcServer>>,
    change_tx: broadcast::Sender<Value>,
    data_event_tx: broadcast::Sender<DataEvent>,
    sync_notif_tx: broadcast::Sender<Value>,
    mdns_enabled: bool,
    watcher_enabled: bool,
    watch_debounce: Duration,
    pairing_ticket_gen: Arc<AtomicU64>,
    watcher_stop: Arc<AtomicBool>,
    watcher_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    listener_id: u64,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Held for the lifetime of this runtime until `shutdown()` finishes; NEVER unlinked.
    lock_file: Mutex<Option<File>>,
}

impl HostRuntime {
    /// Start hosting `project_root` by acquiring `.hirn/host.lock`, opening
    /// `DataBackend` with the Device's stable Loro `peer_id`, starting
    /// `SyncEngine` + `IrohTransport`, wiring the local file watcher, binding
    /// the deterministic Local IPC endpoint, and writing `.hirn/ipc.json`.
    pub async fn start(
        project_root: impl AsRef<Path>,
        config: HostConfig,
    ) -> Result<Arc<Self>, HostError> {
        let canonical_root = canonical_project_root(project_root.as_ref())?;
        let hirn_dir = canonical_root.join(".hirn");

        // 1. Acquire authoritative single-instance lock BEFORE touching storage or sockets.
        let Some(lock_file) = acquire_host_lock(&hirn_dir)? else {
            let (host_kind, pid) = read_ipc_metadata(&hirn_dir)
                .map(|m| (m.host_kind.to_string(), m.pid))
                .unwrap_or_else(|| ("unknown".to_string(), 0));
            return Err(HostError::HostAlreadyRunning { host_kind, pid });
        };

        // 2. Load Device identity & Device Roster (respecting HIRN_HOME).
        let hirn_home = match config.hirn_home.clone() {
            Some(p) => p,
            None => hirn_home_dir()?,
        };
        let key_store = FileKeyStore::new(hirn_home.join("device.key"));
        let keypair = key_store.load_or_generate()?;
        let local_device_id = keypair.device_id();
        let peer_id = local_device_id.loro_peer_id();

        let roster_path = hirn_home.join("roster.json");
        let default_label = config
            .device_label
            .clone()
            .unwrap_or_else(default_device_label);
        let roster = Arc::new(RwLock::new(DeviceRoster::load_or_new(
            &roster_path,
            local_device_id,
            default_label,
            DeviceRole::DesktopCli,
        )?));

        // 3. Open DataBackend with stable per-Device Loro peer_id on a blocking thread,
        //    and reconcile any offline disk changes before SyncEngine connects.
        let open_root = canonical_root.clone();
        let slug_override = config.project_slug.clone();
        let (backend, slug) = tokio::task::spawn_blocking(move || -> Result<_, HostError> {
            let mut backend = DataBackend::open_with_peer_id(&open_root, Some(peer_id))?;
            let drift_started = Instant::now();
            let drift = backend.reconcile_disk_drift()?;
            let elapsed_ms = drift_started.elapsed().as_millis();
            if drift.has_changes() {
                info!(
                    project = %open_root.display(),
                    added = drift.added.len(),
                    updated = drift.updated.len(),
                    renamed = drift.renamed.len(),
                    deleted = drift.deleted.len(),
                    touched_only = drift.touched_only,
                    schema_reloaded = drift.schema_reloaded,
                    skipped = drift.skipped.len(),
                    elapsed_ms,
                    "reconciled offline disk changes on startup"
                );
            } else {
                debug!(
                    project = %open_root.display(),
                    touched_only = drift.touched_only,
                    elapsed_ms,
                    "startup disk drift check clean"
                );
            }
            let slug = match slug_override {
                Some(s) => s,
                None => backend.ensure_project_slug()?,
            };
            Ok((backend, slug))
        })
        .await
        .map_err(|e| HostError::Join(e.to_string()))??;

        let backend = Arc::new(Mutex::new(backend));
        let rpc = Arc::new(RpcServer::from_shared(Arc::clone(&backend)));

        let (change_tx, _) = broadcast::channel(256);
        let (data_event_tx, _) = broadcast::channel(256);
        let (sync_notif_tx, _) = broadcast::channel(256);

        // Register change listener forwarding remote/external DataEvents as JSON-RPC notifications
        // and mirroring all DataEvents for host UI / CLI activity feeds.
        let listener_tx = change_tx.clone();
        let listener_data_tx = data_event_tx.clone();
        let listener_backend = Arc::clone(&backend);
        let listener_id = tokio::task::spawn_blocking(move || {
            listener_backend
                .lock()
                .expect("DataBackend lock poisoned")
                .add_change_listener(move |event| {
                    let _ = listener_data_tx.send(event.clone());
                    if let Some(notif) = data_event_to_notification(event) {
                        let _ = listener_tx.send(notif);
                    }
                })
        })
        .await
        .map_err(|e| HostError::Join(e.to_string()))?;

        // 4. Bind LAN-first IrohTransport & start SyncEngine.
        let transport_cfg = IrohTransportConfig {
            bind_addr: config.bind_addr,
            enable_mdns: config.enable_mdns,
            custom_relay_url: config.custom_relay_url.clone(),
            peer_addr_hints: config.peer_addr_hints.clone(),
            ..IrohTransportConfig::default()
        };
        let transport =
            IrohTransport::bind(keypair.clone(), Arc::clone(&roster), transport_cfg).await?;
        let engine = SyncEngine::new(
            &key_store,
            Arc::new(transport.clone()),
            Arc::clone(&roster),
            Some(roster_path.clone()),
        )?;
        engine.register_project(&slug, Arc::clone(&backend)).await?;
        engine.start();

        // 5. Derive & bind Local IPC endpoint while holding .hirn/host.lock.
        let endpoint = derive_endpoint_from_canonical(&canonical_root)?;
        let watcher_stop = Arc::new(AtomicBool::new(false));

        let runtime = Arc::new(Self {
            canonical_root: canonical_root.clone(),
            endpoint: endpoint.clone(),
            slug: slug.clone(),
            host_kind: config.host_kind,
            local_device_id,
            hirn_home,
            roster_path,
            keypair,
            roster,
            backend,
            rpc,
            transport,
            engine,
            ipc_server: Mutex::new(None),
            change_tx,
            data_event_tx,
            sync_notif_tx,
            mdns_enabled: config.enable_mdns,
            watcher_enabled: config.enable_watcher,
            watch_debounce: config.watch_debounce,
            pairing_ticket_gen: Arc::new(AtomicU64::new(0)),
            watcher_stop,
            watcher_thread: Mutex::new(None),
            listener_id,
            tasks: Mutex::new(Vec::new()),
            lock_file: Mutex::new(Some(lock_file)),
        });

        let handler: Arc<dyn IpcRequestHandler> = Arc::new(RuntimeRpcHandler {
            runtime: Arc::clone(&runtime),
        });
        let ipc_server =
            IpcServer::bind(endpoint.clone(), canonical_root.clone(), config.host_kind, handler)?;
        *runtime.ipc_server.lock().expect("ipc_server lock poisoned") = Some(ipc_server);

        // Write advisory .hirn/ipc.json atomically AFTER successful bind.
        let metadata = IpcMetadata::new(endpoint.clone(), config.host_kind, &canonical_root);
        write_ipc_metadata(&hirn_dir, &metadata)?;

        // 6. Wire background pairing persistence, mDNS auto-connect, and SyncEvent forwarding.
        runtime.spawn_background_tasks();

        // 7. Start local file watcher (forwarding edits/renames/deletes/schema reloads).
        if config.enable_watcher {
            runtime.start_file_watcher(config.watch_debounce, config.flush_interval)?;
        }

        info!(
            project = %runtime.canonical_root.display(),
            slug = %runtime.slug,
            device_id = %runtime.local_device_id,
            endpoint = %runtime.endpoint,
            "HostRuntime started"
        );
        Ok(runtime)
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn project_slug(&self) -> &str {
        &self.slug
    }

    pub fn host_kind(&self) -> HostKind {
        self.host_kind
    }

    pub fn local_device_id(&self) -> DeviceId {
        self.local_device_id
    }

    pub fn backend(&self) -> Arc<Mutex<DataBackend>> {
        Arc::clone(&self.backend)
    }

    pub fn rpc_server(&self) -> Arc<RpcServer> {
        Arc::clone(&self.rpc)
    }

    pub fn sync_engine(&self) -> &SyncEngine {
        &self.engine
    }

    pub fn transport(&self) -> &IrohTransport {
        &self.transport
    }

    pub fn subscribe_change_notifications(&self) -> broadcast::Receiver<Value> {
        self.change_tx.subscribe()
    }

    pub fn subscribe_data_events(&self) -> broadcast::Receiver<DataEvent> {
        self.data_event_tx.subscribe()
    }

    pub fn subscribe_sync_events(&self) -> broadcast::Receiver<SyncEvent> {
        self.engine.subscribe()
    }

    pub fn roster(&self) -> Arc<RwLock<DeviceRoster>> {
        Arc::clone(&self.roster)
    }

    pub fn device_label(&self) -> String {
        self.roster
            .read()
            .expect("roster lock poisoned")
            .local_label()
            .to_string()
    }

    pub fn peer_display_label(&self, device_id: &DeviceId) -> Option<String> {
        self.roster
            .read()
            .expect("roster lock poisoned")
            .entry(device_id)
            .map(|e| e.label.clone())
    }

    pub fn is_mdns_enabled(&self) -> bool {
        self.mdns_enabled
    }

    pub fn is_watcher_enabled(&self) -> bool {
        self.watcher_enabled
    }

    pub fn watch_debounce(&self) -> Duration {
        self.watch_debounce
    }

    /// Dispatch a `data.*` JSON-RPC 2.0 call via `spawn_blocking`.
    pub async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, HostError> {
        if method.starts_with("sync.") {
            return self.sync_command(method, params).await;
        }
        debug!(slug = %self.slug, %method, "dispatching data RPC call");
        let rpc = Arc::clone(&self.rpc);
        let change_tx = self.change_tx.clone();
        let req = hirn_data::rpc::Request {
            jsonrpc: hirn_data::rpc::JSONRPC_VERSION.to_string(),
            id: Some(json!(1)),
            method: method.to_string(),
            params,
        };
        let resp = tokio::task::spawn_blocking(move || {
            let resp = rpc.handle(&req);
            let notes = rpc.drain_notifications();
            for n in notes {
                let _ = change_tx.send(n);
            }
            resp
        })
        .await
        .map_err(|e| HostError::Join(e.to_string()))?;

        if let Some(err) = resp.error {
            return Err(HostError::Rpc {
                code: err.code,
                message: err.message,
            });
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// Dispatch a host-level `sync.*` command (`sync.status`, `sync.pair`,
    /// `sync.join`, `sync.revoke`, `sync.connect`).
    pub async fn sync_command(&self, method: &str, params: Value) -> Result<Value, HostError> {
        debug!(slug = %self.slug, %method, "dispatching sync command");
        match method {
            "sync.status" => self.cmd_sync_status().await,
            "sync.pair" => self.cmd_sync_pair(params).await,
            "sync.join" => self.cmd_sync_join(params).await,
            "sync.revoke" => self.cmd_sync_revoke(params).await,
            "sync.connect" => self.cmd_sync_connect(params).await,
            other => Err(HostError::Rpc {
                code: -32601,
                message: format!("unknown sync method `{other}`"),
            }),
        }
    }

    async fn cmd_sync_status(&self) -> Result<Value, HostError> {
        let connected_peers: Vec<String> = self
            .engine
            .connected_peers()
            .await
            .into_iter()
            .map(|d| d.to_hex())
            .collect();
        let (local_label, local_role, active_peers, revoked_peers, entries) = {
            let roster = self.roster.read().expect("roster lock poisoned");
            let active: Vec<String> = roster.active_peers().into_iter().map(|d| d.to_hex()).collect();
            let entries: Vec<Value> = roster
                .entries()
                .into_iter()
                .filter_map(|e| serde_json::to_value(e).ok())
                .collect();
            let revoked: Vec<String> = roster
                .entries()
                .into_iter()
                .filter(|e| e.revoked)
                .map(|e| e.device_id.to_hex())
                .collect();
            (
                roster.local_label().to_string(),
                roster.local_role(),
                active,
                revoked,
                entries,
            )
        };
        let bound_addrs: Vec<String> = self
            .transport
            .bound_addrs()
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        let local_addrs: Vec<String> = self
            .transport
            .local_addr()
            .addrs
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        Ok(json!({
            "device_id": self.local_device_id.to_hex(),
            "local_label": local_label,
            "local_role": local_role,
            "hirn_home": self.hirn_home.display().to_string(),
            "project_slug": self.slug,
            "project_root": crate::host::lock::display_canonical_path(&self.canonical_root),
            "endpoint": self.endpoint,
            "host_kind": self.host_kind,
            "pid": std::process::id(),
            "bound_addrs": bound_addrs,
            "local_addrs": local_addrs,
            "pairing_open": self.transport.is_pairing_open(),
            "connected_peers": connected_peers,
            "active_peers": active_peers,
            "revoked_peers": revoked_peers,
            "entries": entries,
            "registered_slugs": self.engine.project_slugs(),
        }))
    }

    async fn cmd_sync_pair(&self, params: Value) -> Result<Value, HostError> {
        if params.get("cancel").and_then(Value::as_bool) == Some(true) {
            self.pairing_ticket_gen.fetch_add(1, Ordering::SeqCst);
            self.transport.close_pairing_ticket();
            debug!(slug = %self.slug, "cancelled open pairing ticket");
            self.engine.emit_event(SyncEvent::PairingTicketClosed {
                reason: "cancelled".into(),
            });
            return Ok(json!({ "cancelled": true }));
        }
        // If caller passed a ticket URI, complete mutual pairing as the joiner.
        if let Some(uri) = params.get("ticket").and_then(Value::as_str) {
            return self.join_with_ticket_uri(uri).await;
        }
        // Otherwise generate & mount a fresh single-use 5-minute Pairing Ticket.
        let mut extra_addrs: Vec<SocketAddr> = params
            .get("extra_addrs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.parse::<SocketAddr>().ok())
                    .collect()
            })
            .unwrap_or_default();
        // Include concrete interface addresses reported by iroh when bound to 0.0.0.0:port.
        for addr in self.transport.local_addr().addrs {
            if !addr.ip().is_unspecified() && !extra_addrs.contains(&addr) {
                extra_addrs.push(addr);
            }
        }
        // Ensure same-machine joiners always have a loopback hint when bound to 0.0.0.0.
        for bound in self.transport.bound_addrs() {
            if bound.ip().is_unspecified() {
                let loopback = if bound.is_ipv4() {
                    SocketAddr::from(([127, 0, 0, 1], bound.port()))
                } else {
                    SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], bound.port()))
                };
                if !extra_addrs.contains(&loopback) {
                    extra_addrs.push(loopback);
                }
            }
        }
        let ticket_generation = self.pairing_ticket_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let ticket = self.transport.open_pairing_ticket(extra_addrs);
        let uri = ticket.to_uri();
        let addrs: Vec<String> = ticket.addrs.iter().map(|a| a.to_string()).collect();
        debug!(
            slug = %self.slug,
            expires_at_unix_ms = ticket.expires_at_unix_ms,
            addrs = ?addrs,
            "generated pairing ticket"
        );
        self.engine.emit_event(SyncEvent::PairingTicketOpened {
            expires_at_unix_ms: ticket.expires_at_unix_ms,
            addrs: addrs.clone(),
        });
        let ticket_gen = Arc::clone(&self.pairing_ticket_gen);
        let transport = self.transport.clone();
        let engine = self.engine.clone();
        let wait_ms = ticket.expires_at_unix_ms.saturating_sub(now_unix_ms()) + 50;
        let expiry_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            if ticket_gen.load(Ordering::SeqCst) == ticket_generation && !transport.is_pairing_open() {
                debug!("pairing ticket expired before use");
                engine.emit_event(SyncEvent::PairingTicketClosed {
                    reason: "expired".into(),
                });
            }
        });
        self.tasks.lock().expect("tasks lock poisoned").push(expiry_task);
        Ok(json!({
            "ticket": uri,
            "device_id": ticket.device_id.to_hex(),
            "expires_at_unix_ms": ticket.expires_at_unix_ms,
            "addrs": addrs,
        }))
    }

    async fn cmd_sync_join(&self, params: Value) -> Result<Value, HostError> {
        let uri = params
            .get("ticket")
            .and_then(Value::as_str)
            .ok_or_else(|| HostError::Rpc {
                code: -32602,
                message: "sync.join requires string parameter `ticket`".into(),
            })?;
        self.join_with_ticket_uri(uri).await
    }

    async fn join_with_ticket_uri(&self, uri: &str) -> Result<Value, HostError> {
        let ticket = PairingTicket::from_uri(uri)?;
        let outcome = self.transport.pair_with_ticket(&ticket).await?;
        self.save_roster()?;
        self.engine.emit_event(SyncEvent::PairingCompleted {
            device_id: outcome.device_id,
            label: outcome.label.clone(),
            role: outcome.role,
        });

        // Connect immediately on b"hirn/1" so sync starts without waiting for mDNS.
        let addr = DeviceAddr {
            device_id: outcome.device_id,
            addrs: ticket.addrs.clone(),
            relay_url: ticket.relay_url.clone(),
        };
        let connected = match self.engine.connect_peer(&addr).await {
            Ok(_) => true,
            Err(err) => {
                warn!(peer = %outcome.device_id, %err, "post-pairing connect deferred");
                false
            }
        };

        Ok(json!({
            "paired": true,
            "connected": connected,
            "device_id": outcome.device_id.to_hex(),
            "label": outcome.label,
            "role": outcome.role,
        }))
    }

    async fn cmd_sync_revoke(&self, params: Value) -> Result<Value, HostError> {
        let id_str = params
            .get("device_id")
            .and_then(Value::as_str)
            .ok_or_else(|| HostError::Rpc {
                code: -32602,
                message: "sync.revoke requires string parameter `device_id`".into(),
            })?;
        let target_id = DeviceId::from_hex(id_str)?;
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        let (active_peers, revoked_peers) = {
            let mut roster = self.roster.write().expect("roster lock poisoned");
            roster.introducer_revoke_device(
                &self.keypair,
                target_id,
                reason.clone(),
                now_unix_ms(),
            )?;
            let active = roster.active_peers();
            let revoked: Vec<DeviceId> = roster
                .entries()
                .into_iter()
                .filter(|e| e.revoked)
                .map(|e| e.device_id)
                .collect();
            (active, revoked)
        };
        self.save_roster()?;
        self.engine.emit_event(SyncEvent::PeerRevoked {
            device_id: target_id,
            reason: reason.clone(),
        });
        self.engine.emit_event(SyncEvent::RosterUpdated {
            active_peers,
            revoked_peers,
        });
        self.engine.disconnect_peer(&target_id, "revoked").await;
        self.engine.broadcast_hello().await;
        Ok(json!({
            "revoked": true,
            "device_id": target_id.to_hex(),
            "reason": reason,
        }))
    }

    async fn cmd_sync_connect(&self, params: Value) -> Result<Value, HostError> {
        let id_str = params
            .get("device_id")
            .and_then(Value::as_str)
            .ok_or_else(|| HostError::Rpc {
                code: -32602,
                message: "sync.connect requires string parameter `device_id`".into(),
            })?;
        let device_id = DeviceId::from_hex(id_str)?;
        let addrs: Vec<SocketAddr> = params
            .get("addrs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.parse::<SocketAddr>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let addr = DeviceAddr::new(device_id).with_addrs(addrs);
        let peer_id = self.engine.connect_peer(&addr).await?;
        Ok(json!({ "connected": true, "device_id": peer_id.to_hex() }))
    }

    fn save_roster(&self) -> Result<(), HostError> {
        let snapshot = self.roster.read().expect("roster lock poisoned").clone();
        snapshot.save_to_path(&self.roster_path)?;
        Ok(())
    }

    fn spawn_background_tasks(self: &Arc<Self>) {
        // 1. Incoming completed pairings -> persist roster, emit event, broadcast Hello.
        let mut pairings = self.transport.subscribe_pairings();
        let rt = Arc::clone(self);
        let pairing_task = tokio::spawn(async move {
            loop {
                match pairings.recv().await {
                    Ok(outcome) => {
                        rt.pairing_ticket_gen.fetch_add(1, Ordering::SeqCst);
                        debug!(
                            peer = %outcome.device_id,
                            label = %outcome.label,
                            role = ?outcome.role,
                            "incoming pairing completed"
                        );
                        if let Err(err) = rt.save_roster() {
                            warn!(%err, "failed persisting roster after pairing");
                        }
                        rt.engine.emit_event(SyncEvent::PairingCompleted {
                            device_id: outcome.device_id,
                            label: outcome.label,
                            role: outcome.role,
                        });
                        rt.engine.broadcast_hello().await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // 2. mDNS discovery -> auto-connect trusted paired peers.
        let mut discoveries = self.transport.subscribe_discovery();
        let rt = Arc::clone(self);
        let disc_task = tokio::spawn(async move {
            loop {
                match discoveries.recv().await {
                    Ok(DiscoveryUpdate::Discovered(addr)) => {
                        let trusted = rt
                            .roster
                            .read()
                            .expect("roster lock poisoned")
                            .is_trusted_for_sync(&addr.device_id);
                        let already_connected =
                            rt.transport.active_connection(&addr.device_id).is_some();
                        debug!(
                            peer = %addr.device_id,
                            addrs = ?addr.addrs,
                            trusted,
                            already_connected,
                            "mDNS peer discovered"
                        );
                        rt.engine.emit_event(SyncEvent::PeerDiscovered {
                            device_id: addr.device_id,
                            addrs: addr.addrs.iter().map(ToString::to_string).collect(),
                            trusted,
                        });
                        if trusted && !already_connected {
                            let engine = rt.engine.clone();
                            let peer_id = addr.device_id;
                            tokio::spawn(async move {
                                if let Err(err) = engine.connect_peer(&addr).await {
                                    warn!(peer = %peer_id, %err, "auto-connect to discovered peer failed");
                                }
                            });
                        }
                    }
                    Ok(DiscoveryUpdate::Expired(id)) => {
                        debug!(peer = %id, "mDNS peer expired");
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // 3. Mirror SyncEvent -> JSON-RPC notifications for subscribed IPC clients.
        let mut sync_rx = self.engine.subscribe();
        let sync_notif_tx = self.sync_notif_tx.clone();
        let sync_task = tokio::spawn(async move {
            loop {
                match sync_rx.recv().await {
                    Ok(event) => {
                        let notif = json!({
                            "jsonrpc": "2.0",
                            "method": "sync.event",
                            "params": { "event": event },
                        });
                        let _ = sync_notif_tx.send(notif);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let mut tasks = self.tasks.lock().expect("tasks lock poisoned");
        tasks.push(pairing_task);
        tasks.push(disc_task);
        tasks.push(sync_task);
    }

    fn start_file_watcher(
        &self,
        debounce: Duration,
        flush_interval: Duration,
    ) -> Result<(), HostError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let watch_root = self.canonical_root.clone();
        self.backend
            .lock()
            .expect("DataBackend lock poisoned")
            .start_watching_with_debounce(debounce.max(Duration::from_millis(1)), move |event| {
                let source = if matches!(event.kind, FileEventKind::Removed | FileEventKind::Renamed)
                    || is_schema_path(&event.path)
                {
                    None
                } else {
                    std::fs::read_to_string(event.path.to_fs_path(&watch_root)).ok()
                };
                let _ = tx.send((event, source));
            })?;

        let stop = Arc::clone(&self.watcher_stop);
        let backend = Arc::clone(&self.backend);
        let slug = self.slug.clone();
        let flush = flush_interval.max(Duration::from_millis(50));

        let handle = std::thread::Builder::new()
            .name(format!("hirn-watch-{slug}"))
            .spawn(move || {
                let mut pending_flush: BTreeSet<DocPath> = BTreeSet::new();
                let mut flush_deadline: Option<Instant> = None;

                while !stop.load(Ordering::SeqCst) {
                    let timeout = flush_deadline
                        .map_or(flush, |d| d.saturating_duration_since(Instant::now()))
                        .min(Duration::from_millis(100));
                    match rx.recv_timeout(timeout) {
                        Ok((event, source)) => {
                            if let Ok(mut guard) = backend.lock() {
                                let _ = ingest_host_watch_event(
                                    &mut guard,
                                    event,
                                    source,
                                    &mut pending_flush,
                                    &mut flush_deadline,
                                    flush,
                                );
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if !pending_flush.is_empty()
                                && flush_deadline.is_some_and(|d| Instant::now() >= d)
                            {
                                flush_host_pending(&backend, &mut pending_flush);
                                flush_deadline = None;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if !pending_flush.is_empty() {
                    flush_host_pending(&backend, &mut pending_flush);
                }
            })?;
        *self
            .watcher_thread
            .lock()
            .expect("watcher_thread lock poisoned") = Some(handle);
        Ok(())
    }

    /// Gracefully shut down the IPC server, file watcher, `SyncEngine`, and
    /// release `.hirn/host.lock` on drop (without unlinking the lock file).
    pub async fn shutdown(&self) {
        debug!(slug = %self.slug, "shutting down HostRuntime");
        self.watcher_stop.store(true, Ordering::SeqCst);

        // Shut down IPC server first so no new requests arrive.
        let server = self
            .ipc_server
            .lock()
            .expect("ipc_server lock poisoned")
            .take();
        if let Some(mut srv) = server {
            srv.shutdown().await;
        }

        // Stop watcher and join worker thread.
        let backend = Arc::clone(&self.backend);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = backend.lock() {
                guard.stop_watching();
            }
        })
        .await;
        let thread = self
            .watcher_thread
            .lock()
            .expect("watcher_thread lock poisoned")
            .take();
        if let Some(handle) = thread {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }

        // Detach change listener.
        let listener_id = self.listener_id;
        let backend = Arc::clone(&self.backend);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = backend.lock() {
                guard.remove_change_listener(listener_id);
                let _ = guard.flush_all();
            }
        })
        .await;

        // Abort background tasks and shut down SyncEngine + IrohTransport.
        let tasks: Vec<_> = self.tasks.lock().expect("tasks lock poisoned").drain(..).collect();
        for t in tasks {
            t.abort();
        }
        self.engine.shutdown().await;
        // Release `.hirn/host.lock` only after storage, watcher, IPC, and sync have stopped.
        let _ = self.lock_file.lock().expect("lock_file mutex poisoned").take();
        debug!(slug = %self.slug, "HostRuntime shutdown complete");
    }
}

struct RuntimeRpcHandler {
    runtime: Arc<HostRuntime>,
}

impl IpcRequestHandler for RuntimeRpcHandler {
    fn handle_request<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        sub: &'a mut ConnectionSubscription,
    ) -> Pin<Box<dyn Future<Output = Result<Value, (i64, String)>> + Send + 'a>> {
        Box::pin(async move {
            match method {
                "data.subscribe" => {
                    let methods = params
                        .get("methods")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let doc = params.get("doc").and_then(Value::as_str).map(str::to_string);
                    sub.data_methods = Some(methods);
                    sub.data_doc = doc;
                    let resp = self
                        .runtime
                        .rpc_call(method, params)
                        .await
                        .map_err(host_err_to_rpc)?;
                    Ok(resp)
                }
                "data.unsubscribe" => {
                    sub.data_methods = None;
                    sub.data_doc = None;
                    let resp = self
                        .runtime
                        .rpc_call(method, params)
                        .await
                        .map_err(host_err_to_rpc)?;
                    Ok(resp)
                }
                "sync.subscribe" => {
                    sub.sync_events = true;
                    Ok(json!({ "subscribed": true }))
                }
                "sync.unsubscribe" => {
                    sub.sync_events = false;
                    Ok(json!({ "subscribed": false }))
                }
                other if other.starts_with("sync.") => self
                    .runtime
                    .sync_command(other, params)
                    .await
                    .map_err(host_err_to_rpc),
                other => self
                    .runtime
                    .rpc_call(other, params)
                    .await
                    .map_err(host_err_to_rpc),
            }
        })
    }

    fn subscribe_data_events(&self) -> Option<broadcast::Receiver<Value>> {
        Some(self.runtime.change_tx.subscribe())
    }

    fn subscribe_sync_events(&self) -> Option<broadcast::Receiver<Value>> {
        Some(self.runtime.sync_notif_tx.subscribe())
    }
}

fn host_err_to_rpc(err: HostError) -> (i64, String) {
    match err {
        HostError::Rpc { code, message } => (code, message),
        other => (-32603, other.to_string()),
    }
}

fn is_schema_path(path: &DocPath) -> bool {
    let lower = path.as_str().to_ascii_lowercase();
    lower == "schema.toml" || lower.ends_with("/schema.toml")
}

fn ingest_host_watch_event(
    backend: &mut DataBackend,
    event: hirn_data::FileEvent,
    source: Option<String>,
    pending_flush: &mut BTreeSet<DocPath>,
    flush_deadline: &mut Option<Instant>,
    flush: Duration,
) -> bool {
    let path = event.path;
    debug!(%path, kind = ?event.kind, from = ?event.from, "file watcher event");
    if is_schema_path(&path) {
        match backend.reload_schemas() {
            Ok(()) => return true,
            Err(err) => {
                warn!(%path, %err, "host watcher schema reload failed");
                return false;
            }
        }
    }
    match (event.kind, event.from, source) {
        (FileEventKind::Renamed, Some(from), _) => {
            pending_flush.remove(&from);
            match backend.apply_external_rename(&from, &path) {
                Ok(()) => true,
                Err(err) => {
                    warn!(%from, %path, %err, "host watcher rename ingestion failed");
                    false
                }
            }
        }
        (FileEventKind::Removed, _, _) => {
            pending_flush.remove(&path);
            match backend.apply_external_delete(&path) {
                Ok(()) => true,
                Err(err) => {
                    warn!(%path, %err, "host watcher delete ingestion failed");
                    false
                }
            }
        }
        (_, _, Some(source)) => match backend.apply_external_edit(&path, &source) {
            Ok(()) => {
                pending_flush.insert(path);
                flush_deadline.get_or_insert_with(|| Instant::now() + flush);
                true
            }
            Err(err) => {
                warn!(%path, %err, "host watcher edit ingestion failed");
                false
            }
        },
        (_, _, None) => false,
    }
}

fn flush_host_pending(backend: &Arc<Mutex<DataBackend>>, pending: &mut BTreeSet<DocPath>) {
    let paths: Vec<DocPath> = std::mem::take(pending).into_iter().collect();
    if let Ok(mut guard) = backend.lock() {
        for path in paths {
            match guard.flush(&path) {
                Ok(()) => debug!(%path, "flushed watcher-ingested document"),
                Err(err) => warn!(%path, %err, "failed flushing watcher-ingested document"),
            }
        }
    }
}

fn data_event_to_notification(event: &DataEvent) -> Option<Value> {
    let (doc_path, operation) = match event {
        DataEvent::DocUpdated {
            path,
            origin: EventOrigin::ExternalDisk,
            ..
        } => (path.clone(), "externalEdit"),
        DataEvent::DocUpdated {
            path,
            origin: EventOrigin::RemoteSync,
            ..
        } => (path.clone(), "remoteUpdate"),
        DataEvent::DocRenamed {
            to,
            origin: EventOrigin::ExternalDisk | EventOrigin::RemoteSync,
            ..
        } => (to.clone(), "rename"),
        DataEvent::DocDeleted {
            path,
            origin: EventOrigin::ExternalDisk | EventOrigin::RemoteSync,
            ..
        } => (path.clone(), "deleteDoc"),
        DataEvent::ConflictCreated { conflict, .. } => (conflict.clone(), "conflict"),
        DataEvent::SchemaReloaded {
            origin: EventOrigin::ExternalDisk | EventOrigin::RemoteSync,
        } => (DocPath::new(""), "schemaReloaded"),
        _ => return None,
    };
    Some(json!({
        "jsonrpc": "2.0",
        "method": "data.subscription.event",
        "params": {
            "event": {
                "doc_path": doc_path.as_str(),
                "handles": [],
                "operation": operation,
            }
        }
    }))
}

fn default_device_label() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "hirn-cli".to_string())
}
