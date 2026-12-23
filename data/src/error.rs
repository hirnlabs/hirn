//! Shared error type across tiers and RPC.

use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io {
        path: String,
        source: std::io::Error,
    },
    Parse(String),
    Schema(String),
    Loro(String),
    Sqlite(String),
    Graph(String),
    GraphLocked(String),
    Embedding(String),
    NotFound(String),
    Invalid(String),
    StaleIndex(String),
    /// Malformed RPC envelope or unknown method.
    Rpc(String),
    Internal(String),
}

impl Error {
    pub fn io(path: impl AsRef<std::path::Path>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "io error at {path}: {source}"),
            Self::Parse(msg) => write!(f, "parse error: {msg}"),
            Self::Schema(msg) => write!(f, "schema error: {msg}"),
            Self::Loro(msg) => write!(f, "loro error: {msg}"),
            Self::Sqlite(msg) => write!(f, "sqlite error: {msg}"),
            Self::Graph(msg) | Self::GraphLocked(msg) => write!(f, "graph error: {msg}"),
            Self::Embedding(msg) => write!(f, "embedding error: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Invalid(msg) => write!(f, "invalid request: {msg}"),
            Self::StaleIndex(msg) => write!(f, "{msg}"),
            Self::Rpc(msg) => write!(f, "rpc error: {msg}"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value.to_string())
    }
}

impl From<loro::LoroError> for Error {
    fn from(value: loro::LoroError) -> Self {
        Self::Loro(value.to_string())
    }
}

impl From<loro::LoroEncodeError> for Error {
    fn from(value: loro::LoroEncodeError) -> Self {
        Self::Loro(value.to_string())
    }
}

impl From<grafeo::Error> for Error {
    fn from(value: grafeo::Error) -> Self {
        Self::Graph(value.to_string())
    }
}
