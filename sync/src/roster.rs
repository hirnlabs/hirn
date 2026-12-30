//! Append-only Ed25519-signed `DeviceRoster` with asymmetric authority.
//!
//! Only locally trusted Introducer Devices (`DeviceRole::DesktopCli`) may sign
//! `AddDevice` auto-introductions or global `RevokeDevice` tombstones. Mobile
//! Devices cannot auto-introduce or globally revoke, though a Mobile Device can
//! locally unpair a Device without emitting a global tombstone. Permanent
//! Revocations always beat additions, preventing offline peers from
//! resurrecting a Revoked Device.

use crate::error::RosterError;
use crate::identity::{DeviceId, DeviceKeypair, hirn_home_dir, write_private_file};
use data_encoding::HEXLOWER_PERMISSIVE;
use rand::Rng;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// Current schema version for signed `RosterRecord` payloads.
pub const ROSTER_RECORD_VERSION: u8 = 1;

const ROSTER_SIGN_DOMAIN: &[u8] = b"hirn-roster-record-v1\0";

/// Trust role assigned to a Device in the Device Roster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    /// Desktop or headless CLI host permitted to act as an Introducer Device.
    DesktopCli,
    /// Mobile assistant Device; cannot auto-introduce or globally revoke.
    Mobile,
}

impl DeviceRole {
    /// Return whether Devices with this role may act as Introducer Devices.
    pub fn is_introducer(self) -> bool {
        matches!(self, Self::DesktopCli)
    }
}

/// Signed operation inside a [`RosterRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RosterAction {
    AddDevice {
        device_id: DeviceId,
        label: String,
        role: DeviceRole,
    },
    RevokeDevice {
        device_id: DeviceId,
        reason: Option<String>,
    },
}

/// Signed body of a [`RosterRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterPayload {
    pub version: u8,
    pub record_id: [u8; 16],
    pub issued_at_unix_ms: u64,
    pub signer: DeviceId,
    pub action: RosterAction,
}

/// Wrapper for 64-byte Ed25519 signatures that encodes as hex in JSON and raw
/// bytes in binary formats like `postcard`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RosterSignature(pub [u8; 64]);

impl fmt::Debug for RosterSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = HEXLOWER_PERMISSIVE.encode(&self.0);
        write!(f, "RosterSignature({}..)", &hex[..12])
    }
}

impl Serialize for RosterSignature {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&HEXLOWER_PERMISSIVE.encode(&self.0))
        } else {
            serializer.serialize_bytes(&self.0)
        }
    }
}

impl<'de> Deserialize<'de> for RosterSignature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let s = String::deserialize(deserializer)?;
            let decoded = HEXLOWER_PERMISSIVE
                .decode(s.trim().as_bytes())
                .map_err(serde::de::Error::custom)?;
            let arr: [u8; 64] = decoded
                .try_into()
                .map_err(|_| serde::de::Error::custom("signature must be 64 bytes"))?;
            Ok(Self(arr))
        } else {
            struct SigVisitor;
            impl serde::de::Visitor<'_> for SigVisitor {
                type Value = RosterSignature;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("64-byte Ed25519 signature")
                }

                fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                    let arr: [u8; 64] = v
                        .try_into()
                        .map_err(|_| E::invalid_length(v.len(), &self))?;
                    Ok(RosterSignature(arr))
                }
            }
            deserializer.deserialize_bytes(SigVisitor)
        }
    }
}

/// An append-only Ed25519-signed Device Roster record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterRecord {
    pub payload: RosterPayload,
    pub signature: RosterSignature,
}

impl RosterRecord {
    /// Sign a new `RosterRecord` using the given Device's keypair.
    pub fn sign(signer: &DeviceKeypair, action: RosterAction, issued_at_unix_ms: u64) -> Self {
        let mut record_id = [0u8; 16];
        rand::rng().fill_bytes(&mut record_id);
        let payload = RosterPayload {
            version: ROSTER_RECORD_VERSION,
            record_id,
            issued_at_unix_ms,
            signer: signer.device_id(),
            action,
        };
        let bytes = signing_bytes(&payload).expect("RosterPayload postcard encoding cannot fail");
        let signature = RosterSignature(signer.sign(&bytes));
        Self { payload, signature }
    }

    /// Construct a signed `AddDevice` record.
    pub fn add_device(
        signer: &DeviceKeypair,
        device_id: DeviceId,
        label: impl Into<String>,
        role: DeviceRole,
        issued_at_unix_ms: u64,
    ) -> Self {
        Self::sign(
            signer,
            RosterAction::AddDevice {
                device_id,
                label: label.into(),
                role,
            },
            issued_at_unix_ms,
        )
    }

    /// Construct a signed global `RevokeDevice` tombstone record.
    pub fn revoke_device(
        signer: &DeviceKeypair,
        device_id: DeviceId,
        reason: Option<String>,
        issued_at_unix_ms: u64,
    ) -> Self {
        Self::sign(
            signer,
            RosterAction::RevokeDevice { device_id, reason },
            issued_at_unix_ms,
        )
    }

    /// Verify version and Ed25519 signature over the canonical signing bytes.
    pub fn verify_signature(&self) -> Result<(), RosterError> {
        if self.payload.version != ROSTER_RECORD_VERSION {
            return Err(RosterError::UnsupportedVersion(self.payload.version));
        }
        let bytes = signing_bytes(&self.payload)?;
        self.payload
            .signer
            .verify(&bytes, &self.signature.0)
            .map_err(|_| RosterError::InvalidSignature {
                signer: self.payload.signer,
            })
    }
}

fn signing_bytes(payload: &RosterPayload) -> Result<Vec<u8>, RosterError> {
    let encoded =
        postcard::to_stdvec(payload).map_err(|e| RosterError::Serialization(e.to_string()))?;
    let mut buf = Vec::with_capacity(ROSTER_SIGN_DOMAIN.len() + encoded.len());
    buf.extend_from_slice(ROSTER_SIGN_DOMAIN);
    buf.extend_from_slice(&encoded);
    Ok(buf)
}

/// Directly paired Device trust anchor established out-of-band via Pairing Ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectPeer {
    pub device_id: DeviceId,
    pub label: String,
    pub role: DeviceRole,
    pub paired_at_unix_ms: u64,
}

/// Computed effective entry for a Device in the Device Roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub device_id: DeviceId,
    pub label: String,
    pub role: DeviceRole,
    pub added_by: DeviceId,
    pub added_at_unix_ms: u64,
    pub revoked: bool,
    pub revoked_by: Option<DeviceId>,
    pub revoked_at_unix_ms: Option<u64>,
    pub revoke_reason: Option<String>,
    pub locally_unpaired: bool,
}

/// Serializable snapshot persisted to `~/.hirn/roster.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRoster {
    version: u8,
    local_device_id: DeviceId,
    local_label: String,
    local_role: DeviceRole,
    direct_peers: BTreeMap<DeviceId, DirectPeer>,
    records: Vec<RosterRecord>,
    locally_unpaired: BTreeSet<DeviceId>,
}

/// Effective computed trust state derived from `direct_peers` + `records`.
#[derive(Debug, Clone, Default)]
struct RosterState {
    entries: BTreeMap<DeviceId, RosterEntry>,
    revoked: BTreeSet<DeviceId>,
}

/// Mesh-replicated Device Roster enforcing asymmetric Introducer authority,
/// permanent Revocation tombstones, and local-only Mobile unpairing.
#[derive(Debug, Clone)]
pub struct DeviceRoster {
    local_device_id: DeviceId,
    local_label: String,
    local_role: DeviceRole,
    direct_peers: BTreeMap<DeviceId, DirectPeer>,
    records: Vec<RosterRecord>,
    record_ids: BTreeSet<[u8; 16]>,
    locally_unpaired: BTreeSet<DeviceId>,
    state: RosterState,
}

impl DeviceRoster {
    /// Create a fresh Device Roster rooted at the local Device.
    pub fn new(local_device_id: DeviceId, local_label: impl Into<String>, local_role: DeviceRole) -> Self {
        let mut roster = Self {
            local_device_id,
            local_label: local_label.into(),
            local_role,
            direct_peers: BTreeMap::new(),
            records: Vec::new(),
            record_ids: BTreeSet::new(),
            locally_unpaired: BTreeSet::new(),
            state: RosterState::default(),
        };
        roster.recompute();
        roster
    }

    /// Default persistence path: `<hirn_home>/roster.json`.
    pub fn default_path() -> Result<PathBuf, RosterError> {
        let home = hirn_home_dir().map_err(|e| RosterError::Serialization(e.to_string()))?;
        Ok(home.join("roster.json"))
    }

    /// Load a `DeviceRoster` from JSON on disk, re-verifying all record signatures.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, RosterError> {
        let content = std::fs::read_to_string(path.as_ref())?;
        let persisted: PersistedRoster = serde_json::from_str(&content)
            .map_err(|e| RosterError::Serialization(e.to_string()))?;
        if persisted.version != ROSTER_RECORD_VERSION {
            return Err(RosterError::UnsupportedVersion(persisted.version));
        }
        let mut roster = Self::new(
            persisted.local_device_id,
            persisted.local_label,
            persisted.local_role,
        );
        roster.direct_peers = persisted.direct_peers;
        roster.locally_unpaired = persisted.locally_unpaired;
        for record in persisted.records {
            record.verify_signature()?;
            if roster.record_ids.insert(record.payload.record_id) {
                roster.records.push(record);
            }
        }
        roster.recompute();
        Ok(roster)
    }

    /// Load from disk if present, otherwise initialize a fresh roster rooted at
    /// the local Device.
    pub fn load_or_new(
        path: impl AsRef<Path>,
        local_device_id: DeviceId,
        local_label: impl Into<String>,
        local_role: DeviceRole,
    ) -> Result<Self, RosterError> {
        if path.as_ref().exists() {
            Self::load_from_path(path)
        } else {
            Ok(Self::new(local_device_id, local_label, local_role))
        }
    }

    /// Atomically persist the Device Roster as JSON (0600 on Unix).
    pub fn save_to_path(&self, path: impl AsRef<Path>) -> Result<(), RosterError> {
        let persisted = PersistedRoster {
            version: ROSTER_RECORD_VERSION,
            local_device_id: self.local_device_id,
            local_label: self.local_label.clone(),
            local_role: self.local_role,
            direct_peers: self.direct_peers.clone(),
            records: self.records.clone(),
            locally_unpaired: self.locally_unpaired.clone(),
        };
        let json = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| RosterError::Serialization(e.to_string()))?;
        write_private_file(path.as_ref(), &json)?;
        Ok(())
    }

    pub fn local_device_id(&self) -> DeviceId {
        self.local_device_id
    }

    pub fn local_label(&self) -> &str {
        &self.local_label
    }

    pub fn local_role(&self) -> DeviceRole {
        self.local_role
    }

    /// Return all stored append-only signed records for replication.
    pub fn records(&self) -> &[RosterRecord] {
        &self.records
    }

    /// Register a peer paired directly via an out-of-band `PairingTicket`.
    ///
    /// If the peer was previously permanently Revoked, direct pairing refuses
    /// resurrection. Re-pairing a locally unpaired peer clears the local unpair
    /// marker.
    pub fn record_direct_pairing(
        &mut self,
        device_id: DeviceId,
        label: impl Into<String>,
        role: DeviceRole,
        paired_at_unix_ms: u64,
    ) -> Result<(), RosterError> {
        if self.is_revoked(&device_id) {
            return Err(RosterError::DeviceRevoked(device_id));
        }
        self.locally_unpaired.remove(&device_id);
        self.direct_peers.insert(
            device_id,
            DirectPeer {
                device_id,
                label: label.into(),
                role,
                paired_at_unix_ms,
            },
        );
        self.recompute();
        Ok(())
    }

    /// Locally unpair a Device without emitting a global Revocation tombstone.
    ///
    /// Used by Mobile Devices (and optionally Desktop/CLI for local-only
    /// disconnection).
    pub fn local_unpair(&mut self, device_id: &DeviceId) -> bool {
        let was_known =
            self.state.entries.contains_key(device_id) || self.direct_peers.contains_key(device_id);
        self.locally_unpaired.insert(*device_id);
        self.recompute();
        was_known
    }

    /// Check whether a Device has been locally unpaired on this host.
    pub fn is_locally_unpaired(&self, device_id: &DeviceId) -> bool {
        self.locally_unpaired.contains(device_id)
    }

    /// Check whether a Device has a permanent global Revocation tombstone.
    pub fn is_revoked(&self, device_id: &DeviceId) -> bool {
        self.state.revoked.contains(device_id)
    }

    /// Return whether `device_id` is an active, trusted, non-Revoked,
    /// non-locally-unpaired peer allowed on `b"hirn/1"`.
    pub fn is_trusted_for_sync(&self, device_id: &DeviceId) -> bool {
        if *device_id == self.local_device_id {
            return false;
        }
        if self.state.revoked.contains(device_id) || self.locally_unpaired.contains(device_id) {
            return false;
        }
        self.state.entries.contains_key(device_id)
    }

    /// Return whether `device_id` is currently a trusted, non-Revoked Introducer
    /// Device (`DesktopCli`).
    pub fn is_trusted_introducer(&self, device_id: &DeviceId) -> bool {
        if self.state.revoked.contains(device_id) || self.locally_unpaired.contains(device_id) {
            return false;
        }
        if *device_id == self.local_device_id {
            return self.local_role.is_introducer();
        }
        self.state
            .entries
            .get(device_id)
            .is_some_and(|e| !e.revoked && e.role.is_introducer())
    }

    /// Look up the computed entry for `device_id`.
    pub fn entry(&self, device_id: &DeviceId) -> Option<&RosterEntry> {
        self.state.entries.get(device_id)
    }

    /// Return all known effective Device entries (including local and revoked).
    pub fn entries(&self) -> Vec<&RosterEntry> {
        self.state.entries.values().collect()
    }

    /// Return all peers currently allowed to connect on `b"hirn/1"`.
    pub fn active_peers(&self) -> Vec<DeviceId> {
        self.state
            .entries
            .keys()
            .copied()
            .filter(|id| self.is_trusted_for_sync(id))
            .collect()
    }

    /// Sign and apply an `AddDevice` record as the local Introducer Device.
    pub fn introducer_add_device(
        &mut self,
        signer: &DeviceKeypair,
        device_id: DeviceId,
        label: impl Into<String>,
        role: DeviceRole,
        issued_at_unix_ms: u64,
    ) -> Result<RosterRecord, RosterError> {
        if signer.device_id() != self.local_device_id {
            return Err(RosterError::UnauthorizedSigner {
                signer: signer.device_id(),
                reason: "signer does not match local Device ID".into(),
            });
        }
        if !self.local_role.is_introducer() {
            return Err(RosterError::UnauthorizedSigner {
                signer: signer.device_id(),
                reason: "Mobile Devices cannot act as Introducer Devices".into(),
            });
        }
        if self.is_revoked(&device_id) {
            return Err(RosterError::DeviceRevoked(device_id));
        }
        let record = RosterRecord::add_device(signer, device_id, label, role, issued_at_unix_ms);
        self.apply_record(record.clone())?;
        Ok(record)
    }

    /// Sign and apply a global `RevokeDevice` tombstone as the local Introducer Device.
    pub fn introducer_revoke_device(
        &mut self,
        signer: &DeviceKeypair,
        device_id: DeviceId,
        reason: Option<String>,
        issued_at_unix_ms: u64,
    ) -> Result<RosterRecord, RosterError> {
        if signer.device_id() != self.local_device_id {
            return Err(RosterError::UnauthorizedSigner {
                signer: signer.device_id(),
                reason: "signer does not match local Device ID".into(),
            });
        }
        if !self.local_role.is_introducer() {
            return Err(RosterError::UnauthorizedSigner {
                signer: signer.device_id(),
                reason: "Mobile Devices cannot issue global Revocations".into(),
            });
        }
        let record = RosterRecord::revoke_device(signer, device_id, reason, issued_at_unix_ms);
        self.apply_record(record.clone())?;
        Ok(record)
    }

    /// Strictly validate and apply a single signed `RosterRecord`.
    ///
    /// Returns `Ok(true)` if the record was newly accepted, `Ok(false)` if it
    /// was already present, or `Err` if its signature or signer authority is
    /// invalid.
    pub fn apply_record(&mut self, record: RosterRecord) -> Result<bool, RosterError> {
        record.verify_signature()?;
        let signer = record.payload.signer;
        if !self.is_trusted_introducer(&signer) {
            let reason = if self.is_revoked(&signer) {
                "signer is Revoked"
            } else if self.is_locally_unpaired(&signer) {
                "signer is locally unpaired"
            } else if self
                .state
                .entries
                .get(&signer)
                .is_some_and(|e| !e.role.is_introducer())
                || (signer == self.local_device_id && !self.local_role.is_introducer())
            {
                "Mobile Devices cannot sign AddDevice or global RevokeDevice records"
            } else {
                "signer is not a locally trusted Introducer Device"
            };
            return Err(RosterError::UnauthorizedSigner {
                signer,
                reason: reason.into(),
            });
        }
        if !self.record_ids.insert(record.payload.record_id) {
            return Ok(false);
        }
        self.records.push(record);
        self.recompute();
        Ok(true)
    }

    /// Merge a batch of remote `RosterRecord`s using fixed-point validation so
    /// transitive chains from trusted Introducer Devices converge regardless of
    /// arrival order.
    ///
    /// Invalid or unauthorized records are rejected and returned separately so
    /// valid records in the same batch still apply.
    pub fn merge_records(&mut self, incoming: Vec<RosterRecord>) -> (usize, Vec<RosterError>) {
        let mut errors = Vec::new();
        let mut pending = Vec::new();

        for rec in incoming {
            if self.record_ids.contains(&rec.payload.record_id) {
                continue;
            }
            if let Err(err) = rec.verify_signature() {
                errors.push(err);
                continue;
            }
            pending.push(rec);
        }

        let mut accepted = 0usize;
        loop {
            let mut progressed = false;
            let mut next_pending = Vec::new();

            // Apply Revocations before Additions in each pass so a Revoked
            // Introducer cannot introduce new peers in the same batch.
            let (revokes, adds): (Vec<_>, Vec<_>) = pending
                .into_iter()
                .partition(|r| matches!(r.payload.action, RosterAction::RevokeDevice { .. }));

            for rec in revokes {
                if self.is_trusted_introducer(&rec.payload.signer) {
                    if self.record_ids.insert(rec.payload.record_id) {
                        self.records.push(rec);
                        accepted += 1;
                        progressed = true;
                        self.recompute();
                    }
                } else {
                    next_pending.push(rec);
                }
            }

            for rec in adds {
                if self.is_trusted_introducer(&rec.payload.signer) {
                    if self.record_ids.insert(rec.payload.record_id) {
                        self.records.push(rec);
                        accepted += 1;
                        progressed = true;
                        self.recompute();
                    }
                } else {
                    next_pending.push(rec);
                }
            }

            pending = next_pending;
            if !progressed {
                break;
            }
        }

        for rec in pending {
            errors.push(RosterError::UnauthorizedSigner {
                signer: rec.payload.signer,
                reason: "signer is not a trusted non-Revoked Introducer Device".into(),
            });
        }

        (accepted, errors)
    }

    fn recompute(&mut self) {
        let mut entries: BTreeMap<DeviceId, RosterEntry> = BTreeMap::new();
        let mut revoked: BTreeSet<DeviceId> = BTreeSet::new();

        // Seed local Device.
        entries.insert(
            self.local_device_id,
            RosterEntry {
                device_id: self.local_device_id,
                label: self.local_label.clone(),
                role: self.local_role,
                added_by: self.local_device_id,
                added_at_unix_ms: 0,
                revoked: false,
                revoked_by: None,
                revoked_at_unix_ms: None,
                revoke_reason: None,
                locally_unpaired: false,
            },
        );

        // Seed directly paired peers.
        for peer in self.direct_peers.values() {
            entries.entry(peer.device_id).or_insert(RosterEntry {
                device_id: peer.device_id,
                label: peer.label.clone(),
                role: peer.role,
                added_by: self.local_device_id,
                added_at_unix_ms: peer.paired_at_unix_ms,
                revoked: false,
                revoked_by: None,
                revoked_at_unix_ms: None,
                revoke_reason: None,
                locally_unpaired: self.locally_unpaired.contains(&peer.device_id),
            });
        }

        // Fixed-point reduction over append-only signed records.
        // Revocations are always checked and win permanently over additions.
        let mut applied_indices: BTreeSet<usize> = BTreeSet::new();
        loop {
            let mut progressed = false;

            // Pass 1: apply Revocations from currently trusted non-revoked Introducers.
            for (idx, rec) in self.records.iter().enumerate() {
                if applied_indices.contains(&idx) {
                    continue;
                }
                let RosterAction::RevokeDevice { device_id, reason } = &rec.payload.action else {
                    continue;
                };
                if is_introducer_in(&rec.payload.signer, &entries, &revoked, &self.locally_unpaired)
                {
                    applied_indices.insert(idx);
                    revoked.insert(*device_id);
                    let entry = entries.entry(*device_id).or_insert(RosterEntry {
                        device_id: *device_id,
                        label: String::new(),
                        role: DeviceRole::Mobile,
                        added_by: rec.payload.signer,
                        added_at_unix_ms: rec.payload.issued_at_unix_ms,
                        revoked: true,
                        revoked_by: Some(rec.payload.signer),
                        revoked_at_unix_ms: Some(rec.payload.issued_at_unix_ms),
                        revoke_reason: reason.clone(),
                        locally_unpaired: self.locally_unpaired.contains(device_id),
                    });
                    entry.revoked = true;
                    if entry.revoked_by.is_none() {
                        entry.revoked_by = Some(rec.payload.signer);
                        entry.revoked_at_unix_ms = Some(rec.payload.issued_at_unix_ms);
                        entry.revoke_reason = reason.clone();
                    }
                    progressed = true;
                }
            }

            // Pass 2: apply AddDevice records from currently trusted non-revoked Introducers.
            for (idx, rec) in self.records.iter().enumerate() {
                if applied_indices.contains(&idx) {
                    continue;
                }
                let RosterAction::AddDevice {
                    device_id,
                    label,
                    role,
                } = &rec.payload.action
                else {
                    continue;
                };
                if is_introducer_in(&rec.payload.signer, &entries, &revoked, &self.locally_unpaired)
                {
                    applied_indices.insert(idx);
                    // Permanent Revocation always wins over replayed AddDevice.
                    if revoked.contains(device_id) {
                        if let Some(entry) = entries.get_mut(device_id)
                            && entry.label.is_empty()
                        {
                            entry.label = label.clone();
                            entry.role = *role;
                        }
                        continue;
                    }
                    entries
                        .entry(*device_id)
                        .and_modify(|entry| {
                            if !entry.revoked && rec.payload.issued_at_unix_ms >= entry.added_at_unix_ms {
                                entry.label = label.clone();
                            }
                        })
                        .or_insert(RosterEntry {
                            device_id: *device_id,
                            label: label.clone(),
                            role: *role,
                            added_by: rec.payload.signer,
                            added_at_unix_ms: rec.payload.issued_at_unix_ms,
                            revoked: false,
                            revoked_by: None,
                            revoked_at_unix_ms: None,
                            revoke_reason: None,
                            locally_unpaired: self.locally_unpaired.contains(device_id),
                        });
                    progressed = true;
                }
            }

            if !progressed {
                break;
            }
        }

        for entry in entries.values_mut() {
            entry.locally_unpaired = self.locally_unpaired.contains(&entry.device_id);
        }

        self.state = RosterState { entries, revoked };
    }
}

fn is_introducer_in(
    device_id: &DeviceId,
    entries: &BTreeMap<DeviceId, RosterEntry>,
    revoked: &BTreeSet<DeviceId>,
    locally_unpaired: &BTreeSet<DeviceId>,
) -> bool {
    if revoked.contains(device_id) || locally_unpaired.contains(device_id) {
        return false;
    }
    entries
        .get(device_id)
        .is_some_and(|e| !e.revoked && e.role.is_introducer())
}
