//! Pure sync core for Hirn (`hirn-sync`).
//!
//! Default features contain identity, single-use Pairing Tickets, signed
//! Device Roster, ADR 0002/0003 wire framing, and transport traits with
//! `MemoryTransport` and LAN-first `IrohTransport` — zero file watcher, zero
//! local IPC, and zero Win32 DACL code.

pub mod engine;
pub mod error;
#[cfg(feature = "host")]
pub mod host;
pub mod identity;
pub mod pairing;
pub mod roster;
pub mod transport;
pub mod wire;

pub use engine::{SyncEngine, SyncEvent};
pub use error::{
    IdentityError, PairingError, RosterError, SyncEngineError, TransportError, WireError,
};
#[cfg(feature = "host")]
pub use host::{
    HOST_LOCK_FILE, HostConfig, HostError, HostKind, HostRuntime, HostSession, HostSessionMode,
    IPC_HANDSHAKE_TIMEOUT, IPC_METADATA_FILE, IPC_PROTOCOL_VERSION, IpcClient, IpcHello,
    IpcMetadata, IpcServer, MAX_IPC_FRAME_LEN, PIPE_BUSY_RETRY_DEADLINE, acquire_host_lock,
    derive_endpoint, project_endpoint_id, read_ipc_metadata, try_lock_status, write_ipc_metadata,
};
pub use identity::{
    DeviceId, DeviceKeypair, FileKeyStore, KeyStore, MemoryKeyStore, hirn_home_dir,
};
pub use pairing::{
    PAIRING_SECRET_LEN, PAIRING_TICKET_TTL, PairingTicket, PairingTicketState, now_unix_ms,
};
pub use roster::{
    DeviceRole, DeviceRoster, DirectPeer, ROSTER_RECORD_VERSION, RosterAction, RosterEntry,
    RosterPayload, RosterRecord, RosterSignature,
};
pub use transport::{
    ChannelReceiver, ChannelSender, ChannelStream, ConnectionPool, DeviceAddr, DeviceConnection,
    DeviceTransport, DiscoveryUpdate, FaultConfig, IrohTransport, IrohTransportConfig,
    MemoryNetwork, MemoryTransport, PairingOutcome, ReconnectBackoff, TieBreakOutcome,
};
pub use wire::{
    ALPN_PAIR, ALPN_SYNC, ChannelId, ControlMsg, DataSyncMsg, MAX_FRAME_LEN, PROTOCOL_VERSION,
    PairingMsg, ProjectSyncMsg, StreamHeader, WIRE_VERSION,
};
