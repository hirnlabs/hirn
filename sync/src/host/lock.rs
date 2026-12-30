//! Single-instance `.hirn/host.lock`, deterministic `blake3` Local IPC
//! endpoint derivation, and advisory `.hirn/ipc.json` metadata.

use crate::host::{HOST_LOCK_FILE, HostKind, IPC_METADATA_FILE, IPC_PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Advisory discovery metadata written atomically to `.hirn/ipc.json` after
/// binding the Local IPC listener.
///
/// Clients NEVER blindly dial `endpoint` from this file; they derive the
/// expected endpoint locally from the canonicalized `project_root` and current
/// user identity and use `.hirn/ipc.json` strictly for diagnostics (ADR 0004).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcMetadata {
    pub protocol_version: u32,
    pub endpoint: String,
    pub pid: u32,
    pub host_kind: HostKind,
    pub project_root: String,
    pub hirn_version: String,
}

impl IpcMetadata {
    pub fn new(endpoint: String, host_kind: HostKind, canonical_root: &Path) -> Self {
        Self {
            protocol_version: IPC_PROTOCOL_VERSION,
            endpoint,
            pid: std::process::id(),
            host_kind,
            project_root: display_canonical_path(canonical_root),
            hirn_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// Acquire an exclusive non-blocking OS lock on `<hirn_dir>/host.lock`.
///
/// Returns `Ok(Some(file))` when this process becomes the lock owner, or
/// `Ok(None)` when another process already holds the lock.
///
/// The lock file is opened read+write for Windows `LockFileEx` compatibility
/// (append-only fails on Windows) and is NEVER unlinked on shutdown to avoid
/// the Unix inode-replacement race.
pub fn acquire_host_lock(hirn_dir: &Path) -> io::Result<Option<File>> {
    std::fs::create_dir_all(hirn_dir)?;
    let lock_path = hirn_dir.join(HOST_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;

    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Check whether `<hirn_dir>/host.lock` is currently free without leaving the
/// lock held after the probe.
///
/// Returns `Ok(true)` if the lock is currently held by another process, or
/// `Ok(false)` if it is free (or does not yet exist).
pub fn try_lock_status(hirn_dir: &Path) -> io::Result<bool> {
    let lock_path = hirn_dir.join(HOST_LOCK_FILE);
    if !lock_path.exists() {
        return Ok(false);
    }
    Ok(acquire_host_lock(hirn_dir)?.is_none())
}

/// Atomically write `.hirn/ipc.json` via temporary file rename.
pub fn write_ipc_metadata(hirn_dir: &Path, metadata: &IpcMetadata) -> io::Result<()> {
    std::fs::create_dir_all(hirn_dir)?;
    let path = hirn_dir.join(IPC_METADATA_FILE);
    let tmp_name = format!(
        ".ipc.json.tmp.{}.{}",
        std::process::id(),
        rand::random::<u64>()
    );
    let tmp_path = hirn_dir.join(tmp_name);
    let bytes = serde_json::to_vec_pretty(metadata)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Read advisory `.hirn/ipc.json` metadata if present and valid.
pub fn read_ipc_metadata(hirn_dir: &Path) -> Option<IpcMetadata> {
    let bytes = std::fs::read(hirn_dir.join(IPC_METADATA_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Best-effort canonicalization helper stripping Windows verbatim `\\?\` prefix
/// for clean display and consistent hashing.
pub fn display_canonical_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw.into_owned()
}

/// Normalize a canonicalized project root into the hash input string.
pub fn normalize_for_hash(canonical_root: &Path) -> String {
    let clean = display_canonical_path(canonical_root);
    #[cfg(windows)]
    {
        let normalized = clean.replace('\\', "/");
        let trimmed = normalized.trim_end_matches('/');
        trimmed.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let trimmed = clean.trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

/// Compute the deterministic 32-hex-char (128-bit) `blake3` endpoint identifier
/// for a canonicalized Project root.
pub fn project_endpoint_id(canonical_root: &Path) -> String {
    let normalized = normalize_for_hash(canonical_root);
    blake3::hash(normalized.as_bytes()).to_hex()[..32].to_owned()
}

/// Canonicalize `project_root` (creating nothing) and derive the deterministic
/// OS Local IPC endpoint string for the current user.
///
/// - Windows: `\\.\pipe\hirn-v1-<user_hash>-<proj_hash>`
/// - Unix: `$XDG_RUNTIME_DIR/hirn/<proj_hash>.sock` (if validated `0700` dir
///   owned by `geteuid`) or validated `0700` `/tmp/hirn-<uid>/<proj_hash>.sock`
pub fn derive_endpoint(project_root: &Path) -> io::Result<String> {
    let canonical = std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    derive_endpoint_from_canonical(&canonical)
}

/// Derive the endpoint directly from an already-canonicalized path.
#[cfg(windows)]
pub fn derive_endpoint_from_canonical(canonical_root: &Path) -> io::Result<String> {
    let proj_hash = project_endpoint_id(canonical_root);
    let user_sid = crate::host::security_win::current_user_sid_string()?;
    let user_hash = &blake3::hash(user_sid.as_bytes()).to_hex()[..16];
    Ok(format!(r"\\.\pipe\hirn-v1-{user_hash}-{proj_hash}"))
}

/// Derive the Unix domain socket path strictly inside OS runtime directories
/// (never inside `.hirn/`, never Linux abstract namespace).
#[cfg(unix)]
pub fn derive_endpoint_from_canonical(canonical_root: &Path) -> io::Result<String> {
    let proj_hash = project_endpoint_id(canonical_root);
    let sock_name = format!("{proj_hash}.sock");
    let uid = current_uid();
    // Leave margin below macOS's 104-byte sun_path limit (Linux is 108).
    const MAX_UNIX_SOCK_BYTES: usize = 102;

    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        let base = PathBuf::from(xdg);
        if base.is_absolute() && validate_private_parent_dir(&base, uid).is_ok() {
            let dir = base.join("hirn");
            let candidate = dir.join(&sock_name);
            if candidate.as_os_str().len() <= MAX_UNIX_SOCK_BYTES {
                return Ok(candidate.to_string_lossy().into_owned());
            }
        }
    }

    let fallback_dir = PathBuf::from(format!("/tmp/hirn-{uid}"));
    let candidate = fallback_dir.join(&sock_name);
    if candidate.as_os_str().len() > MAX_UNIX_SOCK_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("derived socket path exceeds Unix sun_path limit: {}", candidate.display()),
        ));
    }
    Ok(candidate.to_string_lossy().into_owned())
}

/// Return the effective Unix UID without adding a `libc` direct dependency.
#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:")
                && let Some(euid) = rest.split_whitespace().nth(1)
                && let Ok(uid) = euid.parse::<u32>()
            {
                return uid;
            }
        }
    }
    if let Ok(output) = std::process::Command::new("id").arg("-u").output()
        && output.status.success()
        && let Ok(uid) = String::from_utf8_lossy(&output.stdout).trim().parse::<u32>()
    {
        return uid;
    }
    0
}

/// Ensure `dir` exists, is not a symlink, is owned by `expected_uid`, and has
/// mode `0700`.
#[cfg(unix)]
pub(crate) fn ensure_private_socket_dir(dir: &Path, expected_uid: u32) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
    }
    validate_private_parent_dir(dir, expected_uid)
}

#[cfg(unix)]
pub(crate) fn validate_private_parent_dir(dir: &Path, expected_uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("socket directory `{}` must be a real directory (not a symlink)", dir.display()),
        ));
    }
    if meta.uid() != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "socket directory `{}` is owned by uid {}, expected {}",
                dir.display(),
                meta.uid(),
                expected_uid
            ),
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "socket directory `{}` has mode {:o}, expected 0700",
                dir.display(),
                mode
            ),
        ));
    }
    Ok(())
}

/// Canonicalize `project_root` into a `PathBuf` (resolving relative paths).
pub fn canonical_project_root(project_root: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(project_root)
}
