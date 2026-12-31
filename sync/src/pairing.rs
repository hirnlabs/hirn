//! Single-use, 5-minute out-of-band Pairing Tickets (`hirn://pair?...`).

use crate::error::PairingError;
use crate::identity::DeviceId;
use data_encoding::BASE64URL_NOPAD;
use rand::Rng;
use std::fmt;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use url::Url;
use zeroize::Zeroize;

/// Default lifetime of a Pairing Ticket (5 minutes per ADR 0001).
pub const PAIRING_TICKET_TTL: Duration = Duration::from_secs(5 * 60);

/// Length in bytes of the one-time pairing secret (128 bits).
pub const PAIRING_SECRET_LEN: usize = 16;

/// Current wall-clock time in Unix milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Short-lived, single-use out-of-band credential carrying the initiator's
/// `DeviceId`, optional reachability hints, and a 128-bit random one-time
/// pairing secret.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingTicket {
    pub device_id: DeviceId,
    secret: [u8; PAIRING_SECRET_LEN],
    pub addrs: Vec<SocketAddr>,
    pub relay_url: Option<String>,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
}

impl Drop for PairingTicket {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl fmt::Debug for PairingTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingTicket")
            .field("device_id", &self.device_id)
            .field("secret", &"<redacted>")
            .field("addrs", &self.addrs)
            .field("relay_url", &self.relay_url)
            .field("created_at_unix_ms", &self.created_at_unix_ms)
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .finish()
    }
}

impl PairingTicket {
    /// Generate a fresh Pairing Ticket valid for [`PAIRING_TICKET_TTL`] (5 min).
    pub fn generate(
        device_id: DeviceId,
        addrs: Vec<SocketAddr>,
        relay_url: Option<String>,
        now_ms: u64,
    ) -> Self {
        Self::generate_with_ttl(device_id, addrs, relay_url, now_ms, PAIRING_TICKET_TTL)
    }

    /// Generate a fresh Pairing Ticket with an explicit TTL (useful for tests).
    pub fn generate_with_ttl(
        device_id: DeviceId,
        addrs: Vec<SocketAddr>,
        relay_url: Option<String>,
        now_ms: u64,
        ttl: Duration,
    ) -> Self {
        let mut secret = [0u8; PAIRING_SECRET_LEN];
        rand::rng().fill_bytes(&mut secret);
        let ttl_ms = ttl.as_millis() as u64;
        Self {
            device_id,
            secret,
            addrs,
            relay_url,
            created_at_unix_ms: now_ms,
            expires_at_unix_ms: now_ms.saturating_add(ttl_ms),
        }
    }

    /// Access the raw 128-bit one-time pairing secret.
    pub fn secret(&self) -> &[u8; PAIRING_SECRET_LEN] {
        &self.secret
    }

    /// Check whether this ticket is expired at `now_ms`.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_unix_ms
    }

    /// Constant-time verification of a candidate 128-bit secret.
    pub fn verify_secret(&self, candidate: &[u8; PAIRING_SECRET_LEN]) -> bool {
        bool::from(self.secret.ct_eq(candidate))
    }

    /// Encode this Pairing Ticket as a pasteable `hirn://pair?...` URI.
    pub fn to_uri(&self) -> String {
        let mut url = Url::parse("hirn://pair").expect("static URI is valid");
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("device", &self.device_id.to_hex());
            pairs.append_pair("secret", &BASE64URL_NOPAD.encode(&self.secret));
            pairs.append_pair("created", &self.created_at_unix_ms.to_string());
            pairs.append_pair("expires", &self.expires_at_unix_ms.to_string());
            for addr in &self.addrs {
                pairs.append_pair("addr", &addr.to_string());
            }
            if let Some(relay) = &self.relay_url {
                pairs.append_pair("relay", relay);
            }
        }
        url.into()
    }

    /// Decode and structurally validate a `hirn://pair?...` URI.
    pub fn from_uri(uri: &str) -> Result<Self, PairingError> {
        let url = Url::parse(uri.trim()).map_err(|e| PairingError::InvalidUri(e.to_string()))?;
        if url.scheme() != "hirn" || url.host_str() != Some("pair") {
            return Err(PairingError::InvalidUri(
                "expected hirn://pair?... scheme and host".into(),
            ));
        }

        let mut device_id = None;
        let mut secret = None;
        let mut created_at_unix_ms = None;
        let mut expires_at_unix_ms = None;
        let mut addrs = Vec::new();
        let mut relay_url = None;

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "device" => {
                    let id = DeviceId::from_hex(&value)
                        .map_err(|e| PairingError::InvalidUri(format!("bad device id: {e}")))?;
                    id.validate()
                        .map_err(|e| PairingError::InvalidUri(format!("invalid device id: {e}")))?;
                    device_id = Some(id);
                }
                "secret" => {
                    let raw = BASE64URL_NOPAD
                        .decode(value.as_bytes())
                        .map_err(|e| PairingError::InvalidUri(format!("bad secret: {e}")))?;
                    let arr: [u8; PAIRING_SECRET_LEN] = raw.try_into().map_err(|_| {
                        PairingError::InvalidUri("secret must be 16 bytes (128 bits)".into())
                    })?;
                    secret = Some(arr);
                }
                "created" => {
                    let ts = value
                        .parse::<u64>()
                        .map_err(|_| PairingError::InvalidUri("invalid created timestamp".into()))?;
                    created_at_unix_ms = Some(ts);
                }
                "expires" => {
                    let ts = value
                        .parse::<u64>()
                        .map_err(|_| PairingError::InvalidUri("invalid expires timestamp".into()))?;
                    expires_at_unix_ms = Some(ts);
                }
                "addr" => {
                    let addr = value.parse::<SocketAddr>().map_err(|e| {
                        PairingError::InvalidUri(format!("invalid addr '{value}': {e}"))
                    })?;
                    addrs.push(addr);
                }
                "relay" => {
                    let parsed = Url::parse(&value).map_err(|e| {
                        PairingError::InvalidUri(format!("invalid relay url '{value}': {e}"))
                    })?;
                    if !matches!(parsed.scheme(), "http" | "https") {
                        return Err(PairingError::InvalidUri(
                            "relay url must use http or https scheme".into(),
                        ));
                    }
                    relay_url = Some(value.into_owned());
                }
                _ => {
                    // Ignore unknown forward-compatible query parameters.
                }
            }
        }

        let device_id =
            device_id.ok_or_else(|| PairingError::InvalidUri("missing device parameter".into()))?;
        let secret =
            secret.ok_or_else(|| PairingError::InvalidUri("missing secret parameter".into()))?;
        let expires_at_unix_ms = expires_at_unix_ms
            .ok_or_else(|| PairingError::InvalidUri("missing expires parameter".into()))?;
        let created_at_unix_ms = created_at_unix_ms.unwrap_or(expires_at_unix_ms);

        Ok(Self {
            device_id,
            secret,
            addrs,
            relay_url,
            created_at_unix_ms,
            expires_at_unix_ms,
        })
    }
}

/// Initiator-side state enforcing single-use and 5-minute TTL invalidation on
/// an active [`PairingTicket`].
#[derive(Debug, Clone)]
pub struct PairingTicketState {
    ticket: PairingTicket,
    consumed: bool,
    cancelled: bool,
}

impl PairingTicketState {
    /// Mount a new active Pairing Ticket.
    pub fn new(ticket: PairingTicket) -> Self {
        Self {
            ticket,
            consumed: false,
            cancelled: false,
        }
    }

    /// Borrow the underlying ticket.
    pub fn ticket(&self) -> &PairingTicket {
        &self.ticket
    }

    /// Return whether the ticket has been consumed.
    pub fn is_consumed(&self) -> bool {
        self.consumed
    }

    /// Return whether the ticket is currently active (not consumed, cancelled,
    /// or expired) at `now_ms`.
    pub fn is_active(&self, now_ms: u64) -> bool {
        !self.consumed && !self.cancelled && !self.ticket.is_expired(now_ms)
    }

    /// Explicitly cancel and tear down this ticket.
    pub fn cancel(&mut self) {
        self.cancelled = true;
    }

    /// Validate a presented secret and immediately consume the ticket on
    /// success so subsequent dials are refused.
    pub fn try_consume(
        &mut self,
        presented_secret: &[u8; PAIRING_SECRET_LEN],
        now_ms: u64,
    ) -> Result<(), PairingError> {
        if self.consumed {
            return Err(PairingError::AlreadyConsumed);
        }
        if self.cancelled {
            return Err(PairingError::NoActiveTicket);
        }
        if self.ticket.is_expired(now_ms) {
            return Err(PairingError::Expired);
        }
        if !self.ticket.verify_secret(presented_secret) {
            return Err(PairingError::InvalidSecret);
        }
        self.consumed = true;
        Ok(())
    }
}
