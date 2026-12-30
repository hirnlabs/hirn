//! Narrow `DeviceTransport` / `DeviceConnection` / `ChannelStream` traits,
//! shared tie-breaking and backoff helpers, plus `MemoryTransport` and
//! LAN-first `IrohTransport`.

pub mod iroh_transport;
pub mod memory;

use crate::error::TransportError;
use crate::identity::DeviceId;
use crate::wire::{ChannelId, decode_message, encode_message};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Boxed, `Send` future returned by object-safe transport traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Reachability descriptor for dialing a paired Device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAddr {
    pub device_id: DeviceId,
    pub addrs: Vec<SocketAddr>,
    pub relay_url: Option<String>,
}

impl DeviceAddr {
    pub fn new(device_id: DeviceId) -> Self {
        Self {
            device_id,
            addrs: Vec::new(),
            relay_url: None,
        }
    }

    pub fn with_addrs(mut self, addrs: impl IntoIterator<Item = SocketAddr>) -> Self {
        self.addrs.extend(addrs);
        self
    }

    pub fn with_relay_url(mut self, relay_url: impl Into<String>) -> Self {
        self.relay_url = Some(relay_url.into());
        self
    }
}

/// Discovery notification emitted when a Device appears, refreshes its
/// reachability hints, or expires on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryUpdate {
    Discovered(DeviceAddr),
    Expired(DeviceId),
}

/// Sending half of a multiplexed [`ChannelStream`].
pub trait ChannelSender: Send + Sync + 'static {
    fn send_frame<'a>(&'a mut self, payload: &'a [u8]) -> BoxFuture<'a, Result<(), TransportError>>;
    fn finish<'a>(&'a mut self) -> BoxFuture<'a, Result<(), TransportError>>;
}

/// Receiving half of a multiplexed [`ChannelStream`].
pub trait ChannelReceiver: Send + Sync + 'static {
    fn recv_frame<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<u8>, TransportError>>;
}

/// A typed logical Channel stream (`data-sync`, `data-rpc`, `acp`) multiplexed
/// over a single authenticated [`DeviceConnection`].
pub struct ChannelStream {
    pub channel_id: ChannelId,
    pub send: Box<dyn ChannelSender>,
    pub recv: Box<dyn ChannelReceiver>,
}

impl ChannelStream {
    pub fn new(
        channel_id: ChannelId,
        send: Box<dyn ChannelSender>,
        recv: Box<dyn ChannelReceiver>,
    ) -> Self {
        Self {
            channel_id,
            send,
            recv,
        }
    }

    pub async fn send_frame(&mut self, payload: &[u8]) -> Result<(), TransportError> {
        self.send.send_frame(payload).await
    }

    pub async fn recv_frame(&mut self) -> Result<Vec<u8>, TransportError> {
        self.recv.recv_frame().await
    }

    pub async fn send_msg<T: Serialize>(&mut self, msg: &T) -> Result<(), TransportError> {
        let bytes = encode_message(msg)?;
        self.send_frame(&bytes).await
    }

    pub async fn recv_msg<T: DeserializeOwned>(&mut self) -> Result<T, TransportError> {
        let bytes = self.recv_frame().await?;
        Ok(decode_message(&bytes)?)
    }

    pub async fn finish(&mut self) -> Result<(), TransportError> {
        self.send.finish().await
    }

    /// Split into independent send and receive halves for concurrent I/O.
    pub fn split(self) -> (ChannelId, Box<dyn ChannelSender>, Box<dyn ChannelReceiver>) {
        (self.channel_id, self.send, self.recv)
    }
}

/// Single authenticated peer-to-peer link between two paired Devices.
pub trait DeviceConnection: Send + Sync + 'static {
    fn remote_device_id(&self) -> DeviceId;

    /// `true` if the local Device initiated this connection; `false` if accepted.
    fn initiated_locally(&self) -> bool;

    /// Open a new typed Channel stream carrying the ADR 0002 2-byte header.
    fn open_channel(&self, channel_id: ChannelId) -> BoxFuture<'_, Result<ChannelStream, TransportError>>;

    /// Accept the next incoming typed Channel stream and validate its 2-byte header.
    fn accept_channel(&self) -> BoxFuture<'_, Result<ChannelStream, TransportError>>;

    /// Close this Device Connection cleanly.
    fn close(&self, reason: &str);

    /// Return whether this Device Connection has been closed.
    fn is_closed(&self) -> bool;
}

/// Abstract P2P transport isolating `SyncEngine` from `iroh` details.
pub trait DeviceTransport: Send + Sync + 'static {
    fn local_device_id(&self) -> DeviceId;

    /// Open or reuse the single authenticated Device Connection to a paired Device.
    fn connect(&self, peer: &DeviceAddr) -> BoxFuture<'_, Result<Arc<dyn DeviceConnection>, TransportError>>;

    /// Accept the next authenticated incoming Device Connection from a paired Device.
    fn accept(&self) -> BoxFuture<'_, Result<Arc<dyn DeviceConnection>, TransportError>>;

    /// Shut down the transport cleanly.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

/// Outcome of inserting a connection into [`ConnectionPool`] with ADR 0002
/// deterministic tie-breaking (smaller `DeviceId` initiator wins).
pub enum TieBreakOutcome {
    /// `conn` is now the single active connection for the remote Device.
    KeptNew(Arc<dyn DeviceConnection>),
    /// An existing connection initiated by the smaller `DeviceId` won; the new
    /// duplicate connection has already been closed.
    KeptExisting(Arc<dyn DeviceConnection>),
}

/// Tracks at most one active [`DeviceConnection`] per paired remote Device and
/// enforces ADR 0002 smaller-`DeviceId` tie-breaking on simultaneous dials.
#[derive(Clone, Default)]
pub struct ConnectionPool {
    local_id: Option<DeviceId>,
    conns: Arc<Mutex<HashMap<DeviceId, Arc<dyn DeviceConnection>>>>,
}

impl ConnectionPool {
    pub fn new(local_id: DeviceId) -> Self {
        Self {
            local_id: Some(local_id),
            conns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn initiator_of(&self, conn: &dyn DeviceConnection) -> DeviceId {
        let local = self.local_id.expect("ConnectionPool requires local DeviceId");
        if conn.initiated_locally() {
            local
        } else {
            conn.remote_device_id()
        }
    }

    /// Return the active, non-closed connection for `peer`, if any.
    pub fn get(&self, peer: &DeviceId) -> Option<Arc<dyn DeviceConnection>> {
        let mut guard = self.conns.lock().expect("connection pool lock poisoned");
        if let Some(existing) = guard.get(peer) {
            if !existing.is_closed() {
                return Some(existing.clone());
            }
            guard.remove(peer);
        }
        None
    }

    /// Insert `candidate` applying deterministic smaller-`DeviceId` tie-breaking
    /// when a live duplicate connection already exists.
    pub fn insert_or_tie_break(&self, candidate: Arc<dyn DeviceConnection>) -> TieBreakOutcome {
        let peer = candidate.remote_device_id();
        let candidate_initiator = self.initiator_of(candidate.as_ref());

        let mut to_close: Option<(Arc<dyn DeviceConnection>, &'static str)> = None;
        let outcome = {
            let mut guard = self.conns.lock().expect("connection pool lock poisoned");
            match guard.get(&peer).cloned() {
                Some(existing) if !existing.is_closed() => {
                    if Arc::ptr_eq(&existing, &candidate) {
                        TieBreakOutcome::KeptNew(candidate)
                    } else {
                        let existing_initiator = self.initiator_of(existing.as_ref());
                        if candidate_initiator <= existing_initiator {
                            guard.insert(peer, candidate.clone());
                            to_close = Some((existing, "tie-break: replaced by smaller DeviceId"));
                            TieBreakOutcome::KeptNew(candidate)
                        } else {
                            to_close = Some((candidate, "tie-break: duplicate connection"));
                            TieBreakOutcome::KeptExisting(existing)
                        }
                    }
                }
                _ => {
                    guard.insert(peer, candidate.clone());
                    TieBreakOutcome::KeptNew(candidate)
                }
            }
        };

        if let Some((conn, reason)) = to_close {
            conn.close(reason);
        }
        outcome
    }

    /// Remove `peer` if it matches the currently stored connection pointer.
    pub fn remove_if_same(&self, peer: &DeviceId, conn: &Arc<dyn DeviceConnection>) {
        let mut guard = self.conns.lock().expect("connection pool lock poisoned");
        if guard
            .get(peer)
            .is_some_and(|existing| Arc::ptr_eq(existing, conn))
        {
            guard.remove(peer);
        }
    }

    /// Return all currently active, non-closed connections.
    pub fn active_connections(&self) -> Vec<Arc<dyn DeviceConnection>> {
        let mut guard = self.conns.lock().expect("connection pool lock poisoned");
        guard.retain(|_, c| !c.is_closed());
        guard.values().cloned().collect()
    }

    /// Close all active connections and clear the pool.
    pub fn close_all(&self, reason: &str) {
        let drained: Vec<_> = {
            let mut guard = self.conns.lock().expect("connection pool lock poisoned");
            guard.drain().map(|(_, c)| c).collect()
        };
        for conn in drained {
            conn.close(reason);
        }
    }
}

/// Capped exponential reconnect backoff (`1s -> 30s` with jitter), resetting
/// immediately on mDNS re-announcement or successful connection (ADR 0002).
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    initial: Duration,
    max: Duration,
    current: Duration,
    attempts: u32,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new(Duration::from_secs(1), Duration::from_secs(30))
    }
}

impl ReconnectBackoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            current: initial,
            attempts: 0,
        }
    }

    /// Compute the next backoff delay with symmetric ±20% random jitter.
    pub fn next_delay(&mut self) -> Duration {
        let unit: f64 = rand::random();
        self.next_delay_with_jitter(unit)
    }

    /// Compute the next backoff delay using an explicit `[0.0, 1.0]` jitter
    /// factor (for deterministic tests).
    pub fn next_delay_with_jitter(&mut self, unit_jitter: f64) -> Duration {
        let base = self.current.min(self.max);
        let factor = 0.8 + 0.4 * unit_jitter.clamp(0.0, 1.0);
        let jittered = base.mul_f64(factor).min(self.max);
        self.attempts = self.attempts.saturating_add(1);
        self.current = self.current.saturating_mul(2).min(self.max);
        jittered
    }

    /// Reset backoff to the initial delay (e.g. on mDNS re-announcement or
    /// successful reconnect).
    pub fn reset(&mut self) {
        self.current = self.initial;
        self.attempts = 0;
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

pub use iroh_transport::{IrohTransport, IrohTransportConfig, PairingOutcome};
pub use memory::{FaultConfig, MemoryNetwork, MemoryTransport};
