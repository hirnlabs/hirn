//! Deterministic, fault-injecting in-memory `DeviceTransport` for sans-I/O
//! protocol tests (drop, reorder, delay, disconnect).

use super::{
    BoxFuture, ChannelReceiver, ChannelSender, ChannelStream, ConnectionPool, DeviceAddr,
    DeviceConnection, DeviceTransport, TieBreakOutcome,
};
use crate::error::TransportError;
use crate::identity::DeviceId;
use crate::roster::DeviceRoster;
use crate::wire::{ChannelId, MAX_FRAME_LEN, StreamHeader};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;

/// Deterministic fault injection policy applied on a directional link
/// `(from_device_id, to_device_id)`.
#[derive(Debug, Clone, Default)]
pub struct FaultConfig {
    /// Drop every Nth frame (`1` drops all, `2` drops every 2nd, etc.).
    pub drop_every_n: Option<usize>,
    /// Buffer this many frames and emit them in reversed order.
    pub reorder_window: usize,
    /// Artificial delivery delay per frame.
    pub delay: Duration,
    /// Close the connection after sending this many frames.
    pub disconnect_after_frames: Option<usize>,
}

#[derive(Default)]
struct NetworkState {
    endpoints: HashMap<DeviceId, mpsc::Sender<Arc<dyn DeviceConnection>>>,
    rosters: HashMap<DeviceId, Arc<RwLock<DeviceRoster>>>,
    faults: HashMap<(DeviceId, DeviceId), FaultConfig>,
}

/// Shared virtual switch connecting [`MemoryTransport`] instances.
#[derive(Clone, Default)]
pub struct MemoryNetwork {
    state: Arc<Mutex<NetworkState>>,
}

impl MemoryNetwork {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create and register a new [`MemoryTransport`] on this network.
    pub fn register(&self, roster: Arc<RwLock<DeviceRoster>>) -> MemoryTransport {
        let local_id = roster.read().expect("roster lock poisoned").local_device_id();
        let (accept_tx, accept_rx) = mpsc::channel(64);
        {
            let mut state = self.state.lock().expect("network lock poisoned");
            state.endpoints.insert(local_id, accept_tx);
            state.rosters.insert(local_id, roster.clone());
        }
        MemoryTransport {
            local_id,
            roster,
            network: self.clone(),
            pool: ConnectionPool::new(local_id),
            accept_rx: Arc::new(tokio::sync::Mutex::new(accept_rx)),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Configure deterministic faults for frames sent from `from` to `to`.
    pub fn set_fault(&self, from: DeviceId, to: DeviceId, fault: FaultConfig) {
        self.state
            .lock()
            .expect("network lock poisoned")
            .faults
            .insert((from, to), fault);
    }

    /// Clear any fault policy for `(from, to)`.
    pub fn clear_fault(&self, from: DeviceId, to: DeviceId) {
        self.state
            .lock()
            .expect("network lock poisoned")
            .faults
            .remove(&(from, to));
    }

    fn fault_for(&self, from: DeviceId, to: DeviceId) -> FaultConfig {
        self.state
            .lock()
            .expect("network lock poisoned")
            .faults
            .get(&(from, to))
            .cloned()
            .unwrap_or_default()
    }
}

/// In-memory [`DeviceTransport`] backed by a shared [`MemoryNetwork`].
#[derive(Clone)]
pub struct MemoryTransport {
    local_id: DeviceId,
    roster: Arc<RwLock<DeviceRoster>>,
    network: MemoryNetwork,
    pool: ConnectionPool,
    accept_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Arc<dyn DeviceConnection>>>>,
    closed: Arc<AtomicBool>,
}

impl MemoryTransport {
    pub fn active_connection(&self, peer: &DeviceId) -> Option<Arc<dyn DeviceConnection>> {
        self.pool.get(peer)
    }

    pub fn active_connections(&self) -> Vec<Arc<dyn DeviceConnection>> {
        self.pool.active_connections()
    }
}

impl DeviceTransport for MemoryTransport {
    fn local_device_id(&self) -> DeviceId {
        self.local_id
    }

    fn connect(
        &self,
        peer: &DeviceAddr,
    ) -> BoxFuture<'_, Result<Arc<dyn DeviceConnection>, TransportError>> {
        let remote_id = peer.device_id;
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("transport shut down".into()));
            }
            // Enforce local roster check.
            {
                let roster = self.roster.read().expect("roster lock poisoned");
                if roster.is_revoked(&remote_id) {
                    return Err(TransportError::RevokedPeer(remote_id));
                }
                if !roster.is_trusted_for_sync(&remote_id) {
                    return Err(TransportError::UnauthorizedPeer(remote_id));
                }
            }
            if let Some(existing) = self.pool.get(&remote_id) {
                return Ok(existing);
            }

            let (remote_accept_tx, remote_roster) = {
                let state = self.network.state.lock().expect("network lock poisoned");
                let tx = state.endpoints.get(&remote_id).cloned().ok_or_else(|| {
                    TransportError::ConnectionClosed(format!("peer {remote_id} unreachable"))
                })?;
                let roster = state.rosters.get(&remote_id).cloned().ok_or_else(|| {
                    TransportError::ConnectionClosed(format!("peer {remote_id} missing roster"))
                })?;
                (tx, roster)
            };

            // Enforce remote roster check simulating b"hirn/1" accept gate.
            {
                let roster = remote_roster.read().expect("roster lock poisoned");
                if roster.is_revoked(&self.local_id) {
                    return Err(TransportError::RevokedPeer(self.local_id));
                }
                if !roster.is_trusted_for_sync(&self.local_id) {
                    return Err(TransportError::UnauthorizedPeer(self.local_id));
                }
            }

            let closed = Arc::new(AtomicBool::new(false));
            let (local_ch_tx, remote_ch_rx) = mpsc::channel(32);
            let (remote_ch_tx, local_ch_rx) = mpsc::channel(32);

            let local_conn: Arc<dyn DeviceConnection> = Arc::new(MemoryConnection {
                local_id: self.local_id,
                remote_id,
                initiated_locally: true,
                network: self.network.clone(),
                open_tx: local_ch_tx,
                accept_rx: Arc::new(tokio::sync::Mutex::new(local_ch_rx)),
                closed: closed.clone(),
            });
            let remote_conn: Arc<dyn DeviceConnection> = Arc::new(MemoryConnection {
                local_id: remote_id,
                remote_id: self.local_id,
                initiated_locally: false,
                network: self.network.clone(),
                open_tx: remote_ch_tx,
                accept_rx: Arc::new(tokio::sync::Mutex::new(remote_ch_rx)),
                closed,
            });

            if remote_accept_tx.send(remote_conn).await.is_err() {
                return Err(TransportError::ConnectionClosed("remote transport closed".into()));
            }

            match self.pool.insert_or_tie_break(local_conn) {
                TieBreakOutcome::KeptNew(c) | TieBreakOutcome::KeptExisting(c) => Ok(c),
            }
        })
    }

    fn accept(&self) -> BoxFuture<'_, Result<Arc<dyn DeviceConnection>, TransportError>> {
        Box::pin(async move {
            loop {
                if self.closed.load(Ordering::SeqCst) {
                    return Err(TransportError::ConnectionClosed("transport shut down".into()));
                }
                let conn = {
                    let mut rx = self.accept_rx.lock().await;
                    rx.recv().await
                };
                let Some(conn) = conn else {
                    return Err(TransportError::ConnectionClosed("accept channel closed".into()));
                };
                let peer_id = conn.remote_device_id();
                {
                    let roster = self.roster.read().expect("roster lock poisoned");
                    if roster.is_revoked(&peer_id) || !roster.is_trusted_for_sync(&peer_id) {
                        conn.close("unauthorized or revoked");
                        continue;
                    }
                }
                match self.pool.insert_or_tie_break(conn) {
                    TieBreakOutcome::KeptNew(c) => return Ok(c),
                    TieBreakOutcome::KeptExisting(_) => continue,
                }
            }
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.closed.store(true, Ordering::SeqCst);
            self.pool.close_all("transport shutdown");
            self.network
                .state
                .lock()
                .expect("network lock poisoned")
                .endpoints
                .remove(&self.local_id);
        })
    }
}

struct PendingChannel {
    header: [u8; 2],
    tx: mpsc::Sender<Vec<u8>>,
    rx: mpsc::Receiver<Vec<u8>>,
}

struct MemoryConnection {
    local_id: DeviceId,
    remote_id: DeviceId,
    initiated_locally: bool,
    network: MemoryNetwork,
    open_tx: mpsc::Sender<PendingChannel>,
    accept_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<PendingChannel>>>,
    closed: Arc<AtomicBool>,
}

impl DeviceConnection for MemoryConnection {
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
            if self.closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("connection closed".into()));
            }
            let (tx_a, rx_b) = mpsc::channel(64);
            let (tx_b, rx_a) = mpsc::channel(64);
            let header = StreamHeader::new(channel_id).encode();
            self.open_tx
                .send(PendingChannel {
                    header,
                    tx: tx_b,
                    rx: rx_b,
                })
                .await
                .map_err(|_| TransportError::ConnectionClosed("remote closed".into()))?;

            Ok(ChannelStream::new(
                channel_id,
                Box::new(MemorySender {
                    from: self.local_id,
                    to: self.remote_id,
                    network: self.network.clone(),
                    tx: Some(tx_a),
                    sent_count: AtomicUsize::new(0),
                    reorder_buf: Vec::new(),
                    conn_closed: self.closed.clone(),
                }),
                Box::new(MemoryReceiver {
                    rx: rx_a,
                    conn_closed: self.closed.clone(),
                }),
            ))
        })
    }

    fn accept_channel(&self) -> BoxFuture<'_, Result<ChannelStream, TransportError>> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("connection closed".into()));
            }
            let pending = {
                let mut rx = self.accept_rx.lock().await;
                rx.recv().await
            };
            let Some(pending) = pending else {
                return Err(TransportError::ConnectionClosed("channel stream closed".into()));
            };
            let header = StreamHeader::decode(pending.header)?;
            Ok(ChannelStream::new(
                header.channel_id,
                Box::new(MemorySender {
                    from: self.local_id,
                    to: self.remote_id,
                    network: self.network.clone(),
                    tx: Some(pending.tx),
                    sent_count: AtomicUsize::new(0),
                    reorder_buf: Vec::new(),
                    conn_closed: self.closed.clone(),
                }),
                Box::new(MemoryReceiver {
                    rx: pending.rx,
                    conn_closed: self.closed.clone(),
                }),
            ))
        })
    }

    fn close(&self, _reason: &str) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

struct MemorySender {
    from: DeviceId,
    to: DeviceId,
    network: MemoryNetwork,
    tx: Option<mpsc::Sender<Vec<u8>>>,
    sent_count: AtomicUsize,
    reorder_buf: Vec<Vec<u8>>,
    conn_closed: Arc<AtomicBool>,
}

impl ChannelSender for MemorySender {
    fn send_frame<'a>(&'a mut self, payload: &'a [u8]) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            if self.conn_closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("connection closed".into()));
            }
            if payload.len() > MAX_FRAME_LEN {
                return Err(TransportError::Wire(crate::error::WireError::FrameTooLarge {
                    len: payload.len(),
                    max: MAX_FRAME_LEN,
                }));
            }
            let idx = self.sent_count.fetch_add(1, Ordering::SeqCst) + 1;
            let fault = self.network.fault_for(self.from, self.to);

            if let Some(limit) = fault.disconnect_after_frames
                && idx > limit
            {
                self.conn_closed.store(true, Ordering::SeqCst);
                self.tx.take();
                return Err(TransportError::ConnectionClosed(
                    "fault injection: disconnect".into(),
                ));
            }
            if let Some(n) = fault.drop_every_n
                && n > 0
                && idx.is_multiple_of(n)
            {
                return Ok(());
            }
            if !fault.delay.is_zero() {
                tokio::time::sleep(fault.delay).await;
            }
            let Some(tx) = &self.tx else {
                return Err(TransportError::ConnectionClosed("sender finished".into()));
            };
            if fault.reorder_window > 1 {
                self.reorder_buf.push(payload.to_vec());
                if self.reorder_buf.len() >= fault.reorder_window {
                    let mut batch: VecDeque<_> = self.reorder_buf.drain(..).rev().collect();
                    while let Some(frame) = batch.pop_front() {
                        tx.send(frame).await.map_err(|_| {
                            TransportError::ConnectionClosed("receiver dropped".into())
                        })?;
                    }
                }
                return Ok(());
            }
            tx.send(payload.to_vec())
                .await
                .map_err(|_| TransportError::ConnectionClosed("receiver dropped".into()))
        })
    }

    fn finish<'a>(&'a mut self) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            if let Some(tx) = self.tx.take() {
                let mut batch: VecDeque<_> = self.reorder_buf.drain(..).rev().collect();
                while let Some(frame) = batch.pop_front() {
                    let _ = tx.send(frame).await;
                }
            }
            Ok(())
        })
    }
}

struct MemoryReceiver {
    rx: mpsc::Receiver<Vec<u8>>,
    conn_closed: Arc<AtomicBool>,
}

impl ChannelReceiver for MemoryReceiver {
    fn recv_frame<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<u8>, TransportError>> {
        Box::pin(async move {
            if self.conn_closed.load(Ordering::SeqCst) {
                return Err(TransportError::ConnectionClosed("connection closed".into()));
            }
            match self.rx.recv().await {
                Some(bytes) => Ok(bytes),
                None => Err(TransportError::ConnectionClosed("stream closed".into())),
            }
        })
    }
}
