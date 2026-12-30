//! LAN-first `iroh` (`v1.7`) implementation of [`DeviceTransport`].
//!
//! Defaults strictly to `RelayMode::Disabled` with NO public n0 relays or
//! Pkarr DNS publishing (ADR 0002). An opt-in custom `RelayUrl` seam is
//! exposed for future self-hosted relay integration (HIR-110).

use super::{
    BoxFuture, ChannelReceiver, ChannelSender, ChannelStream, ConnectionPool, DeviceAddr,
    DeviceConnection, DeviceTransport, DiscoveryUpdate, TieBreakOutcome,
};
use crate::error::{PairingError, TransportError};
use crate::identity::{DeviceId, DeviceKeypair};
use crate::pairing::{PairingTicket, PairingTicketState, now_unix_ms};
use crate::roster::{DeviceRole, DeviceRoster};
use crate::wire::{
    ALPN_PAIR, ALPN_SYNC, ChannelId, PROTOCOL_VERSION, PairingMsg, StreamHeader, read_frame,
    read_message, read_stream_header, write_frame, write_message, write_stream_header,
};
use futures_core::Stream;
use iroh::endpoint::{Connection, Incoming, QuicTransportConfig, RecvStream, SendStream, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

/// Default QUIC keepalive interval (~10s per ADR 0002).
pub const DEFAULT_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Default QUIC max idle timeout (~30s per ADR 0002).
pub const DEFAULT_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

const CLOSE_UNAUTHORIZED: VarInt = VarInt::from_u32(4001);
const CLOSE_REVOKED: VarInt = VarInt::from_u32(4002);
const CLOSE_PAIRING_CLOSED: VarInt = VarInt::from_u32(4003);
const CLOSE_TIE_BREAK: VarInt = VarInt::from_u32(4004);
const CLOSE_SHUTDOWN: VarInt = VarInt::from_u32(4005);

/// Configuration for [`IrohTransport`].
#[derive(Debug, Clone)]
pub struct IrohTransportConfig {
    /// Local UDP bind address (defaults to `0.0.0.0:0`).
    pub bind_addr: SocketAddr,
    /// Enable local-network mDNS discovery (defaults to `true`).
    pub enable_mdns: bool,
    /// Optional self-hosted custom `RelayUrl` seam (ADR 0002).
    /// `None` keeps `RelayMode::Disabled` with zero external traffic.
    pub custom_relay_url: Option<String>,
    /// Optional explicit peer `ip:port` hint overrides (e.g. Tailscale/WireGuard).
    pub peer_addr_hints: Vec<(DeviceId, SocketAddr)>,
    /// QUIC keepalive interval (~10s).
    pub keep_alive_interval: Duration,
    /// QUIC max idle timeout (~30s).
    pub max_idle_timeout: Duration,
}

impl Default for IrohTransportConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:0".parse().expect("static addr valid"),
            enable_mdns: true,
            custom_relay_url: None,
            peer_addr_hints: Vec::new(),
            keep_alive_interval: DEFAULT_KEEP_ALIVE_INTERVAL,
            max_idle_timeout: DEFAULT_MAX_IDLE_TIMEOUT,
        }
    }
}

/// Completed mutual pairing outcome emitted when a joiner consumes a Pairing
/// Ticket on `b"hirn/pair/1"`.
#[derive(Debug, Clone)]
pub struct PairingOutcome {
    pub device_id: DeviceId,
    pub label: String,
    pub role: DeviceRole,
}

/// LAN-first `iroh` P2P transport implementing dual-ALPN auth gates,
/// single-connection multiplexing, deterministic tie-breaking, and mDNS
/// discovery.
#[derive(Clone)]
pub struct IrohTransport {
    local_keypair: DeviceKeypair,
    local_id: DeviceId,
    endpoint: Endpoint,
    roster: Arc<RwLock<DeviceRoster>>,
    pool: ConnectionPool,
    active_ticket: Arc<Mutex<Option<PairingTicketState>>>,
    pairing_tx: broadcast::Sender<PairingOutcome>,
    discovery_tx: broadcast::Sender<DiscoveryUpdate>,
    accept_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Arc<dyn DeviceConnection>>>>,
    closed: Arc<AtomicBool>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    peer_hints: Arc<RwLock<std::collections::HashMap<DeviceId, Vec<SocketAddr>>>>,
}

impl IrohTransport {
    /// Bind a new LAN-first `iroh` endpoint and start its accept loop.
    pub async fn bind(
        keypair: DeviceKeypair,
        roster: Arc<RwLock<DeviceRoster>>,
        config: IrohTransportConfig,
    ) -> Result<Self, TransportError> {
        let local_id = keypair.device_id();
        let secret_key = SecretKey::from_bytes(&keypair.secret_bytes());

        // Enforce LAN-only default: NO public n0 relays, NO Pkarr DNS.
        let relay_desc = config
            .custom_relay_url
            .clone()
            .unwrap_or_else(|| "disabled".to_string());
        let relay_mode = match config.custom_relay_url {
            Some(url_str) => {
                let relay_url: RelayUrl = url_str
                    .parse()
                    .map_err(|e| TransportError::InvalidAddress(format!("bad relay url: {e}")))?;
                RelayMode::custom([relay_url])
            }
            None => RelayMode::Disabled,
        };

        let idle_timeout = config
            .max_idle_timeout
            .try_into()
            .map_err(|e| TransportError::Backend(format!("invalid idle timeout: {e}")))?;
        let quic_cfg = QuicTransportConfig::builder()
            .keep_alive_interval(config.keep_alive_interval)
            .max_idle_timeout(Some(idle_timeout))
            .default_path_keep_alive_interval(config.keep_alive_interval)
            .default_path_max_idle_timeout(config.max_idle_timeout)
            .build();

        // Start with b"hirn/1" ONLY; b"hirn/pair/1" is mounted strictly while
        // a single-use Pairing Ticket is active.
        let builder = Endpoint::builder(presets::Minimal)
            .secret_key(secret_key)
            .relay_mode(relay_mode)
            .clear_address_lookup()
            .alpns(vec![ALPN_SYNC.to_vec()])
            .transport_config(quic_cfg)
            .bind_addr(config.bind_addr)
            .map_err(|e| TransportError::InvalidAddress(e.to_string()))?;

        let endpoint = builder
            .bind()
            .await
            .map_err(|e| TransportError::Backend(format!("iroh bind failed: {e}")))?;

        let (pairing_tx, _) = broadcast::channel(16);
        let (discovery_tx, _) = broadcast::channel(64);
        let (accept_tx, accept_rx) = mpsc::channel(64);

        let mut initial_hints: std::collections::HashMap<DeviceId, Vec<SocketAddr>> =
            std::collections::HashMap::new();
        for (id, addr) in config.peer_addr_hints {
            initial_hints.entry(id).or_default().push(addr);
        }

        let transport = Self {
            local_keypair: keypair,
            local_id,
            endpoint: endpoint.clone(),
            roster,
            pool: ConnectionPool::new(local_id),
            active_ticket: Arc::new(Mutex::new(None)),
            pairing_tx,
            discovery_tx: discovery_tx.clone(),
            accept_rx: Arc::new(tokio::sync::Mutex::new(accept_rx)),
            closed: Arc::new(AtomicBool::new(false)),
            tasks: Arc::new(Mutex::new(Vec::new())),
            peer_hints: Arc::new(RwLock::new(initial_hints)),
        };

        // Optional LAN mDNS discovery.
        if config.enable_mdns {
            match MdnsAddressLookup::builder().build(endpoint.id()) {
                Ok(mdns) => {
                    if let Ok(lookup) = endpoint.address_lookup() {
                        lookup.add(mdns.clone());
                    }
                    let tx = discovery_tx.clone();
                    let self_id = local_id;
                    let handle = tokio::spawn(async move {
                        let mut events = mdns.subscribe().await;
                        while let Some(event) =
                            poll_fn(|cx| Pin::new(&mut events).poll_next(cx)).await
                        {
                            match event {
                                DiscoveryEvent::Discovered { endpoint_info, .. } => {
                                    let peer_id =
                                        DeviceId::from_bytes(*endpoint_info.endpoint_id.as_bytes());
                                    if peer_id == self_id {
                                        continue;
                                    }
                                    let addrs: Vec<SocketAddr> =
                                        endpoint_info.data.ip_addrs().copied().collect();
                                    let relay_url = endpoint_info
                                        .data
                                        .relay_urls()
                                        .next()
                                        .map(|u| u.to_string());
                                    trace!(peer = %peer_id, ?addrs, "mDNS peer discovered");
                                    let _ = tx.send(DiscoveryUpdate::Discovered(DeviceAddr {
                                        device_id: peer_id,
                                        addrs,
                                        relay_url,
                                    }));
                                }
                                DiscoveryEvent::Expired { endpoint_id } => {
                                    let peer_id =
                                        DeviceId::from_bytes(*endpoint_id.as_bytes());
                                    trace!(peer = %peer_id, "mDNS peer expired");
                                    let _ = tx.send(DiscoveryUpdate::Expired(peer_id));
                                }
                                _ => {}
                            }
                        }
                    });
                    transport.tasks.lock().expect("tasks lock poisoned").push(handle);
                }
                Err(err) => {
                    warn!(%err, "failed to initialize mDNS address lookup; continuing with explicit addr hints");
                }
            }
        }

        // Spawn incoming QUIC connection accept loop.
        let accept_loop_transport = transport.clone();
        let accept_handle = tokio::spawn(async move {
            accept_loop_transport.run_accept_loop(accept_tx).await;
        });
        transport
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .push(accept_handle);

        debug!(
            device_id = %local_id,
            bound = ?endpoint.bound_sockets(),
            mdns = config.enable_mdns,
            relay = %relay_desc,
            "iroh transport bound"
        );
        Ok(transport)
    }

    /// Return the actual bound UDP socket addresses for this endpoint.
    pub fn bound_addrs(&self) -> Vec<SocketAddr> {
        self.endpoint.bound_sockets()
    }

    /// Return this transport's current [`DeviceAddr`] including direct IP hints.
    pub fn local_addr(&self) -> DeviceAddr {
        let ep_addr = self.endpoint.addr();
        let addrs: Vec<SocketAddr> = ep_addr.ip_addrs().copied().collect();
        let relay_url = ep_addr.relay_urls().next().map(|u| u.to_string());
        DeviceAddr {
            device_id: self.local_id,
            addrs,
            relay_url,
        }
    }

    /// Register an explicit `ip:port` reachability override for a peer.
    pub fn add_peer_addr_hint(&self, peer: DeviceId, addr: SocketAddr) {
        self.peer_hints
            .write()
            .expect("hints lock poisoned")
            .entry(peer)
            .or_default()
            .push(addr);
    }

    /// Subscribe to mDNS discovery updates.
    pub fn subscribe_discovery(&self) -> broadcast::Receiver<DiscoveryUpdate> {
        self.discovery_tx.subscribe()
    }

    /// Subscribe to completed incoming pairing outcomes.
    pub fn subscribe_pairings(&self) -> broadcast::Receiver<PairingOutcome> {
        self.pairing_tx.subscribe()
    }

    /// Access the currently active connection for `peer`, if any.
    pub fn active_connection(&self, peer: &DeviceId) -> Option<Arc<dyn DeviceConnection>> {
        self.pool.get(peer)
    }

    /// List all currently active connections.
    pub fn active_connections(&self) -> Vec<Arc<dyn DeviceConnection>> {
        self.pool.active_connections()
    }

    /// Return whether the `b"hirn/pair/1"` ALPN is currently mounted for an
    /// active Pairing Ticket.
    pub fn is_pairing_open(&self) -> bool {
        self.active_ticket
            .lock()
            .expect("ticket lock poisoned")
            .as_ref()
            .is_some_and(|t| t.is_active(now_unix_ms()))
    }

    /// Mount `b"hirn/pair/1"` for a fresh single-use 5-minute Pairing Ticket.
    pub fn open_pairing_ticket(&self, extra_addrs: Vec<SocketAddr>) -> PairingTicket {
        let mut addrs = self.bound_addrs();
        for addr in extra_addrs {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        let relay_url = self.local_addr().relay_url;
        let ticket = PairingTicket::generate(self.local_id, addrs, relay_url, now_unix_ms());
        debug!(
            device_id = %self.local_id,
            addrs = ?ticket.addrs,
            expires_at_unix_ms = ticket.expires_at_unix_ms,
            "opened pairing ticket (b\"hirn/pair/1\" mounted)"
        );
        self.mount_pairing_ticket(ticket.clone());
        ticket
    }

    /// Mount an explicit [`PairingTicket`] (useful for tests with short TTLs).
    pub fn mount_pairing_ticket(&self, ticket: PairingTicket) {
        let expires_at = ticket.expires_at_unix_ms;
        {
            let mut slot = self.active_ticket.lock().expect("ticket lock poisoned");
            *slot = Some(PairingTicketState::new(ticket));
        }
        self.endpoint
            .set_alpns(vec![ALPN_SYNC.to_vec(), ALPN_PAIR.to_vec()]);

        // Schedule automatic teardown of b"hirn/pair/1" when the ticket expires.
        let now = now_unix_ms();
        let wait_ms = expires_at.saturating_sub(now);
        let active_ticket = self.active_ticket.clone();
        let endpoint = self.endpoint.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            let should_teardown = {
                let mut slot = active_ticket.lock().expect("ticket lock poisoned");
                if let Some(state) = slot.as_ref()
                    && !state.is_active(now_unix_ms())
                {
                    *slot = None;
                    true
                } else {
                    false
                }
            };
            if should_teardown {
                debug!("pairing ticket expired; unmounting b\"hirn/pair/1\"");
                endpoint.set_alpns(vec![ALPN_SYNC.to_vec()]);
            }
        });
        self.tasks.lock().expect("tasks lock poisoned").push(handle);
    }

    /// Cancel any active Pairing Ticket and tear down `b"hirn/pair/1"`.
    pub fn close_pairing_ticket(&self) {
        if let Some(mut state) = self
            .active_ticket
            .lock()
            .expect("ticket lock poisoned")
            .take()
        {
            debug!("closing active pairing ticket (b\"hirn/pair/1\" unmounted)");
            state.cancel();
        }
        self.endpoint.set_alpns(vec![ALPN_SYNC.to_vec()]);
    }

    /// Dial an initiator using a decoded [`PairingTicket`] over `b"hirn/pair/1"`
    /// to complete zero-click mutual pairing.
    pub async fn pair_with_ticket(
        &self,
        ticket: &PairingTicket,
    ) -> Result<PairingOutcome, TransportError> {
        let now = now_unix_ms();
        if ticket.is_expired(now) {
            return Err(PairingError::Expired.into());
        }
        let target_id = EndpointId::from_bytes(ticket.device_id.as_bytes())
            .map_err(|e| TransportError::InvalidAddress(format!("bad device id: {e}")))?;
        let mut ep_addr = EndpointAddr::new(target_id);
        for addr in &ticket.addrs {
            ep_addr = ep_addr.with_ip_addr(*addr);
        }
        if let Some(relay) = &ticket.relay_url {
            let relay_url: RelayUrl = relay
                .parse()
                .map_err(|e| TransportError::InvalidAddress(format!("bad relay url: {e}")))?;
            ep_addr = ep_addr.with_relay_url(relay_url);
        }

        debug!(
            peer = %ticket.device_id,
            addrs = ?ticket.addrs,
            "connecting on b\"hirn/pair/1\" with Pairing Ticket"
        );
        let conn = self
            .endpoint
            .connect(ep_addr, ALPN_PAIR)
            .await
            .map_err(|e| TransportError::Pairing(PairingError::Rejected(e.to_string())))?;

        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| TransportError::ConnectionClosed(e.to_string()))?;

        let (local_label, local_role) = {
            let roster = self.roster.read().expect("roster lock poisoned");
            (roster.local_label().to_string(), roster.local_role())
        };

        write_message(
            &mut send,
            &PairingMsg::Request {
                protocol_version: PROTOCOL_VERSION,
                secret: *ticket.secret(),
                label: local_label,
                role: local_role,
            },
        )
        .await?;

        let response: PairingMsg = tokio::time::timeout(
            Duration::from_secs(10),
            read_message(&mut recv),
        )
        .await
        .map_err(|_| TransportError::Timeout)??;

        conn.close(VarInt::from_u32(0), b"pairing complete");

        match response {
            PairingMsg::Accepted {
                label,
                role,
                roster_records,
            } => {
                let mut roster = self.roster.write().expect("roster lock poisoned");
                roster.record_direct_pairing(ticket.device_id, &label, role, now_unix_ms())?;
                let (_accepted, errs) = roster.merge_records(roster_records);
                if !errs.is_empty() {
                    debug!(count = errs.len(), "ignored unauthorized roster records during pairing");
                }
                debug!(peer = %ticket.device_id, %label, ?role, "pairing accepted by initiator");
                Ok(PairingOutcome {
                    device_id: ticket.device_id,
                    label,
                    role,
                })
            }
            PairingMsg::Rejected { reason } => {
                debug!(peer = %ticket.device_id, %reason, "pairing rejected by initiator");
                Err(PairingError::Rejected(reason).into())
            }
            PairingMsg::Request { .. } => {
                Err(PairingError::Rejected("unexpected pairing request response".into()).into())
            }
        }
    }

    /// Dial a paired Device directly on `b"hirn/1"` using explicit addresses
    /// (bypassing local tie-break reuse? No — applies standard tie-break).
    fn resolve_endpoint_addr(&self, peer: &DeviceAddr) -> Result<EndpointAddr, TransportError> {
        let ep_id = EndpointId::from_bytes(peer.device_id.as_bytes())
            .map_err(|e| TransportError::InvalidAddress(format!("bad device id: {e}")))?;
        let mut ep_addr = EndpointAddr::new(ep_id);
        for addr in &peer.addrs {
            ep_addr = ep_addr.with_ip_addr(*addr);
        }
        if let Some(hints) = self
            .peer_hints
            .read()
            .expect("hints lock poisoned")
            .get(&peer.device_id)
        {
            for addr in hints {
                ep_addr = ep_addr.with_ip_addr(*addr);
            }
        }
        if let Some(relay) = &peer.relay_url {
            let relay_url: RelayUrl = relay
                .parse()
                .map_err(|e| TransportError::InvalidAddress(format!("bad relay url: {e}")))?;
            ep_addr = ep_addr.with_relay_url(relay_url);
        }
        Ok(ep_addr)
    }

    async fn run_accept_loop(&self, accept_tx: mpsc::Sender<Arc<dyn DeviceConnection>>) {
        while let Some(incoming) = self.endpoint.accept().await {
            if self.closed.load(Ordering::SeqCst) {
                incoming.refuse();
                break;
            }
            let this = self.clone();
            let tx = accept_tx.clone();
            tokio::spawn(async move {
                this.handle_incoming(incoming, tx).await;
            });
        }
    }

    async fn handle_incoming(
        &self,
        incoming: Incoming,
        accept_tx: mpsc::Sender<Arc<dyn DeviceConnection>>,
    ) {
        let Ok(mut accepting) = incoming.accept() else {
            return;
        };
        let Ok(alpn) = accepting.alpn().await else {
            return;
        };

        if alpn == ALPN_PAIR {
            if !self.is_pairing_open() {
                debug!("rejecting b\"hirn/pair/1\": no active Pairing Ticket");
                drop(accepting);
                return;
            }
            let Ok(conn) = accepting.await else {
                return;
            };
            debug!(peer = %DeviceId::from_bytes(*conn.remote_id().as_bytes()), "accepted incoming b\"hirn/pair/1\" connection");
            self.handle_pairing_connection(conn).await;
        } else if alpn == ALPN_SYNC {
            let Ok(conn) = accepting.await else {
                return;
            };
            let remote_id = DeviceId::from_bytes(*conn.remote_id().as_bytes());
            debug!(%remote_id, "incoming b\"hirn/1\" connection");
            // Strict Device Roster membership gate BEFORE reading any application bytes.
            {
                let roster = self.roster.read().expect("roster lock poisoned");
                if roster.is_revoked(&remote_id) {
                    debug!(%remote_id, "rejecting b\"hirn/1\": peer is Revoked");
                    conn.close(CLOSE_REVOKED, b"revoked");
                    return;
                }
                if !roster.is_trusted_for_sync(&remote_id) {
                    debug!(%remote_id, "rejecting b\"hirn/1\": peer is not paired");
                    conn.close(CLOSE_UNAUTHORIZED, b"unauthorized");
                    return;
                }
            }

            let wrapped: Arc<dyn DeviceConnection> = Arc::new(IrohConnection {
                remote_id,
                initiated_locally: false,
                conn,
            });
            match self.pool.insert_or_tie_break(wrapped) {
                TieBreakOutcome::KeptNew(c) => {
                    debug!(%remote_id, "accepted incoming b\"hirn/1\" connection into pool");
                    let _ = accept_tx.send(c).await;
                }
                TieBreakOutcome::KeptExisting(_) => {
                    trace!(%remote_id, "dropped duplicate incoming connection during tie-break");
                }
            }
        } else {
            debug!(?alpn, "rejecting unknown ALPN");
            drop(accepting);
        }
    }

    async fn handle_pairing_connection(&self, conn: Connection) {
        let remote_id = DeviceId::from_bytes(*conn.remote_id().as_bytes());
        let accepted = tokio::time::timeout(Duration::from_secs(5), conn.accept_bi()).await;
        let Ok(Ok((mut send, mut recv))) = accepted else {
            conn.close(CLOSE_PAIRING_CLOSED, b"pairing stream failed");
            return;
        };

        let msg_res: Result<PairingMsg, _> =
            match tokio::time::timeout(Duration::from_secs(5), read_message(&mut recv)).await {
                Ok(res) => res,
                Err(_) => {
                    conn.close(CLOSE_PAIRING_CLOSED, b"pairing timeout");
                    return;
                }
            };

        let Ok(PairingMsg::Request {
            protocol_version,
            secret,
            label,
            role,
        }) = msg_res
        else {
            let _ = write_message(
                &mut send,
                &PairingMsg::Rejected {
                    reason: "invalid pairing request".into(),
                },
            )
            .await;
            let _ = send.finish();
            conn.close(CLOSE_PAIRING_CLOSED, b"invalid pairing request");
            return;
        };

        if protocol_version != PROTOCOL_VERSION {
            let _ = write_message(
                &mut send,
                &PairingMsg::Rejected {
                    reason: format!("unsupported protocol version {protocol_version}"),
                },
            )
            .await;
            let _ = send.finish();
            conn.close(CLOSE_PAIRING_CLOSED, b"version mismatch");
            return;
        }

        // Validate & atomically consume the single-use ticket.
        let consume_result = {
            let mut slot = self.active_ticket.lock().expect("ticket lock poisoned");
            match slot.as_mut() {
                None => Err(PairingError::NoActiveTicket),
                Some(state) => {
                    let res = state.try_consume(&secret, now_unix_ms());
                    if res.is_ok() || matches!(res, Err(PairingError::Expired | PairingError::AlreadyConsumed)) {
                        *slot = None;
                    }
                    res
                }
            }
        };

        if let Err(err) = consume_result {
            debug!(peer = %remote_id, %err, "rejecting incoming pairing request");
            if !self.is_pairing_open() {
                self.endpoint.set_alpns(vec![ALPN_SYNC.to_vec()]);
            }
            let _ = write_message(
                &mut send,
                &PairingMsg::Rejected {
                    reason: err.to_string(),
                },
            )
            .await;
            let _ = send.finish();
            conn.close(CLOSE_PAIRING_CLOSED, b"pairing rejected");
            return;
        }

        // Tear down b"hirn/pair/1" immediately once consumed.
        self.endpoint.set_alpns(vec![ALPN_SYNC.to_vec()]);

        let (local_label, local_role, roster_records, record_err) = {
            let mut roster = self.roster.write().expect("roster lock poisoned");
            let now = now_unix_ms();
            let err = roster
                .record_direct_pairing(remote_id, &label, role, now)
                .err();
            if err.is_none() && roster.local_role().is_introducer() {
                let _ = roster.introducer_add_device(
                    &self.local_keypair,
                    remote_id,
                    &label,
                    role,
                    now,
                );
            }
            (
                roster.local_label().to_string(),
                roster.local_role(),
                roster.records().to_vec(),
                err,
            )
        };

        if let Some(err) = record_err {
            let _ = write_message(
                &mut send,
                &PairingMsg::Rejected {
                    reason: err.to_string(),
                },
            )
            .await;
            let _ = send.finish();
            conn.close(CLOSE_REVOKED, b"device revoked");
            return;
        }

        let _ = write_message(
            &mut send,
            &PairingMsg::Accepted {
                label: local_label,
                role: local_role,
                roster_records,
            },
        )
        .await;
        let _ = send.finish();
        debug!(peer = %remote_id, %label, ?role, "incoming pairing request accepted; ticket consumed");
        let _ = self.pairing_tx.send(PairingOutcome {
            device_id: remote_id,
            label,
            role,
        });
        // Allow the final ACK packet to flush cleanly before closing.
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn.close(VarInt::from_u32(0), b"pairing complete");
    }
}

impl DeviceTransport for IrohTransport {
    fn local_device_id(&self) -> DeviceId {
        self.local_id
    }

    fn connect(
        &self,
        peer: &DeviceAddr,
    ) -> BoxFuture<'_, Result<Arc<dyn DeviceConnection>, TransportError>> {
        let peer = peer.clone();
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("transport shut down".into()));
            }
            {
                let roster = self.roster.read().expect("roster lock poisoned");
                if roster.is_revoked(&peer.device_id) {
                    return Err(TransportError::RevokedPeer(peer.device_id));
                }
                if !roster.is_trusted_for_sync(&peer.device_id) {
                    return Err(TransportError::UnauthorizedPeer(peer.device_id));
                }
            }
            if let Some(existing) = self.pool.get(&peer.device_id) {
                return Ok(existing);
            }

            let ep_addr = self.resolve_endpoint_addr(&peer)?;
            debug!(peer = %peer.device_id, addrs = ?ep_addr.ip_addrs().collect::<Vec<_>>(), "dialing peer on b\"hirn/1\"");
            let conn = self
                .endpoint
                .connect(ep_addr, ALPN_SYNC)
                .await
                .map_err(|e| TransportError::ConnectionClosed(format!("connect failed: {e}")))?;
            let remote_id = DeviceId::from_bytes(*conn.remote_id().as_bytes());
            debug!(peer = %remote_id, "outbound b\"hirn/1\" connection established");
            let wrapped: Arc<dyn DeviceConnection> = Arc::new(IrohConnection {
                remote_id,
                initiated_locally: true,
                conn,
            });
            match self.pool.insert_or_tie_break(wrapped) {
                TieBreakOutcome::KeptNew(c) | TieBreakOutcome::KeptExisting(c) => Ok(c),
            }
        })
    }

    fn accept(&self) -> BoxFuture<'_, Result<Arc<dyn DeviceConnection>, TransportError>> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("transport shut down".into()));
            }
            let conn = {
                let mut rx = self.accept_rx.lock().await;
                rx.recv().await
            };
            conn.ok_or_else(|| TransportError::ConnectionClosed("accept loop ended".into()))
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.closed.store(true, Ordering::SeqCst);
            self.close_pairing_ticket();
            self.pool.close_all("transport shutdown");
            self.endpoint.close().await;
            let tasks: Vec<_> = self.tasks.lock().expect("tasks lock poisoned").drain(..).collect();
            for handle in tasks {
                handle.abort();
            }
        })
    }
}

struct IrohConnection {
    remote_id: DeviceId,
    initiated_locally: bool,
    conn: Connection,
}

impl DeviceConnection for IrohConnection {
    fn remote_device_id(&self) -> DeviceId {
        self.remote_id
    }

    fn initiated_locally(&self) -> bool {
        self.initiated_locally
    }

    fn open_channel(
        &self,
        channel_id: ChannelId,
    ) -> BoxFuture<'_, Result<ChannelStream, TransportError>> {
        Box::pin(async move {
            let (mut send, recv) = self
                .conn
                .open_bi()
                .await
                .map_err(|e| TransportError::ConnectionClosed(e.to_string()))?;
            write_stream_header(&mut send, StreamHeader::new(channel_id)).await?;
            Ok(ChannelStream::new(
                channel_id,
                Box::new(IrohSender { send }),
                Box::new(IrohReceiver { recv }),
            ))
        })
    }

    fn accept_channel(&self) -> BoxFuture<'_, Result<ChannelStream, TransportError>> {
        Box::pin(async move {
            let (send, mut recv) = self
                .conn
                .accept_bi()
                .await
                .map_err(|e| TransportError::ConnectionClosed(e.to_string()))?;
            let header = read_stream_header(&mut recv).await?;
            Ok(ChannelStream::new(
                header.channel_id,
                Box::new(IrohSender { send }),
                Box::new(IrohReceiver { recv }),
            ))
        })
    }

    fn close(&self, reason: &str) {
        let code = if reason.contains("tie-break") {
            CLOSE_TIE_BREAK
        } else {
            CLOSE_SHUTDOWN
        };
        self.conn.close(code, reason.as_bytes());
    }

    fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }
}

struct IrohSender {
    send: SendStream,
}

impl ChannelSender for IrohSender {
    fn send_frame<'a>(&'a mut self, payload: &'a [u8]) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            write_frame(&mut self.send, payload).await?;
            Ok(())
        })
    }

    fn finish<'a>(&'a mut self) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            self.send
                .finish()
                .map_err(|e| TransportError::ConnectionClosed(e.to_string()))
        })
    }
}

struct IrohReceiver {
    recv: RecvStream,
}

impl ChannelReceiver for IrohReceiver {
    fn recv_frame<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<u8>, TransportError>> {
        Box::pin(async move { Ok(read_frame(&mut self.recv).await?) })
    }
}
