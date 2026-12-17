//! Unified three-mode exit & configuration recovery domain model (DF-A – DF-F).
//!
//! Covers Windows, Linux, Unknown, and a reserved macOS contract through one
//! shared schema: snapshots, resource ownership, typed Diff values, dependency
//! validation, authoritative preview plan binding, and inverse-order execution
//! outcomes. Internal `ManagedResourceRecord` data never crosses IPC directly;
//! only sanitized projections (`DeviceRecoverySummary`, `RestorePreview`,
//! `RestoreReport`) are exposed to the UI.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetPlatformKind {
    Windows,
    Linux,
    MacOsReserved,
    #[default]
    Unknown,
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

    pub fn sorted_retain_ids(&self) -> Vec<String> {
        match self {
            Self::PartialRestore {
                retain_resource_ids,
            } => {
                let mut ids = retain_resource_ids.clone();
                ids.sort();
                ids.dedup();
                ids
            }
            _ => Vec::new(),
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
    /// Target-platform-aware default recommendation for Partial Restore:
    /// delegates strictly to `platform_policy` (never hardcodes Windows
    /// OpenSSH installation defaults onto Linux or macOS targets).
    pub fn default_partial_retain_for(self, platform: TargetPlatformKind) -> bool {
        super::platform_policy::default_retain_kinds_for_platform(platform).contains(&self)
    }

    /// Strict inverse-dependency execution rank (DF-B F18 / T30):
    /// Lower ranks execute first after data-plane cutoff:
    /// - Stage 3 (RecoverUser): AI configs, templates, skills, helper files
    /// - Stage 4 (FinalizeTarget): firewall, sshd, network profile, OpenSSH install
    /// - Stage 5 (CloseControl): dedicated authorized key & known_hosts LAST so the
    ///   bounded SSH control channel needed for Stages 3–4 is never severed early!
    pub fn restore_phase_rank(self) -> u8 {
        match self {
            Self::AiToolConfig => 10,
            Self::AiToolTemplate => 15,
            Self::ProjectedSkill => 20,
            Self::HelperStaticFiles => 30,
            Self::FirewallRule => 50,
            Self::SshdServiceState => 60,
            Self::SshdStartupType => 70,
            Self::NetworkProfileCategory => 80,
            Self::OpenSshServerInstall => 90,
            Self::DedicatedAuthorizedKey => 100,
            Self::KnownHostsEntry => 110,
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

// ---------------------------------------------------------------------------
// Typed Diff DTOs & Execution Outcomes (DF-A R04 + DF-B/C R09)
// Never serialize raw config contents, secrets, credentials, or full key lines.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadReason {
    Offline,
    PermissionDenied,
    Unsupported,
    ReadFailed,
    MissingBaseline,
    CorruptState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceDisplayState {
    Running,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupDisplayType {
    Automatic,
    Manual,
    Disabled,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkDisplayCategory {
    Public,
    Private,
    DomainAuthenticated,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PackageDisplayState {
    Installed,
    NotInstalled,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FirewallDisplayProfile {
    Public,
    Private,
    Domain,
    Any,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfigDisplayState {
    Original,
    ManagedRoute,
    ExternalModified,
    Absent,
    Unknown,
}

/// Strictly allowlisted UI-safe value projection for Config Diff (R04 / F08).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DiffValue {
    Absent,
    Unknown {
        reason: ReadReason,
    },
    ServiceState {
        state: ServiceDisplayState,
    },
    StartupType {
        state: StartupDisplayType,
    },
    NetworkCategory {
        category: NetworkDisplayCategory,
    },
    PackageState {
        state: PackageDisplayState,
    },
    ManagedRule {
        present: bool,
        port: u16,
        profile: FirewallDisplayProfile,
    },
    ManagedKey {
        present: bool,
        #[serde(rename = "fingerprintHint")]
        fingerprint_hint: String,
    },
    ConfigState {
        state: ConfigDisplayState,
    },
    ManagedFiles {
        count: u32,
        state: ConfigDisplayState,
    },
    Redacted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ObservationStatus {
    LiveVerified,
    StaleCached,
    Offline,
    PermissionDenied,
    Unsupported,
    ReadFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompareState {
    AlreadyRestored,
    MatchesWritten,
    ExternalConflict,
    UnmanagedOrUnknown,
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionClass {
    LocalDirect,
    RemoteUser,
    RemoteElevated,
    TargetOneShot,
    ManualOnly,
}

/// Authoritative per-item execution outcome separate from persistent `ResourceState` (R09 / F22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionOutcome {
    VerifiedRestored,
    AlreadyRestored,
    DispatchedUnverified,
    DeliveryUnknown,
    Retained,
    ManualRequired,
    Pending,
    ConflictSkipped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryRisk {
    MayInterruptSsh,
    MayInterruptRemoteDesktop,
    RequiresAdminPrivilege,
    OfflinePending,
}

/// Projects an internal canonical value string into a strictly allowlisted `DiffValue`.
/// NEVER embeds raw file contents, key bodies, tokens, or credentials.
pub fn diff_value_from_canonical(
    kind: ManagedResourceKind,
    raw: Option<&str>,
    is_external_conflict: bool,
) -> DiffValue {
    let Some(val) = raw else {
        return DiffValue::Absent;
    };
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("absent") {
        return DiffValue::Absent;
    }
    match kind {
        ManagedResourceKind::OpenSshServerInstall => {
            let lower = trimmed.to_ascii_lowercase();
            let state = if lower.contains("notpresent")
                || lower.contains("notinstalled")
                || lower == "absent"
            {
                PackageDisplayState::NotInstalled
            } else if lower.contains("installed") || lower.contains("present") {
                PackageDisplayState::Installed
            } else {
                PackageDisplayState::Unknown
            };
            DiffValue::PackageState { state }
        }
        ManagedResourceKind::SshdServiceState => {
            let lower = trimmed.to_ascii_lowercase();
            let state = if lower.contains("running") || lower == "started" {
                ServiceDisplayState::Running
            } else if lower.contains("stopped") || lower == "stop" {
                ServiceDisplayState::Stopped
            } else {
                ServiceDisplayState::Unknown
            };
            DiffValue::ServiceState { state }
        }
        ManagedResourceKind::SshdStartupType => {
            let lower = trimmed.to_ascii_lowercase();
            let state = if lower.contains("automatic") || lower == "auto" {
                StartupDisplayType::Automatic
            } else if lower.contains("manual") {
                StartupDisplayType::Manual
            } else if lower.contains("disabled") {
                StartupDisplayType::Disabled
            } else {
                StartupDisplayType::Unknown
            };
            DiffValue::StartupType { state }
        }
        ManagedResourceKind::NetworkProfileCategory => {
            let lower = trimmed.to_ascii_lowercase();
            let category = if lower.contains("public") {
                NetworkDisplayCategory::Public
            } else if lower.contains("private") {
                NetworkDisplayCategory::Private
            } else if lower.contains("domain") {
                NetworkDisplayCategory::DomainAuthenticated
            } else {
                NetworkDisplayCategory::Unknown
            };
            DiffValue::NetworkCategory { category }
        }
        ManagedResourceKind::FirewallRule => {
            let lower = trimmed.to_ascii_lowercase();
            let present = !lower.contains("absent") && !lower.contains("removed");
            let port = extract_port_hint(&lower).unwrap_or(22);
            let profile = if lower.contains("public") {
                FirewallDisplayProfile::Public
            } else if lower.contains("private") {
                FirewallDisplayProfile::Private
            } else if lower.contains("domain") {
                FirewallDisplayProfile::Domain
            } else if lower.contains("any") {
                FirewallDisplayProfile::Any
            } else {
                FirewallDisplayProfile::Unknown
            };
            DiffValue::ManagedRule {
                present,
                port,
                profile,
            }
        }
        ManagedResourceKind::KnownHostsEntry | ManagedResourceKind::DedicatedAuthorizedKey => {
            let digest = checksum_value(trimmed);
            DiffValue::ManagedKey {
                present: true,
                fingerprint_hint: digest[..12].to_owned(),
            }
        }
        ManagedResourceKind::AiToolConfig | ManagedResourceKind::AiToolTemplate => {
            let lower = trimmed.to_ascii_lowercase();
            let state = if is_external_conflict || lower.contains("external") {
                ConfigDisplayState::ExternalModified
            } else if lower.starts_with("managedroute")
                || lower.starts_with("managed")
                || lower.contains("routespan")
            {
                ConfigDisplayState::ManagedRoute
            } else if lower.starts_with("original") || lower.starts_with("preexisting") {
                ConfigDisplayState::Original
            } else {
                ConfigDisplayState::Unknown
            };
            DiffValue::ConfigState { state }
        }
        ManagedResourceKind::ProjectedSkill | ManagedResourceKind::HelperStaticFiles => {
            let lower = trimmed.to_ascii_lowercase();
            let count = extract_file_count_hint(&lower).unwrap_or(1);
            let state = if is_external_conflict || lower.contains("external") {
                ConfigDisplayState::ExternalModified
            } else if lower.starts_with("projected")
                || lower.starts_with("managed")
                || lower.starts_with("installed")
            {
                ConfigDisplayState::ManagedRoute
            } else if lower.starts_with("original") {
                ConfigDisplayState::Original
            } else {
                ConfigDisplayState::Unknown
            };
            DiffValue::ManagedFiles { count, state }
        }
    }
}

pub fn diff_value_from_original(kind: ManagedResourceKind, original: &OriginalValue) -> DiffValue {
    match original {
        OriginalValue::Absent => DiffValue::Absent,
        OriginalValue::Unknown => DiffValue::Unknown {
            reason: ReadReason::MissingBaseline,
        },
        OriginalValue::Known(val) => diff_value_from_canonical(kind, Some(val.as_str()), false),
    }
}

fn extract_port_hint(lower: &str) -> Option<u16> {
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '=' && c != ':') {
        if let Some(rest) = token
            .strip_prefix("port=")
            .or_else(|| token.strip_prefix("port:"))
        {
            if let Ok(port) = rest.parse::<u16>() {
                if port > 0 {
                    return Some(port);
                }
            }
        }
    }
    None
}

fn extract_file_count_hint(lower: &str) -> Option<u32> {
    let parts: Vec<&str> = lower.split(':').collect();
    if parts.len() >= 2 {
        if let Ok(count) = parts[1].parse::<u32>() {
            return Some(count);
        }
    }
    None
}

/// Ensures scope strings exposed to UI never carry raw key bodies or secrets.
pub fn safe_display_scope(kind: ManagedResourceKind, scope: &str) -> String {
    let trimmed = scope.trim();
    if trimmed.is_empty() {
        return format!("{kind:?}");
    }
    // Truncate overly long or key-shaped strings safely.
    if trimmed.len() > 96
        || trimmed.contains("ssh-ed25519 ")
        || trimmed.contains("ssh-rsa ")
        || trimmed.contains("ecdsa-sha2-")
    {
        let digest = checksum_value(trimmed);
        return format!("ref:{}", &digest[..12]);
    }
    trimmed.to_owned()
}

// ---------------------------------------------------------------------------
// Internal Persistence Models (NEVER returned raw over IPC)
// ---------------------------------------------------------------------------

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
    /// Earliest proven pre-RouteSpan original baseline (preserved across retained sessions).
    pub original_value: OriginalValue,
    /// Observed value immediately before this session's mutation when distinct from earliest baseline (F03).
    #[serde(default)]
    pub session_before_value: Option<OriginalValue>,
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
    /// Protected backup digest/reference (never raw credential content).
    #[serde(default)]
    pub backup_ref: Option<String>,
    /// Unique write operation ID from `record_intent`.
    #[serde(default)]
    pub operation_id: Option<String>,
    pub updated_at: u64,
    #[serde(default)]
    pub manual_guidance: Option<String>,
}

impl ManagedResourceRecord {
    /// Static record eligibility only (does NOT guarantee live availability/privilege).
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
            default_retain_kinds: super::platform_policy::default_retain_kinds_for_platform(
                platform,
            ),
            records: Vec::new(),
            revision: 1,
            updated_at: now,
        }
    }

    /// Produces a strictly sanitized summary DTO for IPC (F08 / R04).
    /// Raw `ManagedResourceRecord` entries are NEVER serialized to the UI.
    pub fn to_summary(&self) -> DeviceRecoverySummary {
        let mut active_count = 0u32;
        let mut retained_count = 0u32;
        let mut pending_count = 0u32;
        let mut conflict_count = 0u32;
        let mut manual_count = 0u32;
        let mut has_restorable = false;
        for rec in &self.records {
            if rec.state == ResourceState::Restored {
                continue;
            }
            active_count = active_count.saturating_add(1);
            match rec.state {
                ResourceState::Retained => retained_count = retained_count.saturating_add(1),
                ResourceState::Pending | ResourceState::Prepared | ResourceState::Restoring => {
                    pending_count = pending_count.saturating_add(1)
                }
                ResourceState::Conflict => conflict_count = conflict_count.saturating_add(1),
                ResourceState::ManualOnly => manual_count = manual_count.saturating_add(1),
                ResourceState::Applied | ResourceState::Failed | ResourceState::Restored => {}
            }
            if rec.can_auto_restore() {
                has_restorable = true;
            }
        }
        DeviceRecoverySummary {
            version: self.version,
            device_id: self.device_id.clone(),
            platform: self.platform,
            default_mode: self.default_mode,
            default_retain_kinds: self.default_retain_kinds.clone(),
            revision: self.revision,
            updated_at: self.updated_at,
            active_count,
            retained_count,
            pending_count,
            conflict_count,
            manual_count,
            has_restorable,
        }
    }
}

/// Sanitized per-device recovery summary returned over IPC (no raw records).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecoverySummary {
    pub version: u32,
    pub device_id: String,
    pub platform: TargetPlatformKind,
    pub default_mode: ExitRestoreModeKind,
    pub default_retain_kinds: Vec<ManagedResourceKind>,
    pub revision: u64,
    pub updated_at: u64,
    pub active_count: u32,
    pub retained_count: u32,
    pub pending_count: u32,
    pub conflict_count: u32,
    pub manual_count: u32,
    pub has_restorable: bool,
}

// ---------------------------------------------------------------------------
// Authoritative Preview & Execution Report DTOs (Unified Live + Retained)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyConflict {
    pub resource_id: String,
    pub depends_on_id: String,
    pub code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PreviewItemAction {
    Restore,
    Retain,
    ManualOnly,
}

/// Strictly separates executable readiness from user intent (`selected_action`)
/// and live observation (`current` / `observation_status` / `compare_state`)
/// (FINAL-11 / Requirement 5): an item whose live value is unknown MUST show
/// `NeedsReadVerification` ("待读取核验"), NEVER `WillRestore` ("将恢复").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PreviewExecutableStatus {
    WillRestore,
    WillRetain,
    AlreadyRestored,
    NeedsReadVerification,
    ConflictSkipped,
    ManualOnly,
    PlatformBlocked,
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
    pub executable_status: PreviewExecutableStatus,
    #[serde(default)]
    pub non_restorable_reason: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub manual_guidance: Option<String>,
    // --- V2 Config Diff & Live Observation fields (DF-A R04) ---
    pub original: DiffValue,
    #[serde(default)]
    pub session_before: Option<DiffValue>,
    pub written: DiffValue,
    pub current: DiffValue,
    pub desired: DiffValue,
    #[serde(default)]
    pub observed_at: Option<u64>,
    pub observation_status: ObservationStatus,
    pub compare_state: CompareState,
    pub execution_class: ExecutionClass,
    #[serde(default)]
    pub risks: Vec<RecoveryRisk>,
    #[serde(default)]
    pub unmodified_preexisting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreview {
    pub plan_id: String,
    pub device_id: String,
    #[serde(default)]
    pub target_display_name: Option<String>,
    #[serde(default)]
    pub target_address: Option<String>,
    pub platform: TargetPlatformKind,
    pub generation: u64,
    pub journal_revision: u64,
    pub change_set_digest: String,
    pub mode: ExitRestoreModeKind,
    pub observed_at: u64,
    pub expires_at: u64,
    pub is_live_session: bool,
    pub target_reachable: bool,
    pub data_plane_cutoff_always: bool,
    pub items: Vec<RestorePreviewItem>,
    pub conflicts: Vec<DependencyConflict>,
    #[serde(default)]
    pub risks: Vec<RecoveryRisk>,
    pub can_execute: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreItemResult {
    pub resource_id: String,
    pub kind: ManagedResourceKind,
    pub scope: String,
    pub final_state: ResourceState,
    pub outcome: ExecutionOutcome,
    pub verified: bool,
    pub original: DiffValue,
    pub current: DiffValue,
    pub desired: DiffValue,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub manual_guidance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    #[serde(default)]
    pub plan_id: Option<String>,
    pub device_id: String,
    pub generation: u64,
    pub mode: ExitRestoreModeKind,
    pub data_plane_closed: bool,
    #[serde(default)]
    pub cleanup_incomplete: bool,
    pub halted_by_revocation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertain_inflight_ops: Vec<String>,
    pub verified_count: u32,
    pub dispatched_unverified_count: u32,
    pub delivery_unknown_count: u32,
    pub retained_count: u32,
    pub attention_count: u32,
    pub items: Vec<RestoreItemResult>,
}

impl RestoreReport {
    #[allow(dead_code)]
    pub fn has_pending_or_conflict(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(
                item.final_state,
                ResourceState::Pending | ResourceState::Conflict | ResourceState::Failed
            ) || matches!(
                item.outcome,
                ExecutionOutcome::Pending
                    | ExecutionOutcome::ConflictSkipped
                    | ExecutionOutcome::Failed
                    | ExecutionOutcome::DispatchedUnverified
                    | ExecutionOutcome::DeliveryUnknown
            )
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectWithModeRequest {
    pub confirmed: bool,
    #[serde(default)]
    pub plan_id: Option<String>,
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
    #[serde(default)]
    pub plan_id: Option<String>,
    pub expected_revision: u64,
    pub change_set_digest: String,
    pub mode: ExitRestoreMode,
}

pub fn checksum_value(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// Deterministic digest binding record set and device identity.
pub fn compute_change_set_digest(device_id: &str, records: &[ManagedResourceRecord]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"RouteSpan/restore-changeset/v2\0");
    hasher.update(device_id.as_bytes());
    hasher.update(b"\0");
    let mut sorted: Vec<&ManagedResourceRecord> = records.iter().collect();
    sorted.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));
    for record in sorted {
        hasher.update(record.resource_id.as_bytes());
        hasher.update(b"|");
        hasher.update(record.host_fingerprint.as_bytes());
        hasher.update(b"|");
        hasher.update(record.account.as_bytes());
        hasher.update(b"|");
        hasher.update(record.scope.as_bytes());
        hasher.update(b"|");
        hasher.update(record.written_checksum.as_bytes());
        hasher.update(b"|");
        hasher.update(
            format!(
                "{:?}|{:?}|{:?}\n",
                record.original_value, record.ownership, record.state
            )
            .as_bytes(),
        );
    }
    hex::encode(hasher.finalize())
}

/// Full authoritative plan digest binding identity, mode, sorted selections,
/// record digests, live observation summary, and risks (R04 §3.3 / F09 / F10).
#[allow(clippy::too_many_arguments)]
pub fn compute_plan_digest(
    device_id: &str,
    platform: TargetPlatformKind,
    generation: u64,
    journal_revision: u64,
    mode: &ExitRestoreMode,
    records: &[ManagedResourceRecord],
    items: &[RestorePreviewItem],
    risks: &[RecoveryRisk],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"RouteSpan/restore-plan/v2\0");
    hasher.update(compute_change_set_digest(device_id, records).as_bytes());
    hasher.update(
        format!(
            "\0{:?}|{generation}|{journal_revision}|{:?}|",
            platform,
            mode.kind()
        )
        .as_bytes(),
    );
    for id in mode.sorted_retain_ids() {
        hasher.update(id.as_bytes());
        hasher.update(b",");
    }
    hasher.update(b"\0");
    for item in items {
        hasher.update(
            format!(
                "{}|{:?}|{:?}|{:?}|{:?}|{:?}\n",
                item.resource_id,
                item.selected_action,
                item.executable_status,
                item.compare_state,
                item.observation_status,
                item.execution_class
            )
            .as_bytes(),
        );
    }
    hasher.update(b"\0");
    for risk in risks {
        hasher.update(format!("{risk:?},").as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Validates retention dependency constraints for Partial Restore (D-F11 / T24).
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
