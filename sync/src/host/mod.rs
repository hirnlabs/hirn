//! Shared Host Runtime, direct `tokio::net` Local IPC, and single-instance
//! host lock (`features = ["host"]`).
//!
//! Pure sync consumers (e.g. Mobile `assistant/` builds) keep `default = []`
//! and never compile OS file watchers, Local IPC, `tokio-util`, or Win32 DACL
//! code (ADR 0004, ADR 0005).

pub mod ipc;
pub mod lock;
pub mod runtime;
#[cfg(windows)]
pub mod security_win;
pub mod session;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;

/// Current major Local IPC protocol version (ADR 0004).
pub const IPC_PROTOCOL_VERSION: u32 = 1;

/// Maximum framed JSON-RPC 2.0 payload size over Local IPC (16 MiB, matching ADR 0002).
pub const MAX_IPC_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Deadline for completing the mandatory `ipc.hello` handshake.
pub const IPC_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded retry deadline when Windows Named Pipe returns `ERROR_PIPE_BUSY` (231).
pub const PIPE_BUSY_RETRY_DEADLINE: Duration = Duration::from_millis(200);

/// Relative filename for the single-instance lock inside `.hirn/`.
pub const HOST_LOCK_FILE: &str = "host.lock";

/// Relative filename for advisory Local IPC metadata inside `.hirn/`.
pub const IPC_METADATA_FILE: &str = "ipc.json";

/// Kind of host process owning a Project's `.hirn/host.lock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    Cli,
    Desktop,
}

impl std::fmt::Display for HostKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cli => f.write_str("cli"),
            Self::Desktop => f.write_str("desktop"),
        }
    }
}

/// Configuration for starting a [`HostRuntime`] or [`HostSession`].
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Host process kind (`cli` or `desktop`).
    pub host_kind: HostKind,
    /// Optional explicit human-readable label for this Device (defaults to hostname or `"hirn-cli"`).
    pub device_label: Option<String>,
    /// Override `HIRN_HOME` directory (defaults to `hirn_home_dir()`).
    pub hirn_home: Option<PathBuf>,
    /// Optional explicit `Project Slug` override; defaults to `.hirn/project.toml`.
    pub project_slug: Option<String>,
    /// Local UDP bind address for `IrohTransport` (`0.0.0.0:0` by default).
    pub bind_addr: std::net::SocketAddr,
    /// Enable LAN mDNS discovery (`true` by default).
    pub enable_mdns: bool,
    /// Optional self-hosted custom relay URL (ADR 0002 seam; `None` keeps `RelayMode::Disabled`).
    pub custom_relay_url: Option<String>,
    /// Optional explicit peer address hints.
    pub peer_addr_hints: Vec<(crate::identity::DeviceId, std::net::SocketAddr)>,
    /// File watcher debounce duration.
    pub watch_debounce: Duration,
    /// Writeback flush interval for watcher-ingested edits.
    pub flush_interval: Duration,
    /// Enable the local file watcher (`true` by default).
    pub enable_watcher: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            host_kind: HostKind::Cli,
            device_label: None,
            hirn_home: None,
            project_slug: None,
            bind_addr: "0.0.0.0:0".parse().expect("static bind addr valid"),
            enable_mdns: true,
            custom_relay_url: None,
            peer_addr_hints: Vec::new(),
            watch_debounce: Duration::from_millis(150),
            flush_interval: Duration::from_millis(hirn_data::FLUSH_INTERVAL_MS),
            enable_watcher: true,
        }
    }
}

/// Errors raised by the Host Runtime, single-instance lock, and Local IPC layer.
#[derive(Debug, Error)]
pub enum HostError {
    #[error("project already hosted by {host_kind} (PID {pid})")]
    HostAlreadyRunning { host_kind: String, pid: u32 },
    #[error("IPC protocol version mismatch: running {host_kind} host (PID {pid}) speaks v{host_version}, client requires v{client_version} — restart host or upgrade CLI")]
    VersionMismatch {
        host_kind: String,
        pid: u32,
        host_version: u32,
        client_version: u32,
    },
    #[error("host ({host_kind}, PID {pid}) did not respond within {timeout_ms} ms")]
    HostTimeout {
        host_kind: String,
        pid: u32,
        timeout_ms: u64,
    },
    #[error("host IPC pipe is busy after retrying for {timeout_ms} ms")]
    PipeBusy { timeout_ms: u64 },
    #[error("no live host listening at endpoint `{endpoint}`")]
    NotRunning { endpoint: String },
    #[error("IPC connection closed")]
    ConnectionClosed,
    #[error("invalid IPC handshake or message: {0}")]
    Protocol(String),
    #[error("RPC error ({code}): {message}")]
    Rpc { code: i64, message: String },
    #[error("identity error: {0}")]
    Identity(#[from] crate::error::IdentityError),
    #[error("roster error: {0}")]
    Roster(#[from] crate::error::RosterError),
    #[error("pairing error: {0}")]
    Pairing(#[from] crate::error::PairingError),
    #[error("transport error: {0}")]
    Transport(#[from] crate::error::TransportError),
    #[error("sync engine error: {0}")]
    Sync(#[from] crate::error::SyncEngineError),
    #[error("data backend error: {0}")]
    Data(#[from] hirn_data::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("task join error: {0}")]
    Join(String),
}

pub use ipc::{IpcClient, IpcHello, IpcRequestHandler, IpcServer};
pub use lock::{
    IpcMetadata, acquire_host_lock, derive_endpoint, project_endpoint_id, read_ipc_metadata,
    try_lock_status, write_ipc_metadata,
};
pub use runtime::HostRuntime;
pub use session::{HostSession, HostSessionMode};
