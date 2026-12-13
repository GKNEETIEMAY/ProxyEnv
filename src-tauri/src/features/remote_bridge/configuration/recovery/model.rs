//! Unified three-mode exit & configuration recovery domain model (D-F11 – D-F19).
//!
//! Covers Windows, Linux, and a reserved macOS contract through one shared
//! schema: snapshots, resource ownership, dependency validation, preview digest
//! binding, and inverse-order execution results.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetPlatformKind {
    #[default]
    Windows,
    Linux,
    MacOsReserved,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExitRestoreModeKind {
    FullRestore,
    #[default]
    PartialRestore,
    RetainConfiguration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum ExitRestoreMode {
    FullRestore,
    PartialRestore {
        #[serde(default, rename = "retainResourceIds")]
        retain_resource_ids: Vec<String>,
    },
    RetainConfiguration,
}

impl ExitRestoreMode {
    pub fn kind(&self) -> ExitRestoreModeKind {
        match self {
            Self::FullRestore => ExitRestoreModeKind::FullRestore,
            Self::PartialRestore { .. } => ExitRestoreModeKind::PartialRestore,
            Self::RetainConfiguration => ExitRestoreModeKind::RetainConfiguration,
        }
    }
}

/// Strictly bounded set of RouteSpan-managed configuration resources.
/// User projects and personal data are NEVER members of this enum and are
/// never modified or deleted by the recovery engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ManagedResourceKind {
    OpenSshServerInstall,
    SshdServiceState,
    SshdStartupType,
    FirewallRule,
    NetworkProfileCategory,
    KnownHostsEntry,
    DedicatedAuthorizedKey,
    HelperStaticFiles,
    AiToolConfig,
    AiToolTemplate,
    ProjectedSkill,
}

impl ManagedResourceKind {
    /// Product default recommendation for Partial Restore (D-F11 / T20):
    /// keep OpenSSH Server installation (and static helper files if present),
    /// while restoring sshd state, firewall rules, network category, new host
    /// trust entries, dedicated keys, AI active configs, and projected skills.
    pub fn default_partial_retain(self) -> bool {
        matches!(self, Self::OpenSshServerInstall | Self::HelperStaticFiles)
    }

    /// Strict inverse-dependency execution rank (D-F14 / T30):
    /// Lower ranks execute first after data-plane cutoff. Resources that can
    /// sever the SSH management channel (firewall, sshd, network profile,
    /// OpenSSH install) ALWAYS execute last.
    pub fn restore_phase_rank(self) -> u8 {
        match self {
            Self::AiToolConfig => 10,
            Self::AiToolTemplate => 15,
            Self::ProjectedSkill => 20,
            Self::HelperStaticFiles => 30,
            Self::KnownHostsEntry => 40,
            Self::DedicatedAuthorizedKey => 50,
            Self::FirewallRule => 60,
            Self::SshdServiceState => 70,
            Self::SshdStartupType => 80,
            Self::NetworkProfileCategory => 90,
            Self::OpenSshServerInstall => 100,
        }
    }

    pub fn requires_elevated_privilege(self) -> bool {
        matches!(
            self,
            Self::OpenSshServerInstall
                | Self::SshdServiceState
                | Self::SshdStartupType
                | Self::FirewallRule
                | Self::NetworkProfileCategory
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "camelCase")]
pub enum OriginalValue {
    Known(String),
    Absent,
    Unknown,
}

impl OriginalValue {
    pub fn is_auto_restorable(&self) -> bool {
        !matches!(self, Self::Unknown)
    }

    pub fn canonical_str(&self) -> Option<&str> {
        match self {
            Self::Known(val) => Some(val.as_str()),
            Self::Absent | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResourceOwnership {
    ManagedBySession,
    RetainedFromPriorSession,
    ExternalManual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrivilegeLevel {
    User,
    ElevatedAdmin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UndoAction {
    RestoreValue,
    RemoveCreated,
    StopService,
    UninstallPackage,
    RemoveLine,
    ManualOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResourceState {
    Prepared,
    Applied,
    Retained,
    Restoring,
    Restored,
    Conflict,
    Pending,
    Failed,
    ManualOnly,
}

impl ResourceState {
    pub fn is_active_managed(self) -> bool {
        matches!(
            self,
            Self::Prepared | Self::Applied | Self::Retained | Self::Restoring | Self::Pending
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedResourceRecord {
    pub device_id: String,
    pub host_fingerprint: String,
    pub account: String,
    pub platform: TargetPlatformKind,
    pub session_id: String,
    pub generation: u64,
    pub resource_id: String,
    pub kind: ManagedResourceKind,
    /// Non-secret resource identifier (e.g. rule name, service name, host key line ref).
    pub scope: String,
    pub original_value: OriginalValue,
    pub written_value: String,
    pub written_checksum: String,
    pub ownership: ResourceOwnership,
    pub privilege: PrivilegeLevel,
    #[serde(default)]
    pub dependencies: Vec<String>,
    pub retainable: bool,
    pub undo_action: UndoAction,
    pub state: ResourceState,
    #[serde(default)]
    pub approved_scope: Option<String>,
    pub updated_at: u64,
    #[serde(default)]
    pub manual_guidance: Option<String>,
}

impl ManagedResourceRecord {
    pub fn can_auto_restore(&self) -> bool {
        self.ownership != ResourceOwnership::ExternalManual
            && self.undo_action != UndoAction::ManualOnly
            && self.original_value.is_auto_restorable()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecoveryProfile {
    pub version: u32,
    pub device_id: String,
    pub platform: TargetPlatformKind,
    pub default_mode: ExitRestoreModeKind,
    #[serde(default)]
    pub default_retain_kinds: Vec<ManagedResourceKind>,
    #[serde(default)]
    pub records: Vec<ManagedResourceRecord>,
    pub revision: u64,
    pub updated_at: u64,
}

impl DeviceRecoveryProfile {
    pub fn new(device_id: String, platform: TargetPlatformKind, now: u64) -> Self {
        Self {
            version: 1,
            device_id,
            platform,
            default_mode: ExitRestoreModeKind::PartialRestore,
            default_retain_kinds: vec![ManagedResourceKind::OpenSshServerInstall],
            records: Vec::new(),
            revision: 1,
            updated_at: now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyConflict {
    pub resource_id: String,
    pub depends_on_id: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreviewItem {
    pub resource_id: String,
    pub kind: ManagedResourceKind,
    pub scope: String,
    pub ownership: ResourceOwnership,
    pub privilege: PrivilegeLevel,
    pub state: ResourceState,
    pub auto_restorable: bool,
    pub retainable: bool,
    pub default_retain: bool,
    pub selected_action: PreviewItemAction,
    #[serde(default)]
    pub non_restorable_reason: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub manual_guidance: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PreviewItemAction {
    Restore,
    Retain,
    ManualOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreview {
    pub device_id: String,
    pub platform: TargetPlatformKind,
    pub generation: u64,
    pub change_set_digest: String,
    pub mode: ExitRestoreModeKind,
    pub data_plane_cutoff_always: bool,
    pub items: Vec<RestorePreviewItem>,
    pub conflicts: Vec<DependencyConflict>,
    pub can_execute: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreItemResult {
    pub resource_id: String,
    pub kind: ManagedResourceKind,
    pub scope: String,
    pub final_state: ResourceState,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub manual_guidance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub device_id: String,
    pub generation: u64,
    pub mode: ExitRestoreModeKind,
    pub data_plane_closed: bool,
    pub halted_by_revocation: bool,
    pub items: Vec<RestoreItemResult>,
}

impl RestoreReport {
    #[allow(dead_code)]
    pub fn has_pending_or_conflict(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(
                item.final_state,
                ResourceState::Pending | ResourceState::Conflict | ResourceState::Failed
            )
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectWithModeRequest {
    pub confirmed: bool,
    pub generation: u64,
    pub change_set_digest: String,
    pub mode: ExitRestoreMode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectWithModeResult {
    pub summary: crate::features::remote_bridge::Summary,
    pub report: RestoreReport,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreRetainedRequest {
    pub device_id: String,
    pub expected_revision: u64,
    pub change_set_digest: String,
    pub mode: ExitRestoreMode,
}

pub fn checksum_value(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// Deterministic digest binding preview confirmation to the exact managed
/// record set and device identity so stale confirmations fail closed (D-F18).
pub fn compute_change_set_digest(device_id: &str, records: &[ManagedResourceRecord]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"RouteSpan/restore-changeset/v1\0");
    hasher.update(device_id.as_bytes());
    hasher.update(b"\0");
    let mut sorted: Vec<&ManagedResourceRecord> = records.iter().collect();
    sorted.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));
    for record in sorted {
        hasher.update(record.resource_id.as_bytes());
        hasher.update(b"|");
        hasher.update(record.scope.as_bytes());
        hasher.update(b"|");
        hasher.update(record.written_checksum.as_bytes());
        hasher.update(b"|");
        hasher.update(format!("{:?}|{:?}\n", record.ownership, record.state).as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Validates retention dependency constraints for Partial Restore (D-F11 / T24).
/// Blocks illegal combinations such as retaining `SshdServiceState` or
/// `FirewallRule` while uninstalling `OpenSshServerInstall`, or explicitly
/// retaining a record whose required dependency is scheduled to be undone.
pub fn validate_retention_dependencies(
    records: &[ManagedResourceRecord],
    retain_ids: &HashSet<String>,
) -> Vec<DependencyConflict> {
    let mut conflicts = Vec::new();
    let active_records: Vec<&ManagedResourceRecord> = records
        .iter()
        .filter(|r| r.state.is_active_managed() && r.can_auto_restore())
        .collect();

    let is_being_undone = |rec: &ManagedResourceRecord| -> bool {
        rec.can_auto_restore() && !retain_ids.contains(&rec.resource_id)
    };

    for record in &active_records {
        if !retain_ids.contains(&record.resource_id) {
            continue;
        }
        // 1. Explicit record-declared dependencies must also be retained if they are scheduled for undo.
        for dep_id in &record.dependencies {
            if let Some(dep) = active_records.iter().find(|r| r.resource_id == *dep_id) {
                if is_being_undone(dep) {
                    conflicts.push(DependencyConflict {
                        resource_id: record.resource_id.clone(),
                        depends_on_id: dep.resource_id.clone(),
                        code: "dependencyWouldBeRestored".into(),
                    });
                }
            }
        }
        // 2. Semantic kind dependencies:
        //    - Retaining sshd service / startup type / firewall rule cannot coexist with uninstalling OpenSSH Server.
        if matches!(
            record.kind,
            ManagedResourceKind::SshdServiceState
                | ManagedResourceKind::SshdStartupType
                | ManagedResourceKind::FirewallRule
        ) {
            for dep in &active_records {
                if dep.kind == ManagedResourceKind::OpenSshServerInstall
                    && dep.undo_action == UndoAction::UninstallPackage
                    && is_being_undone(dep)
                    && !conflicts.iter().any(|c| {
                        c.resource_id == record.resource_id && c.depends_on_id == dep.resource_id
                    })
                {
                    conflicts.push(DependencyConflict {
                        resource_id: record.resource_id.clone(),
                        depends_on_id: dep.resource_id.clone(),
                        code: "requiresOpenSshInstall".into(),
                    });
                }
            }
        }
        //    - Retaining FirewallRule while stopping sshd service is flagged so unused open ports aren't silently left behind.
        if record.kind == ManagedResourceKind::FirewallRule {
            for dep in &active_records {
                if dep.kind == ManagedResourceKind::SshdServiceState
                    && is_being_undone(dep)
                    && !conflicts.iter().any(|c| {
                        c.resource_id == record.resource_id && c.depends_on_id == dep.resource_id
                    })
                {
                    conflicts.push(DependencyConflict {
                        resource_id: record.resource_id.clone(),
                        depends_on_id: dep.resource_id.clone(),
                        code: "firewallWithoutActiveSshd".into(),
                    });
                }
            }
        }
    }
    conflicts
}
