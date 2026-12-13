//! Atomic, ACL-protected persistent change journal & per-device recovery
//! profile storage (D-F12, D-F13, D-F15, D-F16, T27, T28, T35).
//!
//! Security & durability invariants:
//! - On Windows, enforces owner-only NTFS ACL + non-reparse directory guard via
//!   existing `PrivateDirectory`.
//! - Writes via temp file + fsync + atomic rename.
//! - Rejects any secret-like material (private keys, passwords, bearer/session
//!   tokens) from ever entering journal or device profile files (T35).
//! - Preserves earliest proven `OriginalValue` across repeated retain +
//!   reconnect cycles (T27).

use super::model::{
    checksum_value, DeviceRecoveryProfile, ExitRestoreModeKind, ManagedResourceKind,
    ManagedResourceRecord, OriginalValue, PrivilegeLevel, ResourceOwnership, ResourceState,
    TargetPlatformKind, UndoAction,
};
use crate::features::remote_bridge::BridgeResult;
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::PathBuf};

const MAX_JOURNAL_BYTES: usize = 512 * 1024;

pub fn default_recovery_root() -> BridgeResult<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .ok_or("stateUnavailable")?;
        Ok(PathBuf::from(base)
            .join("RouteSpan")
            .join("remote-bridge")
            .join("recovery"))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME").ok_or("stateUnavailable")?;
        Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("routespan")
            .join("recovery"))
    }
}

pub fn contains_secret_material(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("begin openssh private key")
        || lower.contains("begin rsa private key")
        || lower.contains("begin ec private key")
        || lower.contains("begin private key")
        || lower.contains("x-proxyenv-session")
        || lower.contains("authorization: bearer ")
        || lower.contains("sk-ant-")
        || lower.contains("password=")
        || lower.contains("passphrase=")
}

fn validate_record_no_secrets(record: &ManagedResourceRecord) -> BridgeResult<()> {
    let fields = [
        record.device_id.as_str(),
        record.host_fingerprint.as_str(),
        record.account.as_str(),
        record.resource_id.as_str(),
        record.scope.as_str(),
        record.written_value.as_str(),
        record.approved_scope.as_deref().unwrap_or(""),
        record.manual_guidance.as_deref().unwrap_or(""),
        record.original_value.canonical_str().unwrap_or(""),
    ];
    if fields.iter().any(|value| contains_secret_material(value)) {
        return Err("unsafePath".into());
    }
    Ok(())
}

fn device_profile_filename(device_id: &str) -> String {
    let hash = hex::encode(Sha256::digest(device_id.as_bytes()));
    format!("device-{}.json", &hash[..24])
}

#[derive(Debug, Clone)]
pub struct RecoveryJournal {
    root: PathBuf,
}

impl RecoveryJournal {
    pub fn open_default() -> BridgeResult<Self> {
        Ok(Self {
            root: default_recovery_root()?,
        })
    }

    #[allow(dead_code)]
    pub fn open_at(root: PathBuf) -> Self {
        Self { root }
    }

    fn ensure_private_root(&self, create: bool) -> BridgeResult<()> {
        if !create && !self.root.exists() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            use crate::features::remote_bridge::target_os::windows_bridge::safety::PrivateDirectory;
            if create && !self.root.exists() {
                if let Some(parent) = self.root.parent() {
                    fs::create_dir_all(parent).map_err(|_| "stateUnavailable")?;
                }
            }
            let should_create = create && !self.root.exists();
            let _dir = PrivateDirectory::new(
                &self.root,
                should_create,
                windows::Win32::Foundation::GENERIC_READ.0
                    | windows::Win32::Foundation::GENERIC_WRITE.0,
            )
            .map_err(|_| "stateUnavailable")?;
        }
        #[cfg(not(windows))]
        {
            if create {
                fs::create_dir_all(&self.root).map_err(|_| "stateUnavailable")?;
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700));
            }
            if let Ok(meta) = fs::symlink_metadata(&self.root) {
                if meta.file_type().is_symlink() {
                    return Err("unsafePath".into());
                }
            }
        }
        Ok(())
    }

    fn profile_path(&self, device_id: &str) -> PathBuf {
        self.root.join(device_profile_filename(device_id))
    }

    pub fn load_profile(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        now: u64,
    ) -> BridgeResult<DeviceRecoveryProfile> {
        self.ensure_private_root(false)?;
        let path = self.profile_path(device_id);
        if !path.exists() {
            return Ok(DeviceRecoveryProfile::new(
                device_id.to_owned(),
                platform,
                now,
            ));
        }
        let meta = fs::symlink_metadata(&path).map_err(|_| "stateUnavailable")?;
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.len() as usize > MAX_JOURNAL_BYTES
        {
            return Err("unsafePath".into());
        }
        let bytes = fs::read(&path).map_err(|_| "stateUnavailable")?;
        let profile: DeviceRecoveryProfile =
            serde_json::from_slice(&bytes).map_err(|_| "stateUnavailable")?;
        if profile.version != 1 || profile.device_id != device_id {
            return Err("configConflict".into());
        }
        Ok(profile)
    }

    pub fn save_profile(&self, profile: &DeviceRecoveryProfile) -> BridgeResult<()> {
        for record in &profile.records {
            validate_record_no_secrets(record)?;
        }
        self.ensure_private_root(true)?;
        let payload = serde_json::to_vec_pretty(profile).map_err(|_| "stateUnavailable")?;
        if payload.len() > MAX_JOURNAL_BYTES {
            return Err("stateUnavailable".into());
        }
        let target_path = self.profile_path(&profile.device_id);
        if let Ok(meta) = fs::symlink_metadata(&target_path) {
            if meta.file_type().is_symlink() {
                return Err("unsafePath".into());
            }
        }
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
        let tmp_path = self
            .root
            .join(format!(".recovery-{}.tmp", hex::encode(nonce)));
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .map_err(|_| "writeFailed")?;
            file.write_all(&payload)
                .and_then(|_| file.sync_all())
                .map_err(|_| "writeFailed")?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        }
        if fs::rename(&tmp_path, &target_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return Err("writeFailed".into());
        }
        Ok(())
    }

    /// Saves the user's per-device default restore mode & retain kinds (D-F15).
    pub fn save_preference(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        default_mode: ExitRestoreModeKind,
        default_retain_kinds: Vec<ManagedResourceKind>,
        now: u64,
    ) -> BridgeResult<DeviceRecoveryProfile> {
        let mut profile = self.load_profile(device_id, platform, now)?;
        profile.default_mode = default_mode;
        profile.default_retain_kinds = default_retain_kinds;
        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        self.save_profile(&profile)?;
        Ok(profile)
    }

    /// Persists write intent (`Prepared`) BEFORE any mutation (D-F12 / D-F13).
    /// When a resource was previously retained (`RetainedFromPriorSession` or
    /// `Retained`), preserves the earliest proven `original_value` so repeated
    /// retain + reconnect cycles never mistake a retained value for the real
    /// pre-RouteSpan original baseline (T27).
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn record_intent(
        &self,
        device_id: &str,
        host_fingerprint: &str,
        account: &str,
        platform: TargetPlatformKind,
        session_id: &str,
        generation: u64,
        resource_id: &str,
        kind: ManagedResourceKind,
        scope: &str,
        observed_before: OriginalValue,
        intended_write: &str,
        ownership: ResourceOwnership,
        dependencies: Vec<String>,
        retainable: bool,
        undo_action: UndoAction,
        approved_scope: Option<String>,
        manual_guidance: Option<String>,
        now: u64,
    ) -> BridgeResult<ManagedResourceRecord> {
        let mut profile = self.load_profile(device_id, platform, now)?;
        let existing_prior = profile
            .records
            .iter()
            .find(|rec| rec.resource_id == resource_id)
            .cloned();

        // T27: Never overwrite an earliest proven baseline with a retained value!
        let (effective_original, effective_ownership) = match existing_prior {
            Some(prior)
                if matches!(
                    prior.state,
                    ResourceState::Retained | ResourceState::Applied | ResourceState::Pending
                ) && prior.ownership != ResourceOwnership::ExternalManual =>
            {
                (
                    prior.original_value,
                    ResourceOwnership::RetainedFromPriorSession,
                )
            }
            _ => (observed_before, ownership),
        };

        let effective_state = if effective_ownership == ResourceOwnership::ExternalManual
            || !effective_original.is_auto_restorable()
            || undo_action == UndoAction::ManualOnly
        {
            ResourceState::ManualOnly
        } else {
            ResourceState::Prepared
        };

        let record = ManagedResourceRecord {
            device_id: device_id.to_owned(),
            host_fingerprint: host_fingerprint.to_owned(),
            account: account.to_owned(),
            platform,
            session_id: session_id.to_owned(),
            generation,
            resource_id: resource_id.to_owned(),
            kind,
            scope: scope.to_owned(),
            original_value: effective_original,
            written_value: intended_write.to_owned(),
            written_checksum: checksum_value(intended_write),
            ownership: effective_ownership,
            privilege: if kind.requires_elevated_privilege() {
                PrivilegeLevel::ElevatedAdmin
            } else {
                PrivilegeLevel::User
            },
            dependencies,
            retainable,
            undo_action,
            state: effective_state,
            approved_scope,
            updated_at: now,
            manual_guidance,
        };
        validate_record_no_secrets(&record)?;

        if let Some(slot) = profile
            .records
            .iter_mut()
            .find(|item| item.resource_id == resource_id)
        {
            *slot = record.clone();
        } else {
            profile.records.push(record.clone());
        }
        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        self.save_profile(&profile)?;
        Ok(record)
    }

    /// Transitions a `Prepared` record to `Applied` AFTER write verification.
    #[allow(dead_code)]
    pub fn mark_applied(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        resource_id: &str,
        verified_value: &str,
        now: u64,
    ) -> BridgeResult<ManagedResourceRecord> {
        let mut profile = self.load_profile(device_id, platform, now)?;
        let record = profile
            .records
            .iter_mut()
            .find(|item| item.resource_id == resource_id)
            .ok_or("stateUnavailable")?;
        if record.state == ResourceState::ManualOnly {
            return Ok(record.clone());
        }
        record.written_value = verified_value.to_owned();
        record.written_checksum = checksum_value(verified_value);
        record.state = ResourceState::Applied;
        record.updated_at = now;
        let updated = record.clone();
        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        self.save_profile(&profile)?;
        Ok(updated)
    }
}
