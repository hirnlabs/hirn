//! Error types for `hirn-sync`.

use crate::identity::DeviceId;
use thiserror::Error;

/// Errors raised by device identity and key storage operations.
#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("invalid Ed25519 public key bytes")]
    InvalidPublicKey,
    #[error("invalid Ed25519 signature")]
    InvalidSignature,
    #[error("invalid Device ID hex string: {0}")]
    InvalidHex(String),
    #[error("invalid key file length: expected 32 bytes, got {0}")]
    InvalidKeyLength(usize),
    #[error("could not determine Hirn home directory (set HIRN_HOME or HOME/USERPROFILE)")]
    MissingHomeDir,
    #[error("key store I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Errors raised while encoding, decoding, or validating a Pairing Ticket.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PairingError {
    #[error("invalid Pairing Ticket URI: {0}")]
    InvalidUri(String),
    #[error("Pairing Ticket has expired")]
    Expired,
    #[error("Pairing Ticket has already been consumed")]
    AlreadyConsumed,
    #[error("Pairing Ticket secret mismatch")]
    InvalidSecret,
    #[error("no active Pairing Ticket is currently mounted")]
    NoActiveTicket,
    #[error("pairing rejected by peer: {0}")]
    Rejected(String),
}

/// Errors raised while validating or persisting the signed Device Roster.
#[derive(Debug, Error)]
pub enum RosterError {
    #[error("unsupported RosterRecord version: {0}")]
    UnsupportedVersion(u8),
    #[error("invalid RosterRecord signature from Device {signer}")]
    InvalidSignature { signer: DeviceId },
    #[error("unauthorized RosterRecord signer {signer}: {reason}")]
    UnauthorizedSigner { signer: DeviceId, reason: String },
    #[error("cannot add permanently Revoked Device {0}")]
    DeviceRevoked(DeviceId),
    #[error("serialization error: {0}")]
    Serialization(String),
    #[error("roster I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Errors raised during wire header, frame, or postcard codec operations.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("unsupported wire version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown channel id: {0}")]
    UnknownChannel(u8),
    #[error("frame length {len} exceeds maximum {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
    #[error("unexpected EOF while reading stream")]
    UnexpectedEof,
    #[error("postcard codec error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("wire I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Errors raised by `DeviceTransport`, `DeviceConnection`, or `ChannelStream`.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("unauthorized peer Device ID: {0}")]
    UnauthorizedPeer(DeviceId),
    #[error("peer Device ID is Revoked: {0}")]
    RevokedPeer(DeviceId),
    #[error("pairing failed: {0}")]
    Pairing(#[from] PairingError),
    #[error("wire error: {0}")]
    Wire(#[from] WireError),
    #[error("roster error: {0}")]
    Roster(#[from] RosterError),
    #[error("connection closed: {0}")]
    ConnectionClosed(String),
    #[error("transport dropped duplicate connection during tie-break")]
    TieBreakClosed,
    #[error("timed out waiting for transport operation")]
    Timeout,
    #[error("invalid reachability address: {0}")]
    InvalidAddress(String),
    #[error("transport error: {0}")]
    Backend(String),
}

/// Errors raised by `SyncEngine`.
#[derive(Debug, Error)]
pub enum SyncEngineError {
    #[error("identity error: {0}")]
    Identity(#[from] IdentityError),
    #[error("roster error: {0}")]
    Roster(#[from] RosterError),
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("data backend error: {0}")]
    Data(#[from] hirn_data::Error),
    #[error("unknown Project Slug: {0}")]
    UnknownProject(String),
    #[error("schema hash mismatch for `{path}`: expected {expected}, got {actual}")]
    InvalidSchemaHash {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("blocking task join error: {0}")]
    Join(String),
}
