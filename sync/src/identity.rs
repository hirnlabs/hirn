//! Device identity (`DeviceId`, `DeviceKeypair`) and platform `KeyStore`.

use crate::error::IdentityError;
use data_encoding::HEXLOWER_PERMISSIVE;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::Rng;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

/// Public cryptographic identifier (32-byte Ed25519 public key) that uniquely
/// names and authenticates a Device across the mesh.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId([u8; 32]);

impl DeviceId {
    /// Construct a `DeviceId` from raw 32-byte Ed25519 public key bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrow the raw 32-byte Ed25519 public key bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Return a copy of the raw 32-byte Ed25519 public key bytes.
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0
    }

    /// Encode as lowercase 64-character hex.
    pub fn to_hex(&self) -> String {
        HEXLOWER_PERMISSIVE.encode(&self.0)
    }

    /// Return the first 8 lowercase hex characters for compact display.
    pub fn short_hex(&self) -> String {
        self.to_hex()[..8].to_string()
    }

    /// Decode from a 64-character hex string.
    pub fn from_hex(s: &str) -> Result<Self, IdentityError> {
        let decoded = HEXLOWER_PERMISSIVE
            .decode(s.trim().as_bytes())
            .map_err(|e| IdentityError::InvalidHex(e.to_string()))?;
        let bytes: [u8; 32] = decoded
            .try_into()
            .map_err(|_| IdentityError::InvalidHex("expected 32 bytes (64 hex chars)".into()))?;
        Ok(Self(bytes))
    }

    /// Derive a stable, deterministic `u64` Loro `peer_id` for this Device.
    ///
    /// Guarantees a non-zero value while remaining stable across restarts.
    pub fn loro_peer_id(&self) -> u64 {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"hirn-loro-peer-id-v1\0");
        hasher.update(&self.0);
        let digest = hasher.finalize();
        let bytes: [u8; 8] = digest.as_bytes()[..8]
            .try_into()
            .expect("blake3 digest is 32 bytes");
        let id = u64::from_le_bytes(bytes);
        if id == 0 { 1 } else { id }
    }

    /// Strictly verify an Ed25519 signature over `message`.
    pub fn verify(&self, message: &[u8], signature: &[u8; 64]) -> Result<(), IdentityError> {
        let verifying_key =
            VerifyingKey::from_bytes(&self.0).map_err(|_| IdentityError::InvalidPublicKey)?;
        let sig = Signature::from_bytes(signature);
        verifying_key
            .verify_strict(message, &sig)
            .map_err(|_| IdentityError::InvalidSignature)
    }

    /// Validate that these bytes represent a valid Ed25519 verifying key.
    pub fn validate(&self) -> Result<(), IdentityError> {
        VerifyingKey::from_bytes(&self.0)
            .map(|_| ())
            .map_err(|_| IdentityError::InvalidPublicKey)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = self.to_hex();
        write!(f, "DeviceId({}..{})", &hex[..8], &hex[56..])
    }
}

impl FromStr for DeviceId {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

impl Serialize for DeviceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.to_hex())
        } else {
            serializer.serialize_bytes(&self.0)
        }
    }
}

impl<'de> Deserialize<'de> for DeviceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let s = String::deserialize(deserializer)?;
            Self::from_hex(&s).map_err(serde::de::Error::custom)
        } else {
            struct BytesVisitor;
            impl serde::de::Visitor<'_> for BytesVisitor {
                type Value = DeviceId;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("32-byte Ed25519 DeviceId")
                }

                fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                    let bytes: [u8; 32] = v
                        .try_into()
                        .map_err(|_| E::invalid_length(v.len(), &self))?;
                    Ok(DeviceId(bytes))
                }
            }
            deserializer.deserialize_bytes(BytesVisitor)
        }
    }
}

/// Persistent Ed25519 keypair identifying a single Device.
#[derive(Clone)]
pub struct DeviceKeypair {
    signing_key: SigningKey,
}

impl DeviceKeypair {
    /// Generate a fresh random Ed25519 `DeviceKeypair`.
    pub fn generate() -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(&mut *seed);
        Self::from_secret_bytes(*seed)
    }

    /// Reconstruct a `DeviceKeypair` from its raw 32-byte Ed25519 seed.
    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let signing_key = SigningKey::from_bytes(&bytes);
        Self { signing_key }
    }

    /// Return the raw 32-byte Ed25519 secret seed (zeroized on drop).
    pub fn secret_bytes(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.signing_key.to_bytes())
    }

    /// Return the public `DeviceId` for this keypair.
    pub fn device_id(&self) -> DeviceId {
        DeviceId::from_bytes(self.signing_key.verifying_key().to_bytes())
    }

    /// Sign an arbitrary byte slice with Ed25519.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

impl fmt::Debug for DeviceKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKeypair")
            .field("device_id", &self.device_id())
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

/// Platform storage abstraction for a Device's Ed25519 private key.
///
/// Desktop/CLI use [`FileKeyStore`] (`~/.hirn/device.key`); future Mobile
/// builds back this trait with iOS Keychain / Android Keystore.
pub trait KeyStore: Send + Sync {
    /// Load the persisted keypair if present.
    fn load(&self) -> Result<Option<DeviceKeypair>, IdentityError>;

    /// Persist the keypair securely.
    fn save(&self, keypair: &DeviceKeypair) -> Result<(), IdentityError>;

    /// Load an existing keypair or generate and persist a new one.
    fn load_or_generate(&self) -> Result<DeviceKeypair, IdentityError> {
        if let Some(existing) = self.load()? {
            return Ok(existing);
        }
        let generated = DeviceKeypair::generate();
        self.save(&generated)?;
        Ok(generated)
    }
}

/// Resolve Hirn's home directory, respecting `HIRN_HOME` for isolated tests
/// and multi-device hosts.
pub fn hirn_home_dir() -> Result<PathBuf, IdentityError> {
    if let Some(override_dir) = std::env::var_os("HIRN_HOME")
        && !override_dir.is_empty()
    {
        return Ok(PathBuf::from(override_dir));
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE")
            && !profile.is_empty()
        {
            return Ok(PathBuf::from(profile).join(".hirn"));
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(".hirn"));
    }
    Err(IdentityError::MissingHomeDir)
}

/// Ensure a directory exists with owner-only permissions (`0700` on Unix).
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), std::io::Error> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Atomically write `bytes` to `path` with owner-only permissions (`0600` on Unix).
///
/// On Windows, the default `hirn-sync` build avoids Win32 DACL FFI calls and
/// relies on the user profile's inherited owner-only ACL (best-effort).
pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hirn"),
        rand::random::<u64>()
    );
    let tmp_path = path.with_file_name(tmp_name);

    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Filesystem-backed `KeyStore` storing the raw 32-byte Ed25519 seed at
/// `~/.hirn/device.key` (respecting `HIRN_HOME`).
#[derive(Debug, Clone)]
pub struct FileKeyStore {
    path: PathBuf,
}

impl FileKeyStore {
    /// Default key file path: `<hirn_home>/device.key`.
    pub fn default_location() -> Result<Self, IdentityError> {
        Ok(Self::new(hirn_home_dir()?.join("device.key")))
    }

    /// Construct a `FileKeyStore` backed by an explicit path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Return the path backing this key store.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl KeyStore for FileKeyStore {
    fn load(&self) -> Result<Option<DeviceKeypair>, IdentityError> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = std::fs::metadata(&self.path) {
                        let mode = meta.permissions().mode() & 0o777;
                        if mode & 0o077 != 0 {
                            tracing::warn!(
                                path = %self.path.display(),
                                mode = format!("{mode:o}"),
                                "device key file has permissive mode; expected 0600"
                            );
                        }
                    }
                }
                let raw = Zeroizing::new(bytes);
                if raw.len() != 32 {
                    return Err(IdentityError::InvalidKeyLength(raw.len()));
                }
                let mut seed = Zeroizing::new([0u8; 32]);
                seed.copy_from_slice(&raw);
                Ok(Some(DeviceKeypair::from_secret_bytes(*seed)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(IdentityError::Io(err)),
        }
    }

    fn save(&self, keypair: &DeviceKeypair) -> Result<(), IdentityError> {
        let secret = keypair.secret_bytes();
        write_private_file(&self.path, &*secret).map_err(IdentityError::Io)
    }
}

/// In-memory `KeyStore` useful for tests and ephemeral Devices.
#[derive(Debug, Clone, Default)]
pub struct MemoryKeyStore {
    inner: Arc<Mutex<Option<DeviceKeypair>>>,
}

impl MemoryKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_keypair(keypair: DeviceKeypair) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(keypair))),
        }
    }
}

impl KeyStore for MemoryKeyStore {
    fn load(&self) -> Result<Option<DeviceKeypair>, IdentityError> {
        Ok(self.inner.lock().expect("key store lock poisoned").clone())
    }

    fn save(&self, keypair: &DeviceKeypair) -> Result<(), IdentityError> {
        *self.inner.lock().expect("key store lock poisoned") = Some(keypair.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_short_hex_matches_prefix() {
        let id = DeviceKeypair::generate().device_id();
        let short = id.short_hex();
        assert_eq!(short.len(), 8);
        assert!(id.to_hex().starts_with(&short));
    }
}
