//! ADR 0002 stream header / length-prefixed framing and ADR 0003 `postcard` messages.

use crate::error::WireError;
use crate::roster::{DeviceRole, RosterRecord};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Wire format version for `b"hirn/1"` stream headers.
pub const WIRE_VERSION: u8 = 1;

/// Sync protocol version carried in `ControlMsg::Hello` and pairing requests.
pub const PROTOCOL_VERSION: u8 = 1;

/// Maximum length of a single wire frame payload (16 MiB per ADR 0002).
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// ALPN for authenticated paired-Device sync connections.
pub const ALPN_SYNC: &[u8] = b"hirn/1";

/// ALPN mounted only while a single-use Pairing Ticket is active.
pub const ALPN_PAIR: &[u8] = b"hirn/pair/1";

/// Logical multiplexed Channel identifier inside a `DeviceConnection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ChannelId {
    /// CRDT & manifest synchronization channel (`channel_id = 1`).
    DataSync = 1,
    /// Reserved for remote `data-rpc` (`channel_id = 2`).
    DataRpc = 2,
    /// Reserved for Agent Client Protocol (`channel_id = 3`).
    Acp = 3,
}

impl ChannelId {
    pub fn to_byte(self) -> u8 {
        self as u8
    }

    pub fn from_byte(byte: u8) -> Result<Self, WireError> {
        match byte {
            1 => Ok(Self::DataSync),
            2 => Ok(Self::DataRpc),
            3 => Ok(Self::Acp),
            other => Err(WireError::UnknownChannel(other)),
        }
    }
}

/// 2-byte stream header `[version: u8, channel_id: u8]` sent at the start of
/// every QUIC stream on `b"hirn/1"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHeader {
    pub version: u8,
    pub channel_id: ChannelId,
}

impl StreamHeader {
    pub const fn new(channel_id: ChannelId) -> Self {
        Self {
            version: WIRE_VERSION,
            channel_id,
        }
    }

    pub const fn encode(self) -> [u8; 2] {
        [self.version, self.channel_id as u8]
    }

    pub fn decode(bytes: [u8; 2]) -> Result<Self, WireError> {
        if bytes[0] != WIRE_VERSION {
            return Err(WireError::UnsupportedVersion(bytes[0]));
        }
        let channel_id = ChannelId::from_byte(bytes[1])?;
        Ok(Self {
            version: bytes[0],
            channel_id,
        })
    }
}

/// Device-level control messages sent over the single control stream per
/// `DeviceConnection` (ADR 0003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello {
        protocol_version: u8,
        roster_records: Vec<RosterRecord>,
        project_slugs: Vec<String>,
    },
}

/// Per-Project synchronization messages sent over dedicated `data-sync` streams
/// (ADR 0003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectSyncMsg {
    OpenProject {
        project_slug: String,
    },
    ManifestState {
        version_vector: Vec<u8>,
    },
    ManifestDelta {
        updates: Vec<u8>,
    },
    DocVectors {
        vectors: Vec<(String, Vec<u8>)>,
    },
    DocDelta {
        doc_id: String,
        is_snapshot: bool,
        bytes: Vec<u8>,
    },
    NeedSchema {
        path: String,
    },
    SchemaFile {
        path: String,
        blake3_hex: String,
        bytes: Vec<u8>,
    },
}

/// Top-level `postcard` envelope distinguishing device-control streams from
/// per-Project `data-sync` streams on `channel_id = 1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataSyncMsg {
    Control(ControlMsg),
    Project(ProjectSyncMsg),
}

/// Messages exchanged on the ephemeral `b"hirn/pair/1"` ALPN during mutual
/// zero-click pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairingMsg {
    Request {
        protocol_version: u8,
        secret: [u8; 16],
        label: String,
        role: DeviceRole,
    },
    Accepted {
        label: String,
        role: DeviceRole,
        roster_records: Vec<RosterRecord>,
    },
    Rejected {
        reason: String,
    },
}

/// Encode a payload into a `u32` big-endian length-prefixed frame, enforcing
/// [`MAX_FRAME_LEN`].
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, WireError> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(WireError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_LEN,
        });
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode a single `u32` big-endian length-prefixed frame from a byte slice,
/// rejecting frames exceeding [`MAX_FRAME_LEN`].
pub fn decode_frame(bytes: &[u8]) -> Result<(&[u8], &[u8]), WireError> {
    if bytes.len() < 4 {
        return Err(WireError::UnexpectedEof);
    }
    let len_bytes: [u8; 4] = bytes[..4].try_into().expect("slice length is 4");
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_LEN {
        return Err(WireError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    let end = 4usize
        .checked_add(len)
        .ok_or(WireError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        })?;
    if bytes.len() < end {
        return Err(WireError::UnexpectedEof);
    }
    Ok((&bytes[4..end], &bytes[end..]))
}

/// Serialize a value with `postcard` and verify it fits inside [`MAX_FRAME_LEN`].
pub fn encode_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, WireError> {
    let bytes = postcard::to_stdvec(msg)?;
    if bytes.len() > MAX_FRAME_LEN {
        return Err(WireError::FrameTooLarge {
            len: bytes.len(),
            max: MAX_FRAME_LEN,
        });
    }
    Ok(bytes)
}

/// Deserialize a `postcard`-encoded message payload.
pub fn decode_message<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    if bytes.len() > MAX_FRAME_LEN {
        return Err(WireError::FrameTooLarge {
            len: bytes.len(),
            max: MAX_FRAME_LEN,
        });
    }
    Ok(postcard::from_bytes(bytes)?)
}

/// Write a 2-byte ADR 0002 [`StreamHeader`] to an async writer.
pub async fn write_stream_header<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: StreamHeader,
) -> Result<(), WireError> {
    writer.write_all(&header.encode()).await?;
    writer.flush().await?;
    Ok(())
}

/// Read and validate a 2-byte ADR 0002 [`StreamHeader`] from an async reader.
pub async fn read_stream_header<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<StreamHeader, WireError> {
    let mut buf = [0u8; 2];
    match reader.read_exact(&mut buf).await {
        Ok(_) => StreamHeader::decode(buf),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(WireError::UnexpectedEof)
        }
        Err(err) => Err(WireError::Io(err)),
    }
}

/// Write a `u32` big-endian length-prefixed frame, enforcing [`MAX_FRAME_LEN`].
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), WireError> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(WireError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_LEN,
        });
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a single `u32` big-endian length-prefixed frame, rejecting frames
/// larger than [`MAX_FRAME_LEN`] before allocating.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, WireError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(WireError::UnexpectedEof);
        }
        Err(err) => return Err(WireError::Io(err)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        return Err(WireError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    let mut payload = vec![0u8; len];
    match reader.read_exact(&mut payload).await {
        Ok(_) => Ok(payload),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(WireError::UnexpectedEof)
        }
        Err(err) => Err(WireError::Io(err)),
    }
}

/// Encode a `postcard` message and write it as a length-prefixed frame.
pub async fn write_message<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), WireError> {
    let bytes = encode_message(msg)?;
    write_frame(writer, &bytes).await
}

/// Read a length-prefixed frame and decode it as a `postcard` message.
pub async fn read_message<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T, WireError> {
    let bytes = read_frame(reader).await?;
    decode_message(&bytes)
}
