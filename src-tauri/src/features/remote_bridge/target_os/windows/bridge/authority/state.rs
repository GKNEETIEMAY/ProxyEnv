//! Single authoritative state store for the Windows owner authority (C-F02 + C-F04).
//!
//! Security & durability invariants:
//! - State directory, Ed25519 private key, persistent review/revocation state,
//!   exclusive lock, and live admin IPC descriptor live strictly inside a
//!   `PrivateDirectory` (owner-only NTFS DACL, non-reparse, single-link).
//! - Every mutable `AuthorityEngine` holds an OS-enforced exclusive lock
//!   (`authority.lock` with `FILE_SHARE_MODE(0)`) so at most one authoritative
//!   writer exists per state directory at any instant.
//! - State mutations use `PrivateDirectory::write_atomic` (exclusive stage file,
//!   `sync_all`, and Win32 `FileRenameInfoEx` with `FILE_RENAME_REPLACE_IF_EXISTS`
//!   and `FILE_RENAME_POSIX_SEMANTICS`). Existing valid state is NEVER deleted
//!   before replacement completes.
//! - Corruption, unexpected schema version, duplicate review IDs, invalid
//!   sequences, or NTFS ACL/reparse tampering ALWAYS fail closed and NEVER
//!   reinitialize empty authorization history.

#[cfg(windows)]
use super::super::safety::local_files::PrivateDirectory;
use super::protocol::OwnerEnrollmentPayload;
use crate::features::remote_bridge::BridgeResult;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Write,
    path::Path,
};
#[cfg(windows)]
use windows::Win32::Foundation::{ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE};

pub(super) const KEY_FILE: &str = "authority.pkcs8";
pub(super) const STATE_FILE: &str = "authority-state.json";
pub(super) const LOCK_FILE: &str = "authority.lock";
pub(super) const ADMIN_ENDPOINT_FILE: &str = "admin-endpoint.json";
const MAX_KEY_BYTES: usize = 4096;
const MAX_STATE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ADMIN_ENDPOINT_BYTES: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReviewRecord {
    pub enrollment: OwnerEnrollmentPayload,
    pub sequence: u64,
    pub revoked: bool,
    #[serde(default)]
    pub last_status_issued: Option<u64>,
    #[serde(default)]
    pub last_status_expires: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityPersistentState {
    pub version: u8,
    pub reviews: Vec<AuthorityReviewRecord>,
}

/// Owner-only local management endpoint written exclusively inside the
/// authority's `PrivateDirectory` while `AuthorityServer` is running.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdminEndpointDescriptor {
    pub version: u8,
    pub addr: String,
    pub pid: u32,
    pub token_hex: String,
}

#[derive(Debug)]
pub(super) enum OpenStateError {
    LockedByRunningServer,
    Failed(String),
}

impl OpenStateError {
    pub(super) fn into_code(self) -> String {
        match self {
            Self::LockedByRunningServer => "windowsAuthorityAlreadyRunning".into(),
            Self::Failed(code) => code,
        }
    }
}

pub(super) fn validate_state(state: &AuthorityPersistentState) -> BridgeResult<()> {
    if state.version != 1 {
        return Err("stateUnavailable".into());
    }
    let mut seen = HashSet::with_capacity(state.reviews.len());
    for item in &state.reviews {
        if item.enrollment.review_id.is_empty()
            || item.sequence == 0
            || !seen.insert(item.enrollment.review_id.as_str())
        {
            return Err("stateUnavailable".into());
        }
    }
    Ok(())
}

pub(super) struct AuthorityStateStore {
    #[cfg(windows)]
    directory: PrivateDirectory,
    #[cfg(windows)]
    _lock: File,
    #[cfg(not(windows))]
    state_dir: std::path::PathBuf,
}

impl AuthorityStateStore {
    #[cfg(windows)]
    pub(super) fn init_new(
        state_dir: &Path,
        pkcs8: &[u8],
    ) -> BridgeResult<(Self, AuthorityPersistentState)> {
        let directory = PrivateDirectory::new(state_dir, true, GENERIC_READ.0 | GENERIC_WRITE.0)
            .map_err(|_| "stateUnavailable")?;
        let lock = directory
            .acquire_exclusive_lock(LOCK_FILE, true)
            .map_err(|_| "stateUnavailable")?;
        directory
            .write_atomic(KEY_FILE, pkcs8, false)
            .map_err(|_| "stateUnavailable")?;
        let initial = AuthorityPersistentState {
            version: 1,
            reviews: Vec::new(),
        };
        let bytes = serde_json::to_vec_pretty(&initial).map_err(|_| "stateUnavailable")?;
        directory
            .write_atomic(STATE_FILE, &bytes, false)
            .map_err(|_| "stateUnavailable")?;
        Ok((
            Self {
                directory,
                _lock: lock,
            },
            initial,
        ))
    }

    #[cfg(not(windows))]
    pub(super) fn init_new(
        state_dir: &Path,
        pkcs8: &[u8],
    ) -> BridgeResult<(Self, AuthorityPersistentState)> {
        fs::create_dir_all(state_dir).map_err(|_| "stateUnavailable")?;
        write_external_atomic_file(&state_dir.join(KEY_FILE), pkcs8)?;
        let initial = AuthorityPersistentState {
            version: 1,
            reviews: Vec::new(),
        };
        let bytes = serde_json::to_vec_pretty(&initial).map_err(|_| "stateUnavailable")?;
        write_external_atomic_file(&state_dir.join(STATE_FILE), &bytes)?;
        Ok((
            Self {
                state_dir: state_dir.to_path_buf(),
            },
            initial,
        ))
    }

    #[cfg(windows)]
    pub(super) fn open_exclusive(
        state_dir: &Path,
    ) -> Result<(Self, Vec<u8>, AuthorityPersistentState), OpenStateError> {
        let directory = PrivateDirectory::new(state_dir, false, GENERIC_READ.0 | GENERIC_WRITE.0)
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        let lock = match directory.acquire_exclusive_lock(LOCK_FILE, false) {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32) => {
                return Err(OpenStateError::LockedByRunningServer);
            }
            Err(_) => return Err(OpenStateError::Failed("stateUnavailable".into())),
        };
        // Sweep orphaned `.stage` files only while holding the exclusive state lock.
        directory.cleanup_orphan_stages(".stage");
        let pkcs8 = directory
            .read_verified(KEY_FILE, MAX_KEY_BYTES)
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        let raw_state = directory
            .read_verified(STATE_FILE, MAX_STATE_BYTES)
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        let state: AuthorityPersistentState = serde_json::from_slice(&raw_state)
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        validate_state(&state).map_err(OpenStateError::Failed)?;
        Ok((
            Self {
                directory,
                _lock: lock,
            },
            pkcs8,
            state,
        ))
    }

    #[cfg(not(windows))]
    pub(super) fn open_exclusive(
        state_dir: &Path,
    ) -> Result<(Self, Vec<u8>, AuthorityPersistentState), OpenStateError> {
        let pkcs8 = fs::read(state_dir.join(KEY_FILE))
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        let raw_state = fs::read(state_dir.join(STATE_FILE))
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        let state: AuthorityPersistentState = serde_json::from_slice(&raw_state)
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        validate_state(&state).map_err(OpenStateError::Failed)?;
        Ok((
            Self {
                state_dir: state_dir.to_path_buf(),
            },
            pkcs8,
            state,
        ))
    }

    pub(super) fn save_state(&self, state: &AuthorityPersistentState) -> BridgeResult<()> {
        validate_state(state)?;
        let bytes = serde_json::to_vec_pretty(state).map_err(|_| "stateUnavailable")?;
        if bytes.len() > MAX_STATE_BYTES {
            return Err("stateUnavailable".into());
        }
        #[cfg(windows)]
        {
            self.directory
                .write_atomic(STATE_FILE, &bytes, true)
                .map_err(|_| "stateUnavailable".into())
        }
        #[cfg(not(windows))]
        {
            write_external_atomic_file(&self.state_dir.join(STATE_FILE), &bytes)
        }
    }

    #[cfg(windows)]
    pub(super) fn write_admin_endpoint(
        &self,
        descriptor: &AdminEndpointDescriptor,
    ) -> BridgeResult<()> {
        let bytes = serde_json::to_vec(descriptor).map_err(|_| "stateUnavailable")?;
        let exists = self.directory.path().join(ADMIN_ENDPOINT_FILE).exists();
        self.directory
            .write_atomic(ADMIN_ENDPOINT_FILE, &bytes, exists)
            .map_err(|_| "stateUnavailable".into())
    }

    #[cfg(windows)]
    pub(super) fn clear_admin_endpoint(&self) {
        let _ = self.directory.delete_verified(ADMIN_ENDPOINT_FILE);
    }

    #[cfg(all(windows, test))]
    pub(super) fn private_directory(&self) -> &PrivateDirectory {
        &self.directory
    }
}

#[cfg(windows)]
pub(super) fn read_admin_endpoint(state_dir: &Path) -> BridgeResult<AdminEndpointDescriptor> {
    let directory = PrivateDirectory::new(state_dir, false, GENERIC_READ.0)
        .map_err(|_| "windowsAuthorityAdminUnavailable")?;
    let bytes = directory
        .read_verified(ADMIN_ENDPOINT_FILE, MAX_ADMIN_ENDPOINT_BYTES)
        .map_err(|_| "windowsAuthorityAdminUnavailable")?;
    let descriptor: AdminEndpointDescriptor =
        serde_json::from_slice(&bytes).map_err(|_| "windowsAuthorityAdminUnavailable")?;
    if descriptor.version != 1 || descriptor.token_hex.len() != 64 {
        return Err("windowsAuthorityAdminUnavailable".into());
    }
    Ok(descriptor)
}

/// Atomic file write for caller-specified external export bundles (such as
/// `enroll --output <bundle.json>`). Stages into the same parent directory,
/// syncs, and replaces atomically without deleting any existing target first.
pub(super) fn write_external_atomic_file(path: &Path, bytes: &[u8]) -> BridgeResult<()> {
    let parent = path.parent().ok_or("stateUnavailable")?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err("stateUnavailable".into());
        }
    }
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let temp = parent.join(format!(".routespan-out-{}.stage", hex::encode(nonce)));
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|_| "stateUnavailable")?;
        if file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .is_err()
        {
            drop(file);
            let _ = fs::remove_file(&temp);
            return Err("stateUnavailable".into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            core::PCWSTR,
            Win32::Storage::FileSystem::{
                MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            },
        };
        let src: Vec<u16> = temp.as_os_str().encode_wide().chain([0]).collect();
        let dst: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: both null-terminated UTF-16 buffers stay live through MoveFileExW.
        let moved = unsafe {
            MoveFileExW(
                PCWSTR(src.as_ptr()),
                PCWSTR(dst.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved.is_err() {
            let _ = fs::remove_file(&temp);
            return Err("stateUnavailable".into());
        }
    }
    #[cfg(not(windows))]
    {
        if fs::rename(&temp, path).is_err() {
            let _ = fs::remove_file(&temp);
            return Err("stateUnavailable".into());
        }
    }
    Ok(())
}

pub(super) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right.iter())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}
