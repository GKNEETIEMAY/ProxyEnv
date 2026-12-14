//! Atomic, ACL-protected persistent change journal & per-device recovery
//! profile storage (DF-A R03, F01–F04, F08, T27, T28, T35).
//!
//! Security & durability invariants:
//! - On Windows, enforces owner-only NTFS ACL + non-reparse directory guard via
//!   existing `PrivateDirectory`.
//! - Serializes per-device read-modify-write via a per-device lock plus
//!   revision CAS and atomic temp-file + fsync + rename replacement.
//! - Rejects any secret-like material (private keys, passwords, bearer/session
//!   tokens, API keys) from ever entering journal or device profile files (F08).
//! - Preserves earliest proven `original_value` across repeated retain +
//!   reconnect cycles while storing `session_before_value` when distinct (F03),
//!   and strictly refuses to inherit baselines when host key, account/SID,
//!   platform, or resource scope changed on a reused IP (F04).

use super::{
    model::{
        checksum_value, DeviceRecoveryProfile, ExitRestoreModeKind, ManagedResourceKind,
        ManagedResourceRecord, OriginalValue, PrivilegeLevel, ResourceOwnership, ResourceState,
        TargetPlatformKind, UndoAction,
    },
    platform_policy::{
        default_retain_kinds_for_platform, is_kind_allowed_for_registration,
        is_kind_applicable_for_execution,
    },
};
use crate::features::remote_bridge::BridgeResult;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

const MAX_JOURNAL_BYTES: usize = 512 * 1024;

static DEVICE_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

fn device_mutex(key: &str) -> BridgeResult<Arc<Mutex<()>>> {
    let map = DEVICE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().map_err(|_| "stateUnavailable")?;
    Ok(guard
        .entry(key.to_owned())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone())
}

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
        || lower.contains("x-api-key:")
        || lower.contains("anthropic_api_key=")
        || lower.contains("openai_api_key=")
        || lower.contains("sk-ant-")
        || lower.contains("sk-proj-")
        || lower.contains("password=")
        || lower.contains("passphrase=")
        || lower.contains("api_key=")
        || lower.contains("access_token=")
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
        record.backup_ref.as_deref().unwrap_or(""),
        record.operation_id.as_deref().unwrap_or(""),
        record.manual_guidance.as_deref().unwrap_or(""),
        record.original_value.canonical_str().unwrap_or(""),
        record
            .session_before_value
            .as_ref()
            .and_then(OriginalValue::canonical_str)
            .unwrap_or(""),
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

fn new_operation_id() -> BridgeResult<String> {
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    Ok(format!("op-{}", hex::encode(nonce)))
}

/// Checks whether a prior journal record belongs to the exact same host key,
/// account/SID, platform, resource identity, and approved scope (F04).
fn same_resource_identity(
    prior: &ManagedResourceRecord,
    host_fingerprint: &str,
    account: &str,
    platform: TargetPlatformKind,
    scope: &str,
    approved_scope: Option<&str>,
) -> bool {
    prior.host_fingerprint == host_fingerprint
        && prior.account == account
        && prior.platform == platform
        && prior.scope == scope
        && prior.approved_scope.as_deref() == approved_scope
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

    #[cfg(test)]
    pub fn open_at(root: PathBuf) -> Self {
        Self { root }
    }

    fn lock_key(&self, device_id: &str) -> String {
        format!("{}|{}", self.root.display(), device_id)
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

    fn load_profile_unlocked(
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
        let mut profile: DeviceRecoveryProfile =
            serde_json::from_slice(&bytes).map_err(|_| "stateUnavailable")?;
        if profile.version != 1 || profile.device_id != device_id {
            return Err("configConflict".into());
        }
        // FINAL-10: Fail closed when a caller with a verified target platform opens
        // a historical profile recorded under a different verified platform!
        if profile.platform != TargetPlatformKind::Unknown
            && platform != TargetPlatformKind::Unknown
            && profile.platform != platform
        {
            return Err("platformMismatch".into());
        }
        // Never overwrite a known persisted platform with Unknown; if persisted
        // was Unknown and caller provides a verified platform, upgrade it and
        // align default retain kinds with that verified target platform.
        if profile.platform == TargetPlatformKind::Unknown
            && platform != TargetPlatformKind::Unknown
        {
            profile.platform = platform;
            profile.default_retain_kinds = default_retain_kinds_for_platform(platform);
        } else {
            // Strip any stale inapplicable default_retain_kinds (e.g. legacy
            // OpenSshServerInstall written before cross-platform policy separation).
            let filtered: Vec<ManagedResourceKind> = profile
                .default_retain_kinds
                .iter()
                .copied()
                .filter(|k| is_kind_applicable_for_execution(profile.platform, *k))
                .collect();
            if filtered.len() != profile.default_retain_kinds.len() {
                profile.default_retain_kinds = if filtered.is_empty() {
                    default_retain_kinds_for_platform(profile.platform)
                } else {
                    filtered
                };
            }
        }
        Ok(profile)
    }

    pub fn load_profile(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        now: u64,
    ) -> BridgeResult<DeviceRecoveryProfile> {
        let mutex = device_mutex(&self.lock_key(device_id))?;
        let _guard = mutex.lock().map_err(|_| "stateUnavailable")?;
        self.load_profile_unlocked(device_id, platform, now)
    }

    fn save_profile_unlocked(&self, profile: &DeviceRecoveryProfile) -> BridgeResult<()> {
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

    /// Serialized CAS profile write: verifies the on-disk revision still matches
    /// `expected_revision` before atomically replacing the file.
    pub fn save_profile_cas(
        &self,
        expected_revision: u64,
        profile: &DeviceRecoveryProfile,
    ) -> BridgeResult<()> {
        let mutex = device_mutex(&self.lock_key(&profile.device_id))?;
        let _guard = mutex.lock().map_err(|_| "stateUnavailable")?;
        let path = self.profile_path(&profile.device_id);
        if path.exists() {
            let on_disk = self.load_profile_unlocked(
                &profile.device_id,
                profile.platform,
                profile.updated_at,
            )?;
            if on_disk.revision != expected_revision {
                return Err("configConflict".into());
            }
        }
        self.save_profile_unlocked(profile)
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
        let mutex = device_mutex(&self.lock_key(device_id))?;
        let _guard = mutex.lock().map_err(|_| "stateUnavailable")?;
        let mut profile = self.load_profile_unlocked(device_id, platform, now)?;
        let effective_platform = profile.platform;
        if effective_platform == TargetPlatformKind::MacOsReserved {
            return Err("platformReserved".into());
        }
        if default_retain_kinds
            .iter()
            .any(|k| !is_kind_applicable_for_execution(effective_platform, *k))
        {
            return Err("resourcePlatformMismatch".into());
        }
        profile.default_mode = default_mode;
        profile.default_retain_kinds = default_retain_kinds;
        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        self.save_profile_unlocked(&profile)?;
        Ok(profile)
    }

    /// Persists write intent (`Prepared`) BEFORE any mutation (R03 / F01 / F02 / F03 / F04).
    /// - Serialized per device with revision increment.
    /// - Reuses earliest proven `original_value` ONLY when host key, account,
    ///   platform, resource scope, and approved scope all match (F04), and
    ///   stores `session_before_value` when distinct from earliest baseline (F03).
    /// - Fails closed before any mutation if journal persistence fails (F02).
    #[allow(clippy::too_many_arguments)]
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
        // FINAL-10: Enforce target-platform registration boundary BEFORE touching disk.
        if platform == TargetPlatformKind::MacOsReserved {
            return Err("platformReserved".into());
        }
        if !is_kind_allowed_for_registration(platform, kind) {
            return Err("resourcePlatformMismatch".into());
        }
        let mutex = device_mutex(&self.lock_key(device_id))?;
        let _guard = mutex.lock().map_err(|_| "stateUnavailable")?;
        let mut profile = self.load_profile_unlocked(device_id, platform, now)?;
        if profile.platform != TargetPlatformKind::Unknown
            && !is_kind_allowed_for_registration(profile.platform, kind)
        {
            return Err("resourcePlatformMismatch".into());
        }
        let existing_prior = profile
            .records
            .iter()
            .find(|rec| rec.resource_id == resource_id)
            .cloned();

        // F03 + F04: Preserve earliest proven baseline ONLY when host key, account,
        // platform, scope, and approved scope match identically; record session_before_value
        // separately when distinct from earliest baseline.
        let (effective_original, session_before_value, effective_ownership) = match existing_prior {
            Some(prior)
                if matches!(
                    prior.state,
                    ResourceState::Retained | ResourceState::Applied | ResourceState::Pending
                ) && prior.ownership != ResourceOwnership::ExternalManual
                    && same_resource_identity(
                        &prior,
                        host_fingerprint,
                        account,
                        platform,
                        scope,
                        approved_scope.as_deref(),
                    ) =>
            {
                let session_before = if observed_before != prior.original_value {
                    Some(observed_before)
                } else {
                    prior.session_before_value
                };
                (
                    prior.original_value,
                    session_before,
                    ResourceOwnership::RetainedFromPriorSession,
                )
            }
            _ => (observed_before, None, ownership),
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
            session_before_value,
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
            backup_ref: None,
            operation_id: Some(new_operation_id()?),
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
        self.save_profile_unlocked(&profile)?;
        Ok(record)
    }

    /// Transitions a `Prepared` record to `Applied` ONLY AFTER readback verification.
    pub fn mark_applied(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        resource_id: &str,
        verified_value: &str,
        now: u64,
    ) -> BridgeResult<ManagedResourceRecord> {
        self.mark_applied_with_backup(device_id, platform, resource_id, verified_value, None, now)
    }

    /// Transitions a `Prepared` record to `Applied` with an optional protected
    /// backup reference digest (never raw file content or secrets).
    pub fn mark_applied_with_backup(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        resource_id: &str,
        verified_value: &str,
        backup_ref: Option<String>,
        now: u64,
    ) -> BridgeResult<ManagedResourceRecord> {
        if platform == TargetPlatformKind::MacOsReserved {
            return Err("platformReserved".into());
        }
        let mutex = device_mutex(&self.lock_key(device_id))?;
        let _guard = mutex.lock().map_err(|_| "stateUnavailable")?;
        let mut profile = self.load_profile_unlocked(device_id, platform, now)?;
        let record = profile
            .records
            .iter_mut()
            .find(|item| item.resource_id == resource_id)
            .ok_or("stateUnavailable")?;
        if !is_kind_allowed_for_registration(profile.platform, record.kind) {
            return Err("resourcePlatformMismatch".into());
        }
        if record.state == ResourceState::ManualOnly {
            return Ok(record.clone());
        }
        record.written_value = verified_value.to_owned();
        record.written_checksum = checksum_value(verified_value);
        if let Some(ref_id) = backup_ref {
            record.backup_ref = Some(ref_id);
        }
        record.state = ResourceState::Applied;
        record.updated_at = now;
        validate_record_no_secrets(record)?;
        let updated = record.clone();
        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        self.save_profile_unlocked(&profile)?;
        Ok(updated)
    }

    /// Marks an explicitly reverted resource as `Restored` after live readback
    /// verification (e.g., mid-session `config_restore` or `skills::disable`).
    pub fn mark_restored(
        &self,
        device_id: &str,
        platform: TargetPlatformKind,
        resource_id: &str,
        now: u64,
    ) -> BridgeResult<()> {
        let mutex = device_mutex(&self.lock_key(device_id))?;
        let _guard = mutex.lock().map_err(|_| "stateUnavailable")?;
        let path = self.profile_path(device_id);
        if !path.exists() {
            return Ok(());
        }
        let mut profile = self.load_profile_unlocked(device_id, platform, now)?;
        if let Some(record) = profile
            .records
            .iter_mut()
            .find(|item| item.resource_id == resource_id)
        {
            record.state = ResourceState::Restored;
            record.updated_at = now;
            profile.revision = profile.revision.saturating_add(1);
            profile.updated_at = now;
            self.save_profile_unlocked(&profile)?;
        }
        Ok(())
    }
}
