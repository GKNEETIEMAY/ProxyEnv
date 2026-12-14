//! Live production `ResourceAdapter` for the unified `RestoreEngine` (DF-B R02 / R07).
//!
//! Replaces placeholder `written_value` spoofing and blanket `Pending` returns
//! with real per-resource live inspection, conditional rollback, and readback
//! verification:
//! - `KnownHostsEntry`: surgical line-level CAS inspect & removal (`known_hosts.rs`)
//! - `DedicatedAuthorizedKey`: exact line CAS inspect & removal (`handshake.rs`)
//! - `AiToolConfig`: real remote `restore-preview` / `restore` + readback via `ssh::remote`
//! - `ProjectedSkill`: real remote `status` / `remove` + conflict detection via `skills.rs`
//! - `HelperStaticFiles`: real `vscode_network::restore` when applicable
//! - Privileged target-side resources (`FirewallRule`, `SshdServiceState`,
//!   `SshdStartupType`, `NetworkProfileCategory`, `OpenSshServerInstall`):
//!   delegated to an owner-authorized `TargetFinalizeDispatcher` (DF-C) when
//!   available, otherwise honestly reported as `PermissionDenied` / `Offline`
//!   (`Unknown`, NEVER spoofing `written_value` as `current_value`!).

use super::{
    default_known_hosts_path,
    engine::{ObservedResource, ResourceAdapter, UndoReceipt},
    known_hosts,
    model::{
        safe_display_scope, ManagedResourceKind, ManagedResourceRecord, ObservationStatus,
        ReadReason, TargetPlatformKind,
    },
    platform_policy::{default_manual_guidance, is_kind_applicable_for_execution},
};
use crate::features::remote_bridge::{
    skills::{self, SkillProjectionState},
    ssh, vscode_network,
};
use serde_json::json;
use std::{collections::HashMap, path::PathBuf};

const LINUX_STATUS_PROBE_TOKEN: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

fn linux_status_shows_unmanaged(status: &serde_json::Value) -> bool {
    status["owned"].as_bool() == Some(false)
        && status["previousPort"].is_null()
        && status["configured"].as_bool() == Some(false)
}

fn build_linux_status_probe_request(tool: &str) -> serde_json::Value {
    json!({
        "operation": "status",
        "tool": tool,
        "sessionToken": LINUX_STATUS_PROBE_TOKEN,
    })
}

/// Optional owner-authorized target-side dispatcher for privileged system
/// resources (wired by DF-C one-shot target finalize contract).
pub trait TargetFinalizeDispatcher {
    fn inspect_target_resource(
        &mut self,
        record: &ManagedResourceRecord,
        now: u64,
    ) -> ObservedResource;
    fn dispatch_target_undo(&mut self, record: &ManagedResourceRecord, now: u64) -> UndoReceipt;
}

#[derive(Debug, Clone)]
struct CachedToolRestoreCtx {
    tool: String,
    expected_hash: String,
    backup_hash: String,
    permission_hardening: bool,
}

/// Real bounded control context for a live or authorized historical target.
#[derive(Debug, Clone)]
pub struct RecoveryTargetContext {
    pub target_id: String,
    pub target_fingerprint: String,
    pub platform: TargetPlatformKind,
    pub reachable: bool,
    pub authorization_active: bool,
    pub known_hosts_path: Option<PathBuf>,
    pub authorized_keys_path: Option<PathBuf>,
}

pub struct LiveRecoveryAdapter {
    ctx: Option<RecoveryTargetContext>,
    known_hosts_path: Option<PathBuf>,
    authorized_keys_path: Option<PathBuf>,
    target_reachable: bool,
    authorization_active: bool,
    now: u64,
    tool_restore_ctx: HashMap<String, CachedToolRestoreCtx>,
    target_dispatcher: Option<Box<dyn TargetFinalizeDispatcher>>,
}

impl LiveRecoveryAdapter {
    #[cfg(test)]
    pub fn new(known_hosts_path: Option<PathBuf>, target_reachable: bool, now: u64) -> Self {
        Self {
            ctx: None,
            known_hosts_path,
            authorized_keys_path: None,
            target_reachable,
            authorization_active: true,
            now,
            tool_restore_ctx: HashMap::new(),
            target_dispatcher: None,
        }
    }

    pub fn with_context(ctx: RecoveryTargetContext, now: u64) -> Self {
        Self {
            known_hosts_path: ctx.known_hosts_path.clone(),
            authorized_keys_path: ctx.authorized_keys_path.clone(),
            target_reachable: ctx.reachable,
            authorization_active: ctx.authorization_active,
            ctx: Some(ctx),
            now,
            tool_restore_ctx: HashMap::new(),
            target_dispatcher: None,
        }
    }

    #[allow(dead_code)]
    pub fn with_authorization(mut self, authorization_active: bool) -> Self {
        self.authorization_active = authorization_active;
        if let Some(ctx) = self.ctx.as_mut() {
            ctx.authorization_active = authorization_active;
        }
        self
    }

    #[allow(dead_code)]
    pub fn with_authorized_keys_path(mut self, path: PathBuf) -> Self {
        self.authorized_keys_path = Some(path);
        self
    }

    #[allow(dead_code)]
    pub fn with_target_dispatcher(mut self, dispatcher: Box<dyn TargetFinalizeDispatcher>) -> Self {
        self.target_dispatcher = Some(dispatcher);
        self
    }

    fn resolved_known_hosts_path(&self) -> Option<PathBuf> {
        self.known_hosts_path
            .clone()
            .or_else(default_known_hosts_path)
    }

    fn resolved_tool_name(record: &ManagedResourceRecord) -> Option<String> {
        if let Some(scope) = record.approved_scope.as_deref() {
            if matches!(scope, "codex" | "claude") {
                return Some(scope.to_owned());
            }
        }
        let prefix = record.scope.split(':').next().unwrap_or("");
        if matches!(prefix, "codex" | "claude") {
            return Some(prefix.to_owned());
        }
        None
    }

    fn resolved_skill_id(record: &ManagedResourceRecord) -> Option<String> {
        record
            .resource_id
            .strip_prefix("skill:")
            .map(ToOwned::to_owned)
            .filter(|id| !id.is_empty())
    }

    fn verify_context_matches_record(&self, record: &ManagedResourceRecord) -> bool {
        let Some(ctx) = self.ctx.as_ref() else {
            return false;
        };
        if ctx.target_id != record.device_id {
            return false;
        }
        if record.platform != TargetPlatformKind::Unknown && ctx.platform != record.platform {
            return false;
        }
        if !record.host_fingerprint.is_empty()
            && !ctx.target_fingerprint.is_empty()
            && ctx.target_fingerprint != record.host_fingerprint
        {
            return false;
        }
        true
    }

    fn effective_target_platform(&self, record: &ManagedResourceRecord) -> TargetPlatformKind {
        self.ctx
            .as_ref()
            .map(|c| c.platform)
            .unwrap_or(record.platform)
    }

    fn check_platform_applicable(&self, record: &ManagedResourceRecord) -> bool {
        let target_platform = self.effective_target_platform(record);
        if record.platform != TargetPlatformKind::Unknown && record.platform != target_platform {
            return false;
        }
        is_kind_applicable_for_execution(target_platform, record.kind)
    }

    fn inspect_ai_tool_config(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        let Some(ctx) = self.ctx.clone() else {
            return ObservedResource::unverified(
                false,
                true,
                self.authorization_active,
                ObservationStatus::Offline,
                ReadReason::Offline,
                self.now,
            );
        };
        if !self.target_reachable || !self.verify_context_matches_record(record) {
            return ObservedResource::unverified(
                false,
                true,
                self.authorization_active,
                ObservationStatus::Offline,
                ReadReason::Offline,
                self.now,
            );
        }
        if ctx.platform != TargetPlatformKind::Linux {
            return ObservedResource::unverified(
                true,
                true,
                self.authorization_active,
                ObservationStatus::Unsupported,
                ReadReason::Unsupported,
                self.now,
            );
        }
        let Some(tool) = Self::resolved_tool_name(record) else {
            return ObservedResource::unverified(
                true,
                true,
                self.authorization_active,
                ObservationStatus::ReadFailed,
                ReadReason::CorruptState,
                self.now,
            );
        };
        match ssh::remote(
            &ctx.target_id,
            json!({ "operation": "restore-preview", "tool": tool }),
        ) {
            Ok(value) => {
                let expected_hash = value["expectedHash"].as_str().unwrap_or_default();
                let backup_hash = value["backupHash"].as_str().unwrap_or_default();
                let permission_hardening = value["permissionHardening"].as_bool().unwrap_or(false);
                let configured = value["configured"].as_bool().unwrap_or(true);
                let remote_changed = value["remoteChanged"].as_bool().unwrap_or(false);

                if !expected_hash.is_empty() && !backup_hash.is_empty() {
                    self.tool_restore_ctx.insert(
                        record.resource_id.clone(),
                        CachedToolRestoreCtx {
                            tool,
                            expected_hash: expected_hash.to_owned(),
                            backup_hash: backup_hash.to_owned(),
                            permission_hardening,
                        },
                    );
                }

                if !configured {
                    // Already back at pre-session original baseline!
                    let current = record.original_value.canonical_str().map(ToOwned::to_owned);
                    ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        current,
                        self.now,
                    )
                } else if remote_changed {
                    ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        Some("externalModified".to_owned()),
                        self.now,
                    )
                } else if !expected_hash.is_empty() {
                    let live_marker = format!("managedRoute:{expected_hash}");
                    ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        Some(live_marker),
                        self.now,
                    )
                } else {
                    ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        self.now,
                    )
                }
            }
            Err(code) if code == "configConflict" => ObservedResource::live(
                true,
                self.authorization_active,
                false,
                Some("externalModified".to_owned()),
                self.now,
            ),
            Err(code) if code == "noBackup" => {
                // Verify live status before concluding already-restored vs external drift.
                // Linux frozen `status` payload requires a syntactically valid 64-hex
                // sessionToken; check `owned == false && previousPort == null` so a
                // probe token never masks an active managed marker or bridge port.
                match ssh::remote(&ctx.target_id, build_linux_status_probe_request(&tool)) {
                    Ok(status) if linux_status_shows_unmanaged(&status) => {
                        let current = record.original_value.canonical_str().map(ToOwned::to_owned);
                        ObservedResource::live(
                            true,
                            self.authorization_active,
                            false,
                            current,
                            self.now,
                        )
                    }
                    Ok(_) => ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        Some("externalModified".to_owned()),
                        self.now,
                    ),
                    Err(_) => ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        self.now,
                    ),
                }
            }
            Err(code)
                if code == "sshTimeout"
                    || code == "sshConnectionRefused"
                    || code == "sshHostUnreachable" =>
            {
                ObservedResource::unverified(
                    false,
                    true,
                    self.authorization_active,
                    ObservationStatus::Offline,
                    ReadReason::Offline,
                    self.now,
                )
            }
            Err(_) => ObservedResource::unverified(
                true,
                true,
                self.authorization_active,
                ObservationStatus::ReadFailed,
                ReadReason::ReadFailed,
                self.now,
            ),
        }
    }

    fn undo_ai_tool_config(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        let Some(ctx) = self.ctx.clone() else {
            return UndoReceipt::UnverifiedPending {
                guidance: default_manual_guidance(
                    self.effective_target_platform(record),
                    record.kind,
                    &safe_display_scope(record.kind, &record.scope),
                ),
            };
        };
        if ctx.platform != TargetPlatformKind::Linux || !self.verify_context_matches_record(record)
        {
            return UndoReceipt::Failed {
                reason: "resourcePlatformMismatch".to_owned(),
            };
        }
        // Requirement 5: Always re-read & verify immediately before executing undo if
        // cached restore context is absent; never overwrite without verified backup/hash!
        if !self.tool_restore_ctx.contains_key(&record.resource_id) {
            let recheck = self.inspect_ai_tool_config(record);
            if !recheck.is_live_verified() {
                return UndoReceipt::UnverifiedPending {
                    guidance: default_manual_guidance(
                        ctx.platform,
                        record.kind,
                        &safe_display_scope(record.kind, &record.scope),
                    ),
                };
            }
            if recheck.current_value.as_deref() == Some("externalModified") {
                return UndoReceipt::Conflict {
                    reason: "externalModification".to_owned(),
                };
            }
            if recheck.matches_original(&record.original_value) {
                return UndoReceipt::Verified;
            }
        }
        let Some(restore_ctx) = self.tool_restore_ctx.get(&record.resource_id).cloned() else {
            return UndoReceipt::UnverifiedPending {
                guidance: default_manual_guidance(
                    ctx.platform,
                    record.kind,
                    &safe_display_scope(record.kind, &record.scope),
                ),
            };
        };
        match ssh::remote(
            &ctx.target_id,
            json!({
                "operation": "restore",
                "tool": restore_ctx.tool,
                "expectedHash": restore_ctx.expected_hash,
                "backupHash": restore_ctx.backup_hash,
                "repairPermissions": restore_ctx.permission_hardening,
            }),
        ) {
            Ok(_) => {
                // Readback verification: confirm marker and managed route are both removed.
                match ssh::remote(
                    &ctx.target_id,
                    build_linux_status_probe_request(&restore_ctx.tool),
                ) {
                    Ok(status) if linux_status_shows_unmanaged(&status) => UndoReceipt::Verified,
                    Ok(_) => UndoReceipt::UnverifiedPending {
                        guidance: format!(
                            "Verify {} configuration readback on target device.",
                            restore_ctx.tool
                        ),
                    },
                    Err(_) => UndoReceipt::UnverifiedPending {
                        guidance: format!(
                            "Restore command sent for {}, but readback verification failed.",
                            restore_ctx.tool
                        ),
                    },
                }
            }
            Err(code) if code == "configConflict" => UndoReceipt::Conflict { reason: code },
            Err(code) => UndoReceipt::Failed { reason: code },
        }
    }

    fn inspect_projected_skill(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        let Some(ctx) = self.ctx.clone() else {
            return ObservedResource::unverified(
                false,
                true,
                self.authorization_active,
                ObservationStatus::Offline,
                ReadReason::Offline,
                self.now,
            );
        };
        if !self.target_reachable || !self.verify_context_matches_record(record) {
            return ObservedResource::unverified(
                false,
                true,
                self.authorization_active,
                ObservationStatus::Offline,
                ReadReason::Offline,
                self.now,
            );
        }
        let Some(skill_id) = Self::resolved_skill_id(record) else {
            return ObservedResource::unverified(
                true,
                true,
                self.authorization_active,
                ObservationStatus::ReadFailed,
                ReadReason::CorruptState,
                self.now,
            );
        };
        match skills::inspect_projected_skill_live(
            &ctx.target_id,
            &ctx.target_fingerprint,
            &skill_id,
        ) {
            Ok(SkillProjectionState::Synced) => ObservedResource::live(
                true,
                self.authorization_active,
                false,
                Some(record.written_value.clone()),
                self.now,
            ),
            Ok(SkillProjectionState::NotSynced) => {
                ObservedResource::live(true, self.authorization_active, false, None, self.now)
            }
            Ok(SkillProjectionState::Conflict | SkillProjectionState::LocalChanged) => {
                ObservedResource::live(
                    true,
                    self.authorization_active,
                    false,
                    Some("externalModified".to_owned()),
                    self.now,
                )
            }
            Ok(SkillProjectionState::Unavailable) | Err(_) => ObservedResource::unverified(
                true,
                true,
                self.authorization_active,
                ObservationStatus::ReadFailed,
                ReadReason::ReadFailed,
                self.now,
            ),
        }
    }

    fn undo_projected_skill(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        let Some(ctx) = self.ctx.clone() else {
            return UndoReceipt::UnverifiedPending {
                guidance: format!(
                    "Reconnect to remove projected skill '{}'.",
                    safe_display_scope(record.kind, &record.scope)
                ),
            };
        };
        let Some(skill_id) = Self::resolved_skill_id(record) else {
            return UndoReceipt::Failed {
                reason: "invalidRequest".to_owned(),
            };
        };
        match skills::remove_projected_skill_live(
            &ctx.target_id,
            &ctx.target_fingerprint,
            &skill_id,
        ) {
            Ok(()) => UndoReceipt::Verified,
            Err(code) if code == "configConflict" => UndoReceipt::Conflict { reason: code },
            Err(code) => UndoReceipt::Failed { reason: code },
        }
    }

    fn inspect_authorized_key(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        if let Some(path) = self.authorized_keys_path.as_ref() {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                    return ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::CorruptState,
                        self.now,
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        None,
                        self.now,
                    );
                }
                Err(_) => {
                    return ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        self.now,
                    );
                }
                Ok(_) => {}
            }
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    let found = text.lines().any(|line| line.trim() == record.written_value);
                    let current = found.then(|| record.written_value.clone());
                    return ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        current,
                        self.now,
                    );
                }
                Err(_) => {
                    return ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        self.now,
                    );
                }
            }
        }
        ObservedResource::unverified(
            self.target_reachable,
            record.approved_scope.as_deref() != Some("adminSharedAuthorizedKeys"),
            self.authorization_active,
            if self.target_reachable {
                ObservationStatus::PermissionDenied
            } else {
                ObservationStatus::Offline
            },
            if self.target_reachable {
                ReadReason::PermissionDenied
            } else {
                ReadReason::Offline
            },
            self.now,
        )
    }

    fn undo_authorized_key(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        let target_platform = self.effective_target_platform(record);
        #[cfg(windows)]
        if target_platform == TargetPlatformKind::Windows {
            if let Some(path) = self.authorized_keys_path.as_ref() {
                use crate::features::remote_bridge::target_os::windows_bridge::handshake;
                match handshake::remove_managed_authorized_key_cas(
                    path,
                    &record.written_value,
                    &record.written_checksum,
                ) {
                    Ok(_) => {
                        // Readback verify line is gone while leaving existing keys intact.
                        let still_present = std::fs::read_to_string(path)
                            .map(|t| t.lines().any(|l| l.trim() == record.written_value))
                            .unwrap_or(false);
                        if still_present {
                            return UndoReceipt::Failed {
                                reason: "writeFailed".to_owned(),
                            };
                        }
                        return UndoReceipt::Verified;
                    }
                    Err(code) if code == "configConflict" => {
                        return UndoReceipt::Conflict { reason: code }
                    }
                    Err(code) => return UndoReceipt::Failed { reason: code },
                }
            }
        }
        UndoReceipt::UnverifiedPending {
            guidance: record.manual_guidance.clone().unwrap_or_else(|| {
                default_manual_guidance(
                    target_platform,
                    record.kind,
                    &safe_display_scope(record.kind, &record.scope),
                )
            }),
        }
    }
}

impl ResourceAdapter for LiveRecoveryAdapter {
    fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        // FINAL-09 / FINAL-10: Dispatch strictly by target device platform!
        // Never allow Windows-only resources to be inspected as applicable on Linux/macOS/Unknown.
        if !self.check_platform_applicable(record) {
            return ObservedResource::unverified(
                self.target_reachable,
                !record.kind.requires_elevated_privilege(),
                self.authorization_active,
                ObservationStatus::Unsupported,
                ReadReason::Unsupported,
                self.now,
            );
        }
        let target_platform = self.effective_target_platform(record);
        match record.kind {
            ManagedResourceKind::KnownHostsEntry => {
                let Some(path) = self.resolved_known_hosts_path() else {
                    return ObservedResource::unverified(
                        false,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        self.now,
                    );
                };
                match known_hosts::inspect_managed_known_host(
                    &path,
                    &record.written_value,
                    &record.written_checksum,
                ) {
                    Ok(current) => ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        current,
                        self.now,
                    ),
                    Err(_) => ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::CorruptState,
                        self.now,
                    ),
                }
            }
            ManagedResourceKind::AiToolConfig => self.inspect_ai_tool_config(record),
            ManagedResourceKind::ProjectedSkill => self.inspect_projected_skill(record),
            ManagedResourceKind::DedicatedAuthorizedKey => self.inspect_authorized_key(record),
            ManagedResourceKind::OpenSshServerInstall
            | ManagedResourceKind::SshdServiceState
            | ManagedResourceKind::SshdStartupType
            | ManagedResourceKind::FirewallRule
            | ManagedResourceKind::NetworkProfileCategory => {
                if target_platform != TargetPlatformKind::Windows {
                    return ObservedResource::unverified(
                        self.target_reachable,
                        false,
                        self.authorization_active,
                        ObservationStatus::Unsupported,
                        ReadReason::Unsupported,
                        self.now,
                    );
                }
                if let Some(dispatcher) = self.target_dispatcher.as_mut() {
                    return dispatcher.inspect_target_resource(record, self.now);
                }
                if !self.target_reachable {
                    ObservedResource::unverified(
                        false,
                        false,
                        self.authorization_active,
                        ObservationStatus::Offline,
                        ReadReason::Offline,
                        self.now,
                    )
                } else {
                    ObservedResource::unverified(
                        true,
                        false,
                        self.authorization_active,
                        ObservationStatus::PermissionDenied,
                        ReadReason::PermissionDenied,
                        self.now,
                    )
                }
            }
            ManagedResourceKind::HelperStaticFiles | ManagedResourceKind::AiToolTemplate => {
                if !self.target_reachable {
                    ObservedResource::unverified(
                        false,
                        true,
                        self.authorization_active,
                        ObservationStatus::Offline,
                        ReadReason::Offline,
                        self.now,
                    )
                } else {
                    ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::Unsupported,
                        ReadReason::Unsupported,
                        self.now,
                    )
                }
            }
        }
    }

    fn apply_undo(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        // FINAL-09 / FINAL-10: Reject any cross-platform / reserved resource before mutation!
        if !self.check_platform_applicable(record) {
            return UndoReceipt::Failed {
                reason: "resourcePlatformMismatch".to_owned(),
            };
        }
        let target_platform = self.effective_target_platform(record);
        match record.kind {
            ManagedResourceKind::KnownHostsEntry => {
                let Some(path) = self.resolved_known_hosts_path() else {
                    return UndoReceipt::Failed {
                        reason: "sshConfigMissing".to_owned(),
                    };
                };
                match known_hosts::remove_managed_known_host_cas(
                    &path,
                    &record.written_value,
                    &record.written_checksum,
                ) {
                    Ok(
                        known_hosts::KnownHostsRemovalOutcome::Removed
                        | known_hosts::KnownHostsRemovalOutcome::AlreadyAbsent,
                    ) => {
                        // Readback verify entry is actually absent before reporting Verified.
                        match known_hosts::inspect_managed_known_host(
                            &path,
                            &record.written_value,
                            &record.written_checksum,
                        ) {
                            Ok(None) => UndoReceipt::Verified,
                            _ => UndoReceipt::Failed {
                                reason: "readVerificationFailed".to_owned(),
                            },
                        }
                    }
                    Ok(known_hosts::KnownHostsRemovalOutcome::ConflictModified) => {
                        UndoReceipt::Conflict {
                            reason: "externalModification".to_owned(),
                        }
                    }
                    Err(reason) => UndoReceipt::Failed { reason },
                }
            }
            ManagedResourceKind::AiToolConfig => self.undo_ai_tool_config(record),
            ManagedResourceKind::ProjectedSkill => self.undo_projected_skill(record),
            ManagedResourceKind::DedicatedAuthorizedKey => self.undo_authorized_key(record),
            ManagedResourceKind::HelperStaticFiles if record.scope == "vscode_network" => {
                if let Some(ctx) = self.ctx.as_ref() {
                    if ctx.platform != TargetPlatformKind::Linux {
                        return UndoReceipt::Failed {
                            reason: "resourcePlatformMismatch".to_owned(),
                        };
                    }
                    match vscode_network::restore(&ctx.target_id) {
                        Ok(()) => UndoReceipt::Verified,
                        Err(code) => UndoReceipt::Failed { reason: code },
                    }
                } else {
                    UndoReceipt::UnverifiedPending {
                        guidance: default_manual_guidance(
                            target_platform,
                            record.kind,
                            &safe_display_scope(record.kind, &record.scope),
                        ),
                    }
                }
            }
            ManagedResourceKind::OpenSshServerInstall
            | ManagedResourceKind::SshdServiceState
            | ManagedResourceKind::SshdStartupType
            | ManagedResourceKind::FirewallRule
            | ManagedResourceKind::NetworkProfileCategory => {
                if target_platform != TargetPlatformKind::Windows {
                    return UndoReceipt::Failed {
                        reason: "resourcePlatformMismatch".to_owned(),
                    };
                }
                if let Some(dispatcher) = self.target_dispatcher.as_mut() {
                    return dispatcher.dispatch_target_undo(record, self.now);
                }
                UndoReceipt::UnverifiedPending {
                    guidance: record.manual_guidance.clone().unwrap_or_else(|| {
                        default_manual_guidance(
                            target_platform,
                            record.kind,
                            &safe_display_scope(record.kind, &record.scope),
                        )
                    }),
                }
            }
            _ => UndoReceipt::UnverifiedPending {
                guidance: record.manual_guidance.clone().unwrap_or_else(|| {
                    default_manual_guidance(
                        target_platform,
                        record.kind,
                        &safe_display_scope(record.kind, &record.scope),
                    )
                }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_bridge::target_os::linux;

    #[test]
    fn linux_status_probe_request_satisfies_frozen_linux_wire_contract() {
        for tool in ["claude", "codex"] {
            let req = build_linux_status_probe_request(tool);
            let (payload, operation) = linux::remote_payload(&req)
                .expect("status probe request must satisfy frozen Linux wire validation");
            assert_eq!(operation, "status");
            assert!(payload.contains(&format!("tool='{tool}'")));
        }
    }

    #[test]
    fn linux_status_unmanaged_check_requires_marker_and_port_cleared() {
        assert!(linux_status_shows_unmanaged(&json!({
            "configured": false,
            "owned": false,
            "previousPort": null,
            "remoteModel": null,
            "profileHash": "a".repeat(64)
        })));
        // Probe token makes `configured` false even when an active route exists:
        // owned=true or non-null previousPort MUST NOT be treated as restored!
        assert!(!linux_status_shows_unmanaged(&json!({
            "configured": false,
            "owned": true,
            "previousPort": 15721
        })));
        assert!(!linux_status_shows_unmanaged(&json!({
            "configured": false,
            "owned": false,
            "previousPort": 15721
        })));
        assert!(!linux_status_shows_unmanaged(&json!({
            "configured": true,
            "owned": false,
            "previousPort": null
        })));
    }
}
