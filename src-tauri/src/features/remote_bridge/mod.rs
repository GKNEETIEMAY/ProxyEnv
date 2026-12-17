#[path = "runtime/ai_migration.rs"]
mod ai_migration;
#[path = "relay/ai_policy.rs"]
mod ai_policy;
#[path = "relay/authenticated_relay.rs"]
mod authenticated_relay;
use ai_migration::compute_ai_migration_candidate;
pub use ai_migration::migrate_ai_upstream;
#[path = "runtime/capabilities.rs"]
mod capabilities;
#[path = "relay/route_state.rs"]
mod route_state;
pub use capabilities::{set_capability, CapabilityChange};
#[path = "runtime/migration.rs"]
mod migration;
use migration::compute_migration_candidate;
pub use migration::migrate_network_upstream;
#[cfg(test)]
use migration::{migrate_network_upstream_with, migrate_network_upstream_with_tx};
#[allow(dead_code)]
#[path = "relay/codex_relay.rs"]
mod codex_relay;
#[path = "configuration/config_transaction.rs"]
mod config_transaction;
#[path = "configuration/recovery/mod.rs"]
pub mod recovery;
#[cfg(test)]
use config_transaction::config_apply_locked;
use config_transaction::{config_apply_live, config_preview_live, verify_tool_for_generation};
pub use config_transaction::{config_restore, config_restore_preview};
#[path = "runtime/connections.rs"]
pub(crate) mod connections;
#[path = "ssh/credential_cache.rs"]
pub(crate) mod credential_cache;
#[path = "observability/diagnostics.rs"]
pub mod diagnostics;
#[path = "observability/events.rs"]
pub mod events;
#[path = "tooling/extension.rs"]
pub mod extension;
#[path = "observability/logging.rs"]
pub mod logging;
#[path = "observability/observations.rs"]
pub mod observations;
pub mod security;
#[path = "runtime/session_ops.rs"]
mod session_ops;
#[path = "runtime/task_scheduler.rs"]
mod task_scheduler;
use events::{Action as EventAction, Component as EventComponent, Outcome as EventOutcome};
use observations::{DiagnosticSnapshot, DiagnosticState, ErrorCategory};
#[path = "configuration/local_model.rs"]
mod local_model;
#[path = "integrations/mobaxterm.rs"]
pub(crate) mod mobaxterm;
mod models;
pub use models::{
    RemoteTarget, RemoteTargetCompatibility, RemoteTargetSource, Request, SshAuthMethod,
    SshAuthMode, SshAuthState,
};
#[path = "runtime/port_allocation.rs"]
mod port_allocation;
use port_allocation::{derived_port, first_available_port, resolve_port_pair};
#[path = "observability/projection.rs"]
mod projection;
use projection::{project_report, projected_session_command, sync_tool_states};
#[path = "tooling/cc_compatibility.rs"]
pub(crate) mod cc_compatibility;
#[path = "tooling/cc_identity.rs"]
pub(crate) mod cc_identity;
#[path = "tooling/cc_service.rs"]
mod cc_service;
#[path = "runtime/reconnect.rs"]
mod reconnect;
#[path = "configuration/settings.rs"]
pub(crate) mod settings;
#[path = "tooling/skills.rs"]
mod skills;
mod ssh;
#[path = "ssh/ssh_auth.rs"]
pub mod ssh_auth;
#[cfg(test)]
use cc_service::{cc_route_healthy, cc_route_ports};
pub use cc_service::{detect_cc, discover_cc, CcDetection, CcDetectionState};
mod target_os;
pub use target_os::{TargetPlatform, TargetPlatformProbe, WindowsBridgeView};

#[cfg(windows)]
pub fn run_windows_authority_cli(args: &[String]) -> Result<(), String> {
    target_os::windows_bridge::run_authority_cli(args)
}

#[cfg(windows)]
pub fn windows_enrollment_status(
    target_id: String,
) -> BridgeResult<target_os::windows_bridge::enrollment_manager::WindowsEnrollmentStatus> {
    let root = target_os::windows_bridge::production_data_root()?;
    let (bound, _effective) = ssh::BoundTarget::capture_with_effective(&target_id, None)?;
    let (host, account, port) = bound.endpoint_identity();
    Ok(
        target_os::windows_bridge::enrollment_manager::inspect_enrollment_status(
            &root,
            host,
            account,
            port,
            target_os::windows_bridge::unix_now(),
        ),
    )
}

#[cfg(windows)]
pub fn windows_init_client_key(
) -> BridgeResult<target_os::windows_bridge::enrollment_manager::ClientKeySummary> {
    let root = target_os::windows_bridge::production_data_root()?;
    target_os::windows_bridge::enrollment_manager::initialize_client_key(&root)
}

#[cfg(windows)]
pub fn windows_import_enrollment(
    target_id: String,
    issuer_label: String,
    expected_issuer_public_key_hex: String,
    bundle_json: String,
) -> BridgeResult<target_os::windows_bridge::enrollment_manager::ImportedEnrollmentSummary> {
    let root = target_os::windows_bridge::production_data_root()?;
    let (bound, _effective) = ssh::BoundTarget::capture_with_effective(&target_id, None)?;
    let (host, account, port) = bound.endpoint_identity();
    target_os::windows_bridge::enrollment_manager::import_owner_enrollment_bundle(
        &root,
        &issuer_label,
        &expected_issuer_public_key_hex,
        &bundle_json,
        host,
        account,
        port,
        target_os::windows_bridge::unix_now(),
    )
}

#[cfg(windows)]
pub fn windows_remove_enrollment(
    review_id: String,
) -> BridgeResult<target_os::windows_bridge::enrollment_manager::LocalRemovalOutcome> {
    let root = target_os::windows_bridge::production_data_root()?;
    target_os::windows_bridge::enrollment_manager::remove_local_enrollment(&root, &review_id)
}
#[path = "tooling/tool_adapter.rs"]
pub mod tool_adapter;
#[path = "tooling/tool_discovery.rs"]
pub mod tool_discovery;
#[path = "tooling/tool_state.rs"]
mod tool_state;
use tool_state::{
    automatic_tool_setup_allowed, discovery_context_current, invalidate_tool_discovery,
};
#[path = "integrations/tray_state.rs"]
pub(crate) mod tray_state;
#[path = "integrations/vscode.rs"]
pub(crate) mod vscode;
#[path = "integrations/vscode_network.rs"]
mod vscode_network;
#[cfg(test)]
use super::proxy::ProxyVariable;
use super::proxy::{active, plan, ProxyEndpoint, ProxyProtocol};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    net::{SocketAddr, TcpStream},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

pub type BridgeResult<T> = std::result::Result<T, String>;

pub const DEFAULT_CC_REMOTE_PORT: u16 = 15_721;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Stale,
    Unavailable,
    Error,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PostConnectStatus {
    #[default]
    Idle,
    Preparing,
    Ready,
    Partial,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuntimeState {
    #[default]
    Pending,
    Preparing,
    Launched,
    Ready,
    Warning,
}

/// Explicit host-side policy governing how RouteSpan interacts with remote
/// VS Code Server `Machine/settings.json` network settings (DF-CLOSE-07 / R-12).
///
/// - `FollowActiveProxy`: apply managed proxy isolation ONLY when General Proxy
///   is active (`proxy.is_some()`). AI-only mode (`proxy.is_none()`) NEVER
///   modifies general `http.proxy` or `terminal.integrated.env.linux`.
/// - `DirectServerNetwork`: keep the server's native direct network (never
///   write proxy settings; restore any RouteSpan-owned proxy entry).
/// - `PreserveExisting`: never overwrite pre-existing user `http.proxy` or
///   VS Code remote terminal settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VscodeNetworkPolicy {
    #[default]
    FollowActiveProxy,
    DirectServerNetwork,
    PreserveExisting,
}

pub(super) fn should_apply_vscode_network(
    policy: VscodeNetworkPolicy,
    proxy: Option<&Endpoint>,
) -> bool {
    matches!(policy, VscodeNetworkPolicy::FollowActiveProxy) && proxy.is_some()
}

fn is_default_vscode_network_policy(policy: &VscodeNetworkPolicy) -> bool {
    *policy == VscodeNetworkPolicy::FollowActiveProxy
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PhaseTiming {
    pub phase: String,
    pub duration_ms: u64,
    pub outcome: String,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub local: ProxyEndpoint,
    pub remote_port: u16,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkMigrationState {
    #[default]
    Idle,
    Switching,
    Paused,
    CleanupIncomplete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkMigrationCandidate {
    pub candidate_id: String,
    pub client_name: String,
    pub host: String,
    pub port: u16,
    pub protocol: ProxyProtocol,
    pub protocol_compatible: bool,
    pub same_client_identity: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AiMigrationState {
    #[default]
    Idle,
    Switching,
    Paused,
    CleanupIncomplete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiMigrationCandidate {
    pub instance_id: String,
    pub install_identity: String,
    pub local_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_id: Option<cc_compatibility::CcContractId>,
    pub same_install_identity: bool,
    pub compatible: bool,
    pub service_revision: u64,
    pub scan_seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingConfigRecovery {
    pub target_id: String,
    pub tool: tool_adapter::RemoteToolId,
    pub config_path: String,
    pub reason: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub reconnect_state: reconnect::State,
    pub status: Status,
    pub target: Option<RemoteTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_platform: Option<TargetPlatform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_bridge: Option<WindowsBridgeView>,
    pub proxy: Option<Endpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_migration_state: Option<NetworkMigrationState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_migration_candidate: Option<NetworkMigrationCandidate>,
    pub runtime_expected_proxy_port: Option<u16>,
    pub runtime_proxy_match: RuntimeProxyMatch,
    pub cc: Option<Endpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_route_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_migration_state: Option<AiMigrationState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_migration_candidate: Option<AiMigrationCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_config_recoveries: Option<Vec<PendingConfigRecovery>>,
    pub proxy_status: Option<Status>,
    pub cc_status: Option<Status>,
    pub active_proxy_revision: Option<u64>,
    pub environment: String,
    pub codex_configured: bool,
    pub claude_configured: bool,
    pub codex_profile_state: settings::ProfileSyncState,
    pub claude_profile_state: settings::ProfileSyncState,
    #[serde(skip)]
    pub(crate) codex_verification: tool_adapter::RemoteToolVerification,
    #[serde(skip)]
    pub(crate) claude_verification: tool_adapter::RemoteToolVerification,
    pub tools: Vec<tool_adapter::RemoteToolState>,
    pub tool_installations: Vec<tool_adapter::RemoteToolInstallation>,
    pub install_capabilities: tool_discovery::RemoteInstallCapabilities,
    pub codex_extension: Option<String>,
    pub claude_extension: Option<String>,
    pub error: Option<String>,
    pub ssh_auth: SshAuthState,
    pub post_connect_status: PostConnectStatus,
    pub session_environment_state: RuntimeState,
    pub session_environment_command: Option<String>,
    pub vscode_state: RuntimeState,
    #[serde(skip_serializing_if = "is_default_vscode_network_policy")]
    pub vscode_network_policy: VscodeNetworkPolicy,
    pub codex_state: RuntimeState,
    pub claude_state: RuntimeState,
    pub skills_state: RuntimeState,
    pub post_connect_error: Option<String>,
    pub timings: Vec<PhaseTiming>,
    pub diagnostics: DiagnosticSnapshot,
    pub security: security::SecuritySnapshot,
}
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) relay_cleanup: Option<ShutdownOutcome>,
    pub tool_installations: Vec<tool_adapter::RemoteToolInstallation>,
    pub configured: bool,
    pub reachable: bool,
    pub status: Status,
    pub protocol: Option<ProxyProtocol>,
    pub proxy_port: Option<u16>,
    pub proxy_status: Option<Status>,
    pub cc_detected: bool,
    pub cc_port: Option<u16>,
    pub cc_status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc_compatibility: Option<cc_compatibility::CcCompatibilityStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_migration_state: Option<AiMigrationState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_config_recoveries: Option<usize>,
    pub codex_configured: bool,
    pub claude_configured: bool,
    pub codex_extension: Option<String>,
    pub claude_extension: Option<String>,
    pub reconnect_state: reconnect::State,
    pub ssh_auth_method: SshAuthMethod,
    pub runtime_proxy_match: RuntimeProxyMatch,
    pub post_connect_status: PostConnectStatus,
    pub session_environment_state: RuntimeState,
    pub vscode_state: RuntimeState,
    pub codex_state: RuntimeState,
    pub claude_state: RuntimeState,
    pub skills_state: RuntimeState,
    pub post_connect_error_category: Option<ErrorCategory>,
    pub phase_timings: Vec<PhaseTiming>,
    pub diagnostics: DiagnosticSnapshot,
    pub security: security::SecuritySnapshot,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigPreview {
    pub id: String,
    pub tool: tool_adapter::RemoteToolId,
    pub path: String,
    pub before: String,
    pub after: String,
    pub version: String,
    pub launch: String,
    pub alias: String,
    pub restore: bool,
    pub existing_config: bool,
    pub route_update: bool,
    pub permission_hardening: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolVerificationResult {
    pub tool: tool_adapter::RemoteToolId,
    pub verification: tool_adapter::RemoteToolVerification,
}
struct Pending {
    preview: ConfigPreview,
    hash: String,
    target_id: String,
    port: u16,
    backup_hash: Option<String>,
    target_fingerprint: String,
    local_profile: Option<LocalToolProfile>,
    connection_generation: u64,
    ai_route_generation: u64,
    session_token_fingerprint: Option<String>,
}

#[derive(Clone)]
enum LocalToolProfile {
    Codex(local_model::LocalCodexProfile),
    Claude(local_model::LocalClaudeProfile),
}

impl LocalToolProfile {
    fn routes_to(&self, port: u16) -> bool {
        match self {
            Self::Codex(profile) => profile.route_port == Some(port),
            Self::Claude(profile) => profile.route_port == Some(port),
        }
    }
    fn can_replace(&self, cached: Option<&Self>) -> bool {
        // Missing Claude settings are valid on first setup, not while CC Switch
        // is replacing an existing file. Keep the last known good remote profile.
        match (self, cached) {
            (Self::Claude(next), Some(Self::Claude(previous))) => next.can_replace(previous),
            _ => true,
        }
    }
    fn inspect(tool: tool_adapter::RemoteToolId) -> Result<Self, local_model::ProfileError> {
        match tool {
            tool_adapter::RemoteToolId::Codex => {
                local_model::inspect_codex_profile().map(Self::Codex)
            }
            tool_adapter::RemoteToolId::Claude => {
                local_model::inspect_claude_profile().map(Self::Claude)
            }
        }
    }

    fn hash(&self) -> &str {
        match self {
            Self::Codex(profile) => &profile.hash,
            Self::Claude(profile) => &profile.hash,
        }
    }

    fn model(&self) -> Option<&str> {
        match self {
            Self::Codex(profile) => Some(&profile.model),
            Self::Claude(profile) => profile.model.as_deref(),
        }
    }

    fn stamp_changed(&self) -> Result<bool, local_model::ProfileError> {
        match self {
            Self::Codex(profile) => local_model::profile_stamp_changed(profile),
            Self::Claude(profile) => local_model::claude_profile_stamp_changed(profile),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortAllocation {
    pub proxy_port: u16,
    pub cc_port: u16,
    pub runtime_expected_proxy_port: Option<u16>,
    pub runtime_port_conflict: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuntimeProxyMatch {
    #[default]
    Unknown,
    Matched,
    Mismatch,
    NotSet,
    Disabled,
    InvalidSettings,
    ReadFailed,
    UnsupportedProxy,
    NotCompared,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteInternetState {
    Reachable,
    Unreachable,
    Unknown,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteNetworkObservation {
    pub server_internet: RemoteInternetState,
}
struct Store {
    events: events::EventStore,
    last_request: Option<Request>,
    reconnect: Option<reconnect::Retry>,
    connection_generation: u64,
    interactive_connect: Option<String>,
    environment_write: Option<String>,
    summary: Summary,
    child: Option<Box<dyn ssh::ManagedSsh>>,
    #[cfg(windows)]
    windows_session: Option<target_os::windows_bridge::transport::WindowsSessionOwner>,
    connect_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    additional_tunnels: Vec<Box<dyn ssh::ManagedSsh>>,
    paused_proxy: Option<Endpoint>,
    bound_proxy_client_identity: Option<String>,
    migration_in_flight: Option<u64>,
    next_migration_ticket: u64,
    network_migration_state: NetworkMigrationState,
    paused_cc: Option<Endpoint>,
    bound_cc_instance: Option<cc_service::CcBoundInstance>,
    ai_migration_in_flight: Option<u64>,
    next_ai_migration_ticket: u64,
    ai_migration_state: AiMigrationState,
    paused_tools: Vec<tool_adapter::RemoteToolId>,
    capability_vscode_managed: bool,
    vscode_bootstrap_pending: bool,
    vscode_network_policy: VscodeNetworkPolicy,
    last_tool_discovery_cache: Option<(
        String,
        String,
        u64,
        Instant,
        tool_discovery::RemoteToolDiscoverySnapshot,
    )>,
    proxy_relay: Option<authenticated_relay::AuthenticatedRelay>,
    ai_relay: Option<authenticated_relay::AuthenticatedRelay>,
    retiring_relays: Vec<authenticated_relay::AuthenticatedRelay>,
    pending: Option<Pending>,
    pending_config_recoveries: Vec<PendingConfigRecovery>,
    extension_pending: Option<extension::Pending>,
    cc_detected: bool,
    cc_service: cc_service::CcServiceTracker,
    reachable: bool,
    target_fingerprint: Option<String>,
    tool_discovery_fingerprint: Option<String>,
    tool_discovery_ticket: u64,
    // Explicit per-tool OFF survives discovery and transport recovery in this bridge.
    disabled_tools: Vec<tool_adapter::RemoteToolId>,
    proxy_status: Status,
    cc_status: Status,
    ssh_auth: SshAuthState,
    follow_local_codex_profile: bool,
    local_codex_profile: Option<local_model::LocalCodexProfile>,
    local_claude_profile: Option<local_model::LocalClaudeProfile>,
    profile_syncing: Option<ProfileSyncTask>,
    profile_sync_ticket: u64,
    connect_started_at: Option<Instant>,
    capability_in_flight: bool,
    recovery_in_flight: bool,
    active_restore_plans: std::collections::HashMap<String, recovery::CachedRestorePlan>,
    session_observations: recovery::observation_cache::SessionObservationCache,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            events: events::EventStore::default(),
            last_request: None,
            reconnect: None,
            connection_generation: 0,
            interactive_connect: None,
            environment_write: None,
            summary: Summary::default(),
            child: None,
            #[cfg(windows)]
            windows_session: None,
            connect_cancel: None,
            additional_tunnels: Vec::new(),
            paused_proxy: None,
            bound_proxy_client_identity: None,
            migration_in_flight: None,
            next_migration_ticket: 0,
            network_migration_state: NetworkMigrationState::Idle,
            paused_cc: None,
            bound_cc_instance: None,
            ai_migration_in_flight: None,
            next_ai_migration_ticket: 0,
            ai_migration_state: AiMigrationState::Idle,
            paused_tools: Vec::new(),
            capability_vscode_managed: false,
            vscode_bootstrap_pending: false,
            vscode_network_policy: VscodeNetworkPolicy::FollowActiveProxy,
            last_tool_discovery_cache: None,
            proxy_relay: None,
            ai_relay: None,
            retiring_relays: Vec::new(),
            pending: None,
            pending_config_recoveries: Vec::new(),
            extension_pending: None,
            cc_detected: false,
            cc_service: cc_service::CcServiceTracker::default(),
            reachable: false,
            target_fingerprint: None,
            tool_discovery_fingerprint: None,
            tool_discovery_ticket: 0,
            disabled_tools: Vec::new(),
            proxy_status: Status::Disconnected,
            cc_status: Status::Disconnected,
            ssh_auth: SshAuthState::default(),
            follow_local_codex_profile: true,
            local_codex_profile: None,
            local_claude_profile: None,
            profile_syncing: None,
            profile_sync_ticket: 0,
            connect_started_at: None,
            capability_in_flight: false,
            recovery_in_flight: false,
            active_restore_plans: std::collections::HashMap::new(),
            session_observations: recovery::observation_cache::SessionObservationCache::default(),
        }
    }
}

impl Store {
    fn windows_authorization_active(&self) -> bool {
        #[cfg(windows)]
        {
            self.windows_session.as_ref().is_none_or(|o| o.is_active())
        }
        #[cfg(not(windows))]
        {
            true
        }
    }
    pub(super) fn has_windows_session(&self) -> bool {
        #[cfg(windows)]
        {
            self.windows_session.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
    pub(super) fn has_windows_ai_lane(&self) -> bool {
        #[cfg(windows)]
        {
            self.windows_session
                .as_ref()
                .is_some_and(|session| session.has_ai_lane())
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
    pub(super) fn resolved_target_platform(&self) -> recovery::TargetPlatformKind {
        #[cfg(windows)]
        if self.windows_session.is_some() {
            return recovery::TargetPlatformKind::Windows;
        }
        if self.child.is_some() {
            return recovery::TargetPlatformKind::Linux;
        }
        recovery::platform_kind_from_target(self.summary.target_platform)
    }
    pub(super) fn has_active_transport(&self) -> bool {
        self.child.is_some() || self.has_windows_session()
    }
}
// Every Store access uses this guard, including monitor/reconnect try_lock paths.
// Publish read models on release, never while a mutation is incomplete.
#[derive(Default)]
struct StateStore {
    inner: Mutex<Store>,
    ops: session_ops::SessionOperationRegistry,
    scheduler: task_scheduler::TaskScheduler,
    tray: tray_state::Cache,
    report: Mutex<Report>,
    summary_cache: Mutex<Summary>,
}
struct StoreGuard<'a> {
    inner: std::sync::MutexGuard<'a, Store>,
    tray: &'a tray_state::Cache,
    report: &'a Mutex<Report>,
    summary_cache: &'a Mutex<Summary>,
}
impl StateStore {
    fn lock(&self) -> BridgeResult<StoreGuard<'_>> {
        self.inner
            .lock()
            .map(|inner| StoreGuard {
                inner,
                tray: &self.tray,
                report: &self.report,
                summary_cache: &self.summary_cache,
            })
            .map_err(|_| "stateUnavailable".into())
    }
    fn try_lock(&self) -> BridgeResult<StoreGuard<'_>> {
        self.inner
            .try_lock()
            .map(|inner| StoreGuard {
                inner,
                tray: &self.tray,
                report: &self.report,
                summary_cache: &self.summary_cache,
            })
            .map_err(|_| "stateUnavailable".into())
    }
    fn report(&self) -> Report {
        self.report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn cached_summary(&self) -> Summary {
        self.summary_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn retire_for_shutdown(&self) -> Store {
        let mut state = StoreGuard {
            inner: self.inner.lock().unwrap_or_else(|e| e.into_inner()),
            tray: &self.tray,
            report: &self.report,
            summary_cache: &self.summary_cache,
        };
        let old_generation = state.connection_generation;
        self.ops.freeze_generation(old_generation);
        self.ops.freeze_all();
        self.scheduler.clear_rate_limits();
        state.session_observations.clear();
        if let Some(retry) = state.reconnect.as_mut() {
            retry.cancel_in_flight();
        }
        if let Some(cancel) = state.connect_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        let terminal = Store {
            connection_generation: old_generation.wrapping_add(1),
            ..Store::default()
        };
        // The guard publishes the terminal state before the caller drops the resources.
        std::mem::replace(&mut *state, terminal)
    }
}
impl std::ops::Deref for StoreGuard<'_> {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.inner
    }
}
impl std::ops::DerefMut for StoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut Store {
        &mut self.inner
    }
}
impl Drop for StoreGuard<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            // Cache only the existing allowlisted projection, never the private Store.
            let report = project_report(&self.inner);
            *self.report.lock().unwrap_or_else(|e| e.into_inner()) = report;
            let cached_summary = exposed_state_summary_in_memory(&self.inner);
            *self.summary_cache.lock().unwrap_or_else(|e| e.into_inner()) = cached_summary;
            self.tray.publish(&self.inner);
        }
    }
}
static STORE: OnceLock<StateStore> = OnceLock::new();
static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn is_stopping() -> bool {
    STOPPING.load(std::sync::atomic::Ordering::SeqCst)
}
fn store() -> &'static StateStore {
    STORE.get_or_init(StateStore::default)
}
fn lock() -> BridgeResult<StoreGuard<'static>> {
    store().lock()
}
fn acquire_active_write_permit_locked(
    state: &Store,
    kind: session_ops::SessionOpKind,
) -> BridgeResult<session_ops::SessionWritePermit> {
    if is_stopping() {
        return Err("bridgeUnavailable".into());
    }
    if state.recovery_in_flight {
        return Err("restoreInProgress".into());
    }
    if !state.has_active_transport() {
        return Err("bridgeUnavailable".into());
    }
    if !state.windows_authorization_active() {
        return Err("windowsForwardPolicyDenied".into());
    }
    let target = state.summary.target.as_ref().ok_or("bridgeUnavailable")?;
    let host_fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
    store()
        .ops
        .try_acquire_write_permit(session_ops::WritePermitBinding {
            device_id: target.id.clone(),
            account: target.user.clone().unwrap_or_default(),
            host_fingerprint,
            generation: state.connection_generation,
            kind,
        })
}
pub(crate) fn update_activity() -> BridgeResult<crate::desktop::updates::Activity> {
    let mut state = store().try_lock().map_err(|_| "updateBusy")?;
    if ssh_auth::update_busy()?
        || state.recovery_in_flight
        || state.capability_in_flight
        || state.profile_syncing.is_some()
        || state.summary.post_connect_status == PostConnectStatus::Preparing
        || state.summary.status == Status::Connecting
        || state.connect_cancel.is_some()
        || state.migration_in_flight.is_some()
        || state.ai_migration_in_flight.is_some()
        || state.pending.is_some()
        || state.reconnect.is_some()
    {
        return Err("updateBusy".into());
    }
    #[cfg(windows)]
    if let Some(session) = state.windows_session.as_mut() {
        let running = session.is_active();
        if !running {
            return Err("updateStateChanged".into());
        }
        return Ok(crate::desktop::updates::Activity {
            generation: state.connection_generation,
            connected: true,
        });
    }
    let connected = match state.child.as_mut() {
        Some(child) => child.is_running().map_err(|_| "stateUnavailable")?,
        None => false,
    };
    if state.child.is_some() && !connected {
        return Err("updateStateChanged".into());
    }
    Ok(crate::desktop::updates::Activity {
        generation: state.connection_generation,
        connected,
    })
}
fn listening(endpoint: &ProxyEndpoint) -> bool {
    endpoint.host.parse().ok().is_some_and(|ip| {
        TcpStream::connect_timeout(
            &SocketAddr::new(ip, endpoint.port),
            Duration::from_millis(350),
        )
        .is_ok()
    })
}
fn port(value: u16) -> BridgeResult<()> {
    if value >= 1024 {
        Ok(())
    } else {
        Err("invalidPort".into())
    }
}
#[cfg(test)]
fn remote_environment(endpoint: &Endpoint) -> BridgeResult<String> {
    let remote = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: endpoint.remote_port,
        protocol: endpoint.local.protocol,
    };
    let mut lines = vec!["unset HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY".to_owned()];
    lines.extend(
        plan::build_proxy_environment_plan(
            &remote,
            &[
                ProxyVariable::Http,
                ProxyVariable::Https,
                ProxyVariable::All,
            ],
        )
        .map_err(|_| "proxyUnavailable")?
        .variables
        .into_iter()
        .filter_map(|entry| {
            entry.value.map(|value| {
                // Share the existing protocol/variable mapping; remote SOCKS DNS
                // must also travel through the tunnel, as specified for the bridge.
                format!(
                    "export {}={}",
                    entry.name.to_uppercase(),
                    value.replacen("socks5://", "socks5h://", 1)
                )
            })
        })
        .collect::<Vec<_>>(),
    );
    lines.push("export NO_PROXY=localhost,127.0.0.1,::1".to_owned());
    Ok(lines.join("\n"))
}
fn store_uses_local_proxy(state: &Store) -> bool {
    state.summary.proxy.is_some()
        || state.paused_proxy.is_some()
        || state.interactive_connect.is_some()
        || state.connect_cancel.is_some()
        || state.migration_in_flight.is_some()
        || state.summary.status == Status::Connecting
        || (state
            .last_request
            .as_ref()
            .is_some_and(|request| request.proxy_port.is_some())
            && (state.has_active_transport()
                || state.reconnect.is_some()
                || state.connect_started_at.is_some()))
}

pub fn has_active_proxy_bridge() -> bool {
    let Some(store) = STORE.get() else {
        return false;
    };
    match store.try_lock() {
        Ok(state) => store_uses_local_proxy(&state),
        // Lock is contended by an in-flight bridge mutation (connect, reconnect,
        // capability change, or refresh). Fail conservatively so local proxy
        // auto-reselection never switches clients underneath an active operation.
        Err(_) => true,
    }
}

pub(super) fn verify_bound_proxy_observation(
    obs: &active::ProxyObservation,
    expected_revision: u64,
    bound_endpoint: Option<&ProxyEndpoint>,
    bound_identity: Option<&str>,
) -> BridgeResult<()> {
    if !obs.is_current() {
        return Err("proxyUnavailable".into());
    }
    let context = &obs.context;
    if !context.available || context.revision != expected_revision {
        return Err("activeChanged".into());
    }
    let candidate = context.available_candidate().ok_or("proxyUnavailable")?;
    if let Some(expected_endpoint) = bound_endpoint {
        let current_endpoint = plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
            .map_err(|_| "proxyUnavailable")?;
        if &current_endpoint != expected_endpoint {
            return Err("activeChanged".into());
        }
    }
    let current_identity = candidate
        .client_identity
        .as_deref()
        .filter(|id| !id.is_empty());
    if let Some(expected_identity) = bound_identity.filter(|id| !id.is_empty()) {
        if current_identity != Some(expected_identity) {
            return Err("activeChanged".into());
        }
    } else if current_identity.is_some() {
        // An initially unattributed proxy cannot silently morph into an attributed
        // client identity without explicit user selection.
        return Err("activeChanged".into());
    }
    Ok(())
}

pub(super) fn verify_bound_proxy_context(
    expected_revision: u64,
    bound_endpoint: Option<&ProxyEndpoint>,
    bound_identity: Option<&str>,
) -> BridgeResult<()> {
    let obs = active::observation().map_err(|_| "activeChanged")?;
    verify_bound_proxy_observation(&obs, expected_revision, bound_endpoint, bound_identity)
}

fn reconcile_proxy_relay_state(
    state: &mut Store,
    current: Option<&active::ProxyObservation>,
    proxy_available: bool,
) {
    let current_ctx = current
        .filter(|obs| obs.is_current())
        .map(|obs| &obs.context);
    if state.migration_in_flight.is_none() {
        if let (Some(bound), Some(bound_identity), Some(ctx)) = (
            state.summary.proxy.as_ref(),
            state
                .bound_proxy_client_identity
                .as_deref()
                .filter(|id| !id.is_empty()),
            current_ctx,
        ) {
            let same_authorized_upstream = ctx.available
                && ctx.candidate.as_ref().is_some_and(|candidate| {
                    active::endpoint(candidate) == bound.local
                        && candidate.client_identity.as_deref() == Some(bound_identity)
                });
            if proxy_available
                && state.paused_proxy.is_none()
                && same_authorized_upstream
                && state.summary.active_proxy_revision != Some(ctx.revision)
            {
                state.summary.active_proxy_revision = Some(ctx.revision);
                if let Some(request) = state.last_request.as_mut() {
                    request.expected_revision = ctx.revision;
                }
            }
        }
    }

    state.proxy_status = observed_status(&state.summary, current_ctx, proxy_available);
    state.summary.route_generation = state
        .proxy_relay
        .as_ref()
        .map(authenticated_relay::AuthenticatedRelay::route_generation);
    state.summary.network_migration_candidate = match (state.summary.proxy.as_ref(), current_ctx) {
        (Some(bound), Some(ctx)) => {
            compute_migration_candidate(bound, state.bound_proxy_client_identity.as_deref(), ctx)
        }
        _ => None,
    };

    if state.migration_in_flight.is_some() {
        state.summary.network_migration_state = Some(NetworkMigrationState::Switching);
    } else if state.summary.proxy.is_some() {
        // C-F07: Relay's authoritative RelayGateState is the single source of truth;
        // refresh() must NEVER reopen CleanupIncomplete, Migrating, VerificationPending,
        // or Revoked. Only when entries have genuinely drained may CleanupIncomplete
        // transition back to Paused for fresh proxy re-verification.
        if let Some(relay) = state.proxy_relay.as_ref() {
            let mut gate = relay.gate_state();
            if gate.is_cleanup_incomplete() && relay.recheck_cleanup_drained() {
                gate = relay.gate_state();
            }
            if gate.is_cleanup_incomplete() {
                state.network_migration_state = NetworkMigrationState::CleanupIncomplete;
                state.summary.network_migration_state =
                    Some(NetworkMigrationState::CleanupIncomplete);
                state.proxy_status = Status::Unavailable;
                return;
            }
            if matches!(
                gate,
                authenticated_relay::RelayGateState::Migrating { .. }
                    | authenticated_relay::RelayGateState::VerificationPending
                    | authenticated_relay::RelayGateState::Revoked
            ) {
                state.network_migration_state = NetworkMigrationState::Paused;
                state.summary.network_migration_state = Some(NetworkMigrationState::Paused);
                state.proxy_status = Status::Unavailable;
                return;
            }
        } else if state.network_migration_state == NetworkMigrationState::CleanupIncomplete {
            state.summary.network_migration_state = Some(NetworkMigrationState::CleanupIncomplete);
            state.proxy_status = Status::Unavailable;
            return;
        }
        let lane_active = state.proxy_status == Status::Connected && state.paused_proxy.is_none();
        state.network_migration_state = if lane_active {
            NetworkMigrationState::Idle
        } else {
            NetworkMigrationState::Paused
        };
        state.summary.network_migration_state = Some(state.network_migration_state);
        if let Some(relay) = state.proxy_relay.as_ref() {
            relay.set_enabled(lane_active);
        }
    } else {
        state.network_migration_state = NetworkMigrationState::Idle;
        state.summary.network_migration_state = None;
    }
}

fn reconcile_ai_relay_state(state: &mut Store, cc_available: bool) {
    state.summary.ai_route_generation = state
        .ai_relay
        .as_ref()
        .map(authenticated_relay::AuthenticatedRelay::route_generation);
    state.summary.ai_migration_candidate = state.summary.cc.as_ref().and_then(|bound| {
        compute_ai_migration_candidate(
            bound,
            state.bound_cc_instance.as_ref(),
            state.cc_service.current_observation(),
            state
                .cc_service
                .current_observation()
                .map_or(0, |_| state.cc_service.published_ticket()),
            state.cc_service.published_ticket(),
        )
    });

    if state.ai_migration_in_flight.is_some() {
        state.ai_migration_state = AiMigrationState::Switching;
        state.summary.ai_migration_state = Some(AiMigrationState::Switching);
        return;
    }

    if state.summary.cc.is_some() {
        if let Some(relay) = state.ai_relay.as_ref() {
            let mut gate = relay.gate_state();
            if gate.is_cleanup_incomplete() && relay.recheck_cleanup_drained() {
                gate = relay.gate_state();
            }
            if gate.is_cleanup_incomplete() {
                state.ai_migration_state = AiMigrationState::CleanupIncomplete;
                state.summary.ai_migration_state = Some(AiMigrationState::CleanupIncomplete);
                state.cc_status = Status::Unavailable;
                return;
            }
            if matches!(
                gate,
                authenticated_relay::RelayGateState::Migrating { .. }
                    | authenticated_relay::RelayGateState::VerificationPending
                    | authenticated_relay::RelayGateState::Revoked
            ) {
                state.ai_migration_state = AiMigrationState::Paused;
                state.summary.ai_migration_state = Some(AiMigrationState::Paused);
                state.cc_status = Status::Unavailable;
                return;
            }
            if gate == authenticated_relay::RelayGateState::Paused {
                state.ai_migration_state = AiMigrationState::Paused;
                state.summary.ai_migration_state = Some(AiMigrationState::Paused);
                state.cc_status = Status::Unavailable;
                return;
            }
        }
        let lane_active = cc_available && state.paused_cc.is_none();
        state.cc_status = if lane_active {
            Status::Connected
        } else {
            Status::Unavailable
        };
        state.ai_migration_state = if lane_active {
            AiMigrationState::Idle
        } else {
            AiMigrationState::Paused
        };
        state.summary.ai_migration_state = Some(state.ai_migration_state);
        if !lane_active {
            if let Some(relay) = state.ai_relay.as_ref() {
                relay.set_enabled(false);
            }
        }
    } else {
        state.ai_migration_state = AiMigrationState::Idle;
        state.summary.ai_migration_state = None;
        state.cc_status = Status::Disconnected;
    }
}

fn observed_status(
    summary: &Summary,
    current: Option<&active::ActiveProxyContext>,
    endpoints_available: bool,
) -> Status {
    if summary.proxy.is_some() && current.is_none_or(|c| !c.available) {
        Status::Unavailable
    } else if summary.proxy.is_some()
        && current.map(|c| c.revision) != summary.active_proxy_revision
    {
        Status::Stale
    } else if !endpoints_available {
        Status::Unavailable
    } else {
        Status::Connected
    }
}
fn refresh(state: &mut Store) {
    let _ = reap_retiring_relays(state, Instant::now());
    let additional_failed = state
        .additional_tunnels
        .iter_mut()
        .any(|child| !matches!(child.is_running(), Ok(true)));
    if let Some(child) = state.child.as_mut() {
        if additional_failed || !matches!(child.is_running(), Ok(true)) {
            state.additional_tunnels.clear();
            state.child = None;
            if state.last_request.is_some() {
                state.reconnect = Some(reconnect::Retry::new());
                state.summary.reconnect_state = reconnect::State::Waiting;
                state.summary.status = Status::Connecting;
            } else {
                state.environment_write = None;
                let _ = close_bridge_relays(
                    state,
                    Instant::now() + authenticated_relay::SHUTDOWN_BUDGET,
                );
                state.summary.status = Status::Disconnected;
            }
            state.ssh_auth.authenticated = false;
            state.summary.ssh_auth = state.ssh_auth;
            state.proxy_status = Status::Disconnected;
            state.cc_status = Status::Disconnected;
            state.summary.proxy_status = state.summary.proxy.as_ref().map(|_| Status::Disconnected);
            state.summary.cc_status = state.summary.cc.as_ref().map(|_| Status::Disconnected);
            invalidate_tool_verification(&mut state.summary);
            state.summary.diagnostics.general_proxy_egress.reset();
            state.summary.diagnostics.server_direct.reset();
            state.summary.diagnostics.server_internet = None;
            state.events.push(
                EventComponent::Ssh,
                EventAction::TransportLost,
                EventOutcome::Warning,
                Some(ErrorCategory::Ssh),
                None,
            );
            state.reachable = false;
            state.pending = None;
            state.extension_pending = None;
            state.local_codex_profile = None;
            state.local_claude_profile = None;
            state.summary.claude_profile_state = settings::ProfileSyncState::NotStarted;
            state.summary.codex_profile_state = settings::ProfileSyncState::NotStarted;
            state.profile_syncing = None;
            return;
        }
        let current_obs = active::observation().ok();
        let proxy_available = state
            .summary
            .proxy
            .as_ref()
            .is_none_or(|e| listening(&e.local))
            && state.summary.proxy.as_ref().is_none_or(|_| {
                state
                    .proxy_relay
                    .as_ref()
                    .is_some_and(|relay| relay.is_running())
            });
        let cc_available = state
            .summary
            .cc
            .as_ref()
            .is_none_or(|e| listening(&e.local))
            && state.summary.cc.as_ref().is_none_or(|_| {
                state
                    .ai_relay
                    .as_ref()
                    .is_some_and(|relay| relay.is_running())
            });
        reconcile_proxy_relay_state(state, current_obs.as_ref(), proxy_available);
        reconcile_ai_relay_state(state, cc_available);
        state.summary.proxy_status = state.summary.proxy.as_ref().map(|_| state.proxy_status);
        state.summary.cc_status = state.summary.cc.as_ref().map(|_| state.cc_status);
        if let Some(target) = state.summary.target.as_ref() {
            state.summary.runtime_expected_proxy_port = runtime_expected_port(
                target,
                state.summary.proxy.as_ref().map(|e| e.local.protocol),
            );
            state.summary.runtime_proxy_match = runtime_proxy_match(
                state.summary.runtime_expected_proxy_port,
                state
                    .summary
                    .proxy
                    .as_ref()
                    .map(|endpoint| endpoint.remote_port),
            );
        }
        let endpoints_available = proxy_available && cc_available;
        let current_ctx = current_obs
            .as_ref()
            .filter(|obs| obs.is_current())
            .map(|obs| &obs.context);
        state.summary.status = observed_status(&state.summary, current_ctx, endpoints_available);
        // A stale general proxy must not invalidate an independent AI route.
        if state.summary.proxy_status != Some(Status::Connected) {
            state.summary.diagnostics.general_proxy_egress.reset();
        }
        if state.summary.cc_status != Some(Status::Connected) {
            invalidate_tool_verification(&mut state.summary);
        }
        observe_user_proxy_setting(&mut state.summary);
    }
    #[cfg(windows)]
    if state.windows_session.is_some() {
        // DF-CLOSE-06 / R-11: AI-only Windows sessions MUST have zero runtime
        // dependency on ActiveProxyStore, and Network-only MUST have zero
        // dependency on CC Switch.
        let has_proxy_cap = state.summary.proxy.is_some();
        let has_cc_cap = state.summary.cc.is_some();
        let current_obs = if has_proxy_cap {
            active::observation().ok()
        } else {
            None
        };
        let current_ctx = current_obs
            .as_ref()
            .filter(|obs| obs.is_current())
            .map(|obs| &obs.context);
        let bound_proxy_ok = state.summary.proxy.as_ref().is_none_or(|bound| {
            listening(&bound.local)
                && current_ctx.is_some_and(|ctx| {
                    ctx.available
                        && ctx.revision == state.summary.active_proxy_revision.unwrap_or(u64::MAX)
                        && ctx.candidate.as_ref().is_some_and(|candidate| {
                            active::endpoint(candidate) == bound.local
                                && state
                                    .bound_proxy_client_identity
                                    .as_deref()
                                    .filter(|id| !id.is_empty())
                                    .is_none_or(|expected| {
                                        candidate.client_identity.as_deref() == Some(expected)
                                    })
                        })
                })
        });
        let bound_cc_ok = state
            .summary
            .cc
            .as_ref()
            .is_none_or(|bound| listening(&bound.local));
        let migration_active = state.migration_in_flight.is_some();
        let ai_migration_active = state.ai_migration_in_flight.is_some();
        let (session_running, relay_gate, ai_gate) =
            if let Some(session) = state.windows_session.as_mut() {
                let mut gate = session.relay_gate_state();
                if has_proxy_cap && !migration_active && session.has_network_lane() {
                    if gate.is_cleanup_incomplete() && session.recheck_relay_cleanup_drained() {
                        gate = session.relay_gate_state();
                    }
                    // C-F07: Windows refresh() shares the exact same RelayGateState
                    // gate as Linux and NEVER reopens CleanupIncomplete, Migrating,
                    // VerificationPending, or Revoked.
                    if matches!(
                        gate,
                        authenticated_relay::RelayGateState::Active
                            | authenticated_relay::RelayGateState::Paused
                    ) {
                        session.set_relay_enabled(bound_proxy_ok);
                        gate = session.relay_gate_state();
                    }
                }
                let mut ai_g = session.ai_relay_gate_state();
                if has_cc_cap && !ai_migration_active && session.has_ai_lane() {
                    if ai_g.is_cleanup_incomplete() && session.recheck_ai_relay_cleanup_drained() {
                        ai_g = session.ai_relay_gate_state();
                    }
                    if matches!(
                        ai_g,
                        authenticated_relay::RelayGateState::Active
                            | authenticated_relay::RelayGateState::Paused
                    ) {
                        let _ = session.set_ai_lane_enabled(bound_cc_ok);
                        ai_g = session.ai_relay_gate_state();
                    }
                }
                let alive = session.poll_health();
                (alive, gate, ai_g)
            } else {
                (
                    false,
                    authenticated_relay::RelayGateState::Revoked,
                    authenticated_relay::RelayGateState::Revoked,
                )
            };
        if !session_running {
            let mut retired = state.windows_session.take().unwrap();
            let reason = retired
                .invalidated_reason()
                .unwrap_or(target_os::windows_bridge::safety::runtime::local::End::ProcessExited);
            let (report, leftover_relay) = retired.close(
                reason,
                Instant::now() + target_os::windows_bridge::transport::NORMAL_CLOSE_BUDGET,
            );
            if let Some(relay) = leftover_relay {
                state.retiring_relays.push(relay);
            }
            let view = retired.view();
            state.summary.windows_bridge = Some(view);
            state.summary.status = match reason {
                target_os::windows_bridge::safety::runtime::local::End::Revoked
                | target_os::windows_bridge::safety::runtime::local::End::Expired => {
                    Status::Unavailable
                }
                _ => Status::Error,
            };
            state.summary.error = Some(
                if !report.is_complete() {
                    "windowsCleanupIncomplete"
                } else {
                    match reason {
                        target_os::windows_bridge::safety::runtime::local::End::Revoked => {
                            "windowsAuthRevoked"
                        }
                        target_os::windows_bridge::safety::runtime::local::End::Expired => {
                            "windowsAuthExpired"
                        }
                        _ => "windowsTransportLost",
                    }
                }
                .into(),
            );
            state.proxy_status = Status::Disconnected;
            state.cc_status = Status::Disconnected;
            state.summary.proxy_status = state.summary.proxy.as_ref().map(|_| Status::Disconnected);
            state.summary.cc_status = state.summary.cc.as_ref().map(|_| Status::Disconnected);
            state.reachable = false;
            state.events.push(
                EventComponent::Ssh,
                EventAction::TransportLost,
                EventOutcome::Warning,
                state.summary.error.as_deref().map(ErrorCategory::from_code),
                None,
            );
        } else if let Some(session) = state.windows_session.as_ref() {
            let has_net_lane = session.has_network_lane();
            let has_ai_lane = session.has_ai_lane();
            state.summary.windows_bridge = Some(session.view());
            state.summary.route_generation =
                has_net_lane.then(|| session.current_route_generation());
            state.summary.ai_route_generation = session.ai_route_generation();

            // Project Network lane state independently.
            state.summary.network_migration_candidate =
                match (state.summary.proxy.as_ref(), current_ctx) {
                    (Some(bound), Some(ctx)) if has_net_lane => compute_migration_candidate(
                        bound,
                        state.bound_proxy_client_identity.as_deref(),
                        ctx,
                    ),
                    _ => None,
                };
            let cleanup_incomplete =
                has_proxy_cap && has_net_lane && relay_gate.is_cleanup_incomplete();
            let effective_proxy_ok =
                has_proxy_cap && has_net_lane && bound_proxy_ok && relay_gate.allows_traffic();
            if has_proxy_cap {
                state.proxy_status = if effective_proxy_ok {
                    Status::Connected
                } else if cleanup_incomplete || !has_net_lane {
                    Status::Unavailable
                } else {
                    observed_status(&state.summary, current_ctx, false)
                };
                if migration_active {
                    state.summary.network_migration_state = Some(NetworkMigrationState::Switching);
                } else if cleanup_incomplete {
                    state.network_migration_state = NetworkMigrationState::CleanupIncomplete;
                    state.summary.network_migration_state =
                        Some(NetworkMigrationState::CleanupIncomplete);
                } else {
                    state.network_migration_state = if effective_proxy_ok {
                        NetworkMigrationState::Idle
                    } else {
                        NetworkMigrationState::Paused
                    };
                    state.summary.network_migration_state = Some(state.network_migration_state);
                }
            } else {
                state.proxy_status = Status::Disconnected;
                state.network_migration_state = NetworkMigrationState::Idle;
                state.summary.network_migration_state = None;
            }
            state.summary.proxy_status = state.summary.proxy.as_ref().map(|_| state.proxy_status);

            // Project AI lane state independently (zero dependency on Network lane).
            state.summary.ai_migration_candidate = state.summary.cc.as_ref().and_then(|bound| {
                has_ai_lane.then(|| {
                    compute_ai_migration_candidate(
                        bound,
                        state.bound_cc_instance.as_ref(),
                        state.cc_service.current_observation(),
                        state
                            .cc_service
                            .current_observation()
                            .map_or(0, |_| state.cc_service.published_ticket()),
                        state.cc_service.published_ticket(),
                    )
                })?
            });
            let ai_cleanup_incomplete =
                has_cc_cap && has_ai_lane && ai_gate.is_cleanup_incomplete();
            let effective_cc_ok =
                has_cc_cap && has_ai_lane && bound_cc_ok && ai_gate.allows_traffic();
            if has_cc_cap {
                state.cc_status = if effective_cc_ok {
                    Status::Connected
                } else {
                    Status::Unavailable
                };
                if ai_migration_active {
                    state.summary.ai_migration_state = Some(AiMigrationState::Switching);
                } else if ai_cleanup_incomplete {
                    state.ai_migration_state = AiMigrationState::CleanupIncomplete;
                    state.summary.ai_migration_state = Some(AiMigrationState::CleanupIncomplete);
                } else {
                    state.ai_migration_state = if effective_cc_ok {
                        AiMigrationState::Idle
                    } else {
                        AiMigrationState::Paused
                    };
                    state.summary.ai_migration_state = Some(state.ai_migration_state);
                }
            } else {
                state.cc_status = Status::Disconnected;
                state.ai_migration_state = AiMigrationState::Idle;
                state.summary.ai_migration_state = None;
            }
            state.summary.cc_status = state.summary.cc.as_ref().map(|_| state.cc_status);

            state.summary.status = match (state.summary.proxy_status, state.summary.cc_status) {
                (Some(Status::Connected), Some(Status::Connected))
                | (Some(Status::Connected), None)
                | (None, Some(Status::Connected))
                | (None, None) => Status::Connected,
                (Some(Status::Connected), Some(_)) | (Some(_), Some(Status::Connected)) => {
                    Status::Connected
                }
                _ => Status::Unavailable,
            };
        }
    }
}

fn remote_request(
    operation: &str,
    adapter: &dyn tool_adapter::RemoteToolAdapter,
    port: u16,
    profile: Option<&LocalToolProfile>,
    session_token: Option<&str>,
) -> serde_json::Value {
    let mut request = json!({
        "operation": operation,
        "tool": adapter.id().as_str(),
        "port": port,
    });
    if let Some(profile) = profile {
        request["profileHash"] = json!(profile.hash());
        match profile {
            LocalToolProfile::Codex(profile) => {
                request["profileModelBase64"] = json!(base64(&profile.model));
                request["profileCatalogBase64"] = json!(base64_bytes(&profile.catalog_bytes));
            }
            LocalToolProfile::Claude(profile) => {
                request["profileSettingsBase64"] = json!(base64_bytes(&profile.settings_bytes));
            }
        }
    }
    if let Some(session_token) = session_token {
        request["sessionToken"] = json!(session_token);
    }
    request
}

fn base64(value: &str) -> String {
    base64_bytes(value.as_bytes())
}

fn base64_bytes(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        output.push(TABLE[((value >> 18) & 63) as usize] as char);
        output.push(TABLE[((value >> 12) & 63) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    output
}

fn timing(phase: &str, started: Instant, success: bool) -> PhaseTiming {
    PhaseTiming {
        phase: phase.into(),
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        outcome: if success { "success" } else { "failed" }.into(),
    }
}

fn invalidate_tool_verification(summary: &mut Summary) {
    summary.diagnostics.ai_route_verification.reset();
    for adapter in tool_adapter::adapters() {
        if adapter.configured(summary) {
            adapter.verify(summary, tool_adapter::RemoteToolVerification::VerifyPending);
        }
    }
    sync_tool_states(summary);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProfileSyncTask {
    tool: tool_adapter::RemoteToolId,
    generation: u64,
    ticket: u64,
}

impl ProfileSyncTask {
    fn claim(state: &mut Store, tool: tool_adapter::RemoteToolId) -> Option<Self> {
        if state.profile_syncing.is_some() {
            return None;
        }
        state.profile_sync_ticket = state.profile_sync_ticket.wrapping_add(1);
        let task = Self {
            tool,
            generation: state.connection_generation,
            ticket: state.profile_sync_ticket,
        };
        state.profile_syncing = Some(task);
        Some(task)
    }

    fn is_current(self, state: &Store) -> bool {
        state.connection_generation == self.generation && state.profile_syncing == Some(self)
    }

    fn finish(self, state: &mut Store, value: Option<settings::ProfileSyncState>) -> bool {
        if !self.is_current(state) {
            return false;
        }
        state.profile_syncing = None;
        if let Some(value) = value {
            match self.tool {
                tool_adapter::RemoteToolId::Codex => state.summary.codex_profile_state = value,
                tool_adapter::RemoteToolId::Claude => state.summary.claude_profile_state = value,
            }
        }
        true
    }
}

fn cancel_tool_profile_sync(state: &mut Store, tool: tool_adapter::RemoteToolId) {
    if state.profile_syncing.is_some_and(|task| task.tool == tool) {
        state.profile_syncing = None;
    }
}

fn finish_profile_sync(task: ProfileSyncTask, value: settings::ProfileSyncState) {
    if let Ok(mut state) = store().lock() {
        task.finish(&mut state, Some(value));
    }
}

fn cached_profile(state: &Store, tool: tool_adapter::RemoteToolId) -> Option<LocalToolProfile> {
    match tool {
        tool_adapter::RemoteToolId::Codex => state
            .local_codex_profile
            .clone()
            .map(LocalToolProfile::Codex),
        tool_adapter::RemoteToolId::Claude => state
            .local_claude_profile
            .clone()
            .map(LocalToolProfile::Claude),
    }
}

fn set_cached_profile(state: &mut Store, profile: Option<LocalToolProfile>) {
    match profile {
        Some(LocalToolProfile::Codex(profile)) => state.local_codex_profile = Some(profile),
        Some(LocalToolProfile::Claude(profile)) => state.local_claude_profile = Some(profile),
        None => {}
    }
}

fn clear_cached_profile(state: &mut Store, tool: tool_adapter::RemoteToolId) {
    match tool {
        tool_adapter::RemoteToolId::Codex => state.local_codex_profile = None,
        tool_adapter::RemoteToolId::Claude => state.local_claude_profile = None,
    }
}

fn profile_sync_enabled(state: &Store, tool: tool_adapter::RemoteToolId) -> bool {
    tool_adapter::by_id(tool).configured(&state.summary)
        && (tool != tool_adapter::RemoteToolId::Codex || state.follow_local_codex_profile)
}

fn sync_changed_profile(task: ProfileSyncTask) {
    let tool = task.tool;
    let profile = match LocalToolProfile::inspect(tool) {
        Ok(profile) => profile,
        Err(_) => {
            finish_profile_sync(task, settings::ProfileSyncState::InvalidLocalProfile);
            return;
        }
    };
    let snapshot = {
        let Ok(mut state) = store().lock() else {
            return;
        };
        if !task.is_current(&state) {
            return;
        }
        if state.child.is_none()
            || state.ai_relay.is_none()
            || !profile_sync_enabled(&state, tool)
            || state.pending.is_some()
        {
            task.finish(&mut state, None);
            return;
        }
        let cached = cached_profile(&state, tool);
        if !profile.can_replace(cached.as_ref()) {
            task.finish(&mut state, Some(settings::ProfileSyncState::LocalChanged));
            return;
        }
        let Some(local_port) = state.summary.cc.as_ref().map(|route| route.local.port) else {
            task.finish(&mut state, None);
            return;
        };
        if !profile.routes_to(local_port) {
            let changed = cached
                .as_ref()
                .is_none_or(|cached| cached.routes_to(local_port));
            set_cached_profile(&mut state, Some(profile));
            // D06 + D07: Tool switched back to direct / non-CC route -> revoke ONLY
            // this tool's AI relay scope without touching the other tool or network lane.
            if let Some(relay) = state.ai_relay.as_ref() {
                let _ = relay.update_ai_tool_scope(tool, false);
            }
            task.finish(
                &mut state,
                Some(settings::ProfileSyncState::RemoteUnavailable),
            );
            if changed {
                record_inactive_tool_route(&mut state, tool);
            }
            return;
        }
        if cached
            .is_some_and(|cached| cached.routes_to(local_port) && cached.hash() == profile.hash())
        {
            set_cached_profile(&mut state, Some(profile));
            if let Some(relay) = state.ai_relay.as_ref() {
                let _ = relay.update_ai_tool_scope(tool, true);
            }
            task.finish(&mut state, None);
            if tool == tool_adapter::RemoteToolId::Codex
                && state.summary.codex_profile_state != settings::ProfileSyncState::RestartRequired
            {
                state.summary.codex_profile_state = settings::ProfileSyncState::Synced;
            } else if tool == tool_adapter::RemoteToolId::Claude
                && state.summary.claude_profile_state != settings::ProfileSyncState::RestartRequired
            {
                state.summary.claude_profile_state = settings::ProfileSyncState::Synced;
            }
            return;
        }
        let Some(target) = state.summary.target.as_ref() else {
            task.finish(&mut state, None);
            return;
        };
        let Some(endpoint) = state.summary.cc.as_ref() else {
            task.finish(&mut state, None);
            return;
        };
        let Some(session_token) = state.ai_relay.as_ref().map(|relay| relay.token()) else {
            task.finish(&mut state, None);
            return;
        };
        (
            target.id.clone(),
            endpoint.remote_port,
            state.target_fingerprint.clone(),
            session_token,
        )
    };
    // Debounce the parsed snapshot too, not only the initial mtime observation.
    // An in-flight provider save must never become a remote replacement.
    std::thread::sleep(Duration::from_millis(500));
    if profile.stamp_changed().unwrap_or(true) {
        finish_profile_sync(task, settings::ProfileSyncState::LocalChanged);
        return;
    }
    let adapter = tool_adapter::by_id(tool);
    let preview = match ssh::remote(
        &snapshot.0,
        remote_request(
            "preview",
            adapter,
            snapshot.1,
            Some(&profile),
            Some(snapshot.3.as_str()),
        ),
    ) {
        Ok(value) => value,
        Err(code) => {
            finish_profile_sync(
                task,
                if code == "configConflict" || code == "remoteProfileConflict" {
                    settings::ProfileSyncState::Conflict
                } else {
                    settings::ProfileSyncState::RemoteUnavailable
                },
            );
            return;
        }
    };
    if preview["configured"].as_bool() == Some(true)
        && preview["profileHash"].as_str() == Some(profile.hash())
        && preview["previousPort"].as_u64() == Some(u64::from(snapshot.1))
    {
        if let Ok(mut state) = store().lock() {
            if !task.finish(&mut state, None) {
                return;
            }
            if !profile_sync_enabled(&state, tool)
                || state
                    .ai_relay
                    .as_ref()
                    .is_none_or(|relay| relay.token().as_str() != snapshot.3.as_str())
            {
                return;
            }
            set_cached_profile(&mut state, Some(profile));
            if tool == tool_adapter::RemoteToolId::Codex
                && state.summary.codex_profile_state != settings::ProfileSyncState::RestartRequired
            {
                state.summary.codex_profile_state = settings::ProfileSyncState::Synced;
            } else if tool == tool_adapter::RemoteToolId::Claude
                && state.summary.claude_profile_state != settings::ProfileSyncState::RestartRequired
            {
                state.summary.claude_profile_state = settings::ProfileSyncState::Synced;
            }
        }
        return;
    }
    let Some(expected_hash) = preview["expectedHash"].as_str() else {
        finish_profile_sync(task, settings::ProfileSyncState::RemoteUnavailable);
        return;
    };
    let mut apply_request = remote_request(
        "apply",
        adapter,
        snapshot.1,
        Some(&profile),
        Some(snapshot.3.as_str()),
    );
    apply_request["expectedHash"] = json!(expected_hash);
    apply_request["repairPermissions"] = json!(false);
    if profile.stamp_changed().unwrap_or(true) {
        finish_profile_sync(task, settings::ProfileSyncState::LocalChanged);
        return;
    }
    let write_permit = {
        let Ok(mut state) = store().lock() else {
            return;
        };
        if !task.is_current(&state) {
            return;
        }
        if state.summary.cc.as_ref().map(|route| route.remote_port) != Some(snapshot.1)
            || state
                .ai_relay
                .as_ref()
                .is_none_or(|relay| relay.token().as_str() != snapshot.3.as_str())
            || !profile_sync_enabled(&state, tool)
        {
            task.finish(&mut state, None);
            return;
        }
        match acquire_active_write_permit_locked(&state, session_ops::SessionOpKind::ProfileSync) {
            Ok(permit) => permit,
            Err(_) => {
                task.finish(&mut state, None);
                return;
            }
        }
    };
    if write_permit.check_active().is_err() {
        finish_profile_sync(task, settings::ProfileSyncState::RemoteUnavailable);
        return;
    }
    // apply already performs atomic replacement, readback and route/session/
    // profile validation remotely. Use that receipt instead of a third SSH trip.
    let applied = match ssh::remote(&snapshot.0, apply_request) {
        Ok(value) => value,
        Err(code) => {
            finish_profile_sync(
                task,
                if code == "configConflict" || code == "remoteProfileConflict" {
                    settings::ProfileSyncState::Conflict
                } else {
                    settings::ProfileSyncState::RemoteUnavailable
                },
            );
            return;
        }
    };
    let verified = applied["configured"].as_bool() == Some(true)
        && applied["profileHash"].as_str() == Some(profile.hash())
        && applied["previousPort"].as_u64() == Some(u64::from(snapshot.1));
    if !verified {
        finish_profile_sync(task, settings::ProfileSyncState::Conflict);
        return;
    }
    if let Some(applied_hash) = applied["appliedHash"].as_str() {
        let journal_ok = recovery::RecoveryJournal::open_default().and_then(|rec_journal| {
            let rec_resource_id = format!("ai-config:{}", tool.as_str());
            rec_journal.mark_applied_with_backup(
                &snapshot.0,
                recovery::TargetPlatformKind::Linux,
                &rec_resource_id,
                &format!("managedRoute:{applied_hash}"),
                applied["backupHash"].as_str().map(ToOwned::to_owned),
                recovery_now_secs(),
            )
        });
        if journal_ok.is_err() {
            finish_profile_sync(task, settings::ProfileSyncState::Conflict);
            return;
        }
    }
    if write_permit.is_cancelled() {
        return;
    }
    if profile.stamp_changed().unwrap_or(true) {
        finish_profile_sync(task, settings::ProfileSyncState::LocalChanged);
        return;
    }
    if let Ok(mut state) = store().lock() {
        if !task.finish(&mut state, None) {
            return;
        }
        let same_bridge = state.child.is_some()
            && state.ai_relay.is_some()
            && profile_sync_enabled(&state, tool)
            && state
                .summary
                .target
                .as_ref()
                .map(|target| target.id.as_str())
                == Some(snapshot.0.as_str())
            && state.target_fingerprint == snapshot.2;
        if same_bridge {
            set_cached_profile(&mut state, Some(profile));
            adapter.apply(&mut state.summary);
            sync_tool_states(&mut state.summary);
            if tool == tool_adapter::RemoteToolId::Codex {
                state.summary.codex_profile_state = settings::ProfileSyncState::RestartRequired;
            } else {
                state.summary.claude_profile_state = settings::ProfileSyncState::RestartRequired;
            }
        } else if tool == tool_adapter::RemoteToolId::Codex && !state.follow_local_codex_profile {
            clear_cached_profile(&mut state, tool);
            state.summary.codex_profile_state = settings::ProfileSyncState::Disabled;
        } else if state.child.is_none() || state.ai_relay.is_none() {
            clear_cached_profile(&mut state, tool);
            if tool == tool_adapter::RemoteToolId::Codex {
                state.summary.codex_profile_state = settings::ProfileSyncState::NotStarted;
            } else {
                state.summary.claude_profile_state = settings::ProfileSyncState::NotStarted;
            }
        } else if tool == tool_adapter::RemoteToolId::Codex {
            state.summary.codex_profile_state = settings::ProfileSyncState::RemoteUnavailable;
        } else {
            state.summary.claude_profile_state = settings::ProfileSyncState::RemoteUnavailable;
        }
    }
}

fn exposed_summary(summary: &Summary) -> Summary {
    let mut snapshot = summary.clone();
    sync_tool_states(&mut snapshot);
    snapshot
}

fn observe_user_proxy_setting(snapshot: &mut Summary) {
    // Observe default user settings even when unrelated VS Code profiles exist.
    // This is configuration evidence only, never extension connectivity proof.
    let setting = vscode::user_proxy_setting();
    snapshot.runtime_expected_proxy_port = match setting {
        vscode::UserProxySetting::Configured(port) => Some(port),
        _ => None,
    };
    snapshot.runtime_proxy_match = match setting {
        vscode::UserProxySetting::Configured(port) => {
            if snapshot.proxy_status == Some(Status::Connected)
                && snapshot.proxy.as_ref().is_some_and(|endpoint| {
                    matches!(
                        endpoint.local.protocol,
                        ProxyProtocol::Http | ProxyProtocol::Mixed
                    )
                })
            {
                runtime_proxy_match(
                    Some(port),
                    snapshot.proxy.as_ref().map(|endpoint| endpoint.remote_port),
                )
            } else {
                RuntimeProxyMatch::NotCompared
            }
        }
        vscode::UserProxySetting::NotSet => RuntimeProxyMatch::NotSet,
        vscode::UserProxySetting::Disabled => RuntimeProxyMatch::Disabled,
        vscode::UserProxySetting::InvalidSettings => RuntimeProxyMatch::InvalidSettings,
        vscode::UserProxySetting::ReadFailed => RuntimeProxyMatch::ReadFailed,
        vscode::UserProxySetting::UnsupportedProxy => RuntimeProxyMatch::UnsupportedProxy,
    };
}

fn exposed_state_summary_in_memory(state: &Store) -> Summary {
    let mut snapshot = exposed_summary(&state.summary);
    snapshot.vscode_network_policy = state.vscode_network_policy;
    #[cfg(windows)]
    if let Some(session) = state.windows_session.as_ref() {
        snapshot.target_platform = Some(TargetPlatform::Windows);
        snapshot.windows_bridge = Some(session.view());
        snapshot.session_environment_command = None;
        return snapshot;
    }
    snapshot.target_platform = state.child.as_ref().map(|_| TargetPlatform::Linux);
    // Read-only projection: displaying or copying an already-ready command
    // must not launch SSH or prepare env.sh again.
    snapshot.session_environment_command = projected_session_command(
        &state.summary,
        state.child.is_some(),
        state.proxy_relay.as_ref().map(|relay| relay.session_id()),
    );
    snapshot
}

fn exposed_state_summary(state: &Store) -> Summary {
    let mut snapshot = exposed_state_summary_in_memory(state);
    if snapshot.target_platform != Some(TargetPlatform::Windows) {
        observe_user_proxy_setting(&mut snapshot);
    }
    snapshot
}

fn profile_poll_order(last: tool_adapter::RemoteToolId) -> [tool_adapter::RemoteToolId; 2] {
    use tool_adapter::RemoteToolId::{Claude, Codex};
    match last {
        Codex => [Claude, Codex],
        Claude => [Codex, Claude],
    }
}

fn wait_for_monitor_tick(wait: impl FnOnce(Duration)) -> bool {
    if is_stopping() {
        return false;
    }
    wait(Duration::from_secs(2));
    !is_stopping()
}

pub fn start_monitor() {
    if is_stopping() {
        return;
    }
    skills::start_monitor();
    if let Ok(mut state) = store().lock() {
        state.follow_local_codex_profile = settings::load()
            .map(|value| value.follow_local_codex_profile)
            .unwrap_or(true);
    }
    std::thread::spawn(|| {
        let mut last_profile = tool_adapter::RemoteToolId::Claude;
        while wait_for_monitor_tick(std::thread::sleep) {
            let Ok(_operation) = crate::desktop::updates::bridge_operation() else {
                continue;
            };
            ssh_auth::cleanup();
            reconnect::tick();
            let candidate = {
                let Ok(mut state) = store().try_lock() else {
                    continue;
                };
                refresh(&mut state);
                if state.profile_syncing.is_some() || state.pending.is_some() {
                    continue;
                }
                // Profile polling exists only while the bridge and at least one
                // shared remote client profile are active.
                if state.child.is_none() || state.ai_relay.is_none() {
                    state.local_codex_profile = None;
                    state.local_claude_profile = None;
                    state.summary.claude_profile_state = settings::ProfileSyncState::NotStarted;
                    state.summary.codex_profile_state = if state.follow_local_codex_profile {
                        settings::ProfileSyncState::NotStarted
                    } else {
                        settings::ProfileSyncState::Disabled
                    };
                    continue;
                }
                let mut changed = None;
                for tool in profile_poll_order(last_profile) {
                    if !profile_sync_enabled(&state, tool) {
                        clear_cached_profile(&mut state, tool);
                        if tool == tool_adapter::RemoteToolId::Codex {
                            state.summary.codex_profile_state = if state.follow_local_codex_profile
                            {
                                settings::ProfileSyncState::NotStarted
                            } else {
                                settings::ProfileSyncState::Disabled
                            };
                        } else {
                            state.summary.claude_profile_state =
                                settings::ProfileSyncState::NotStarted;
                        }
                        continue;
                    }
                    match cached_profile(&state, tool) {
                        Some(profile) => match profile.stamp_changed() {
                            Ok(false) => {}
                            Ok(true) => {
                                if tool == tool_adapter::RemoteToolId::Codex {
                                    state.summary.codex_profile_state =
                                        settings::ProfileSyncState::LocalChanged;
                                } else {
                                    state.summary.claude_profile_state =
                                        settings::ProfileSyncState::LocalChanged;
                                }
                                changed = Some(tool);
                                break;
                            }
                            Err(_) => {
                                if tool == tool_adapter::RemoteToolId::Codex {
                                    state.summary.codex_profile_state =
                                        settings::ProfileSyncState::InvalidLocalProfile;
                                } else {
                                    state.summary.claude_profile_state =
                                        settings::ProfileSyncState::InvalidLocalProfile;
                                }
                            }
                        },
                        None => {
                            changed = Some(tool);
                            break;
                        }
                    }
                }
                changed.and_then(|tool| ProfileSyncTask::claim(&mut state, tool))
            };
            let Some(candidate) = candidate else { continue };
            // A missing/invalid Codex profile must not starve Claude (or vice versa).
            last_profile = candidate.tool;
            // Coalesce editor save sequences (temporary file, rename, metadata update)
            // before opening and parsing either profile file.
            std::thread::sleep(Duration::from_millis(500));
            sync_changed_profile(candidate);
        }
    });
}

pub use skills::SkillView;

pub fn skill_views() -> BridgeResult<Vec<SkillView>> {
    skills::views()
}

pub fn enable_skill(id: String) -> BridgeResult<SkillView> {
    let started = Instant::now();
    let generation = lock()?.connection_generation;
    let result = skills::enable(id);
    if let Ok(mut state) = lock() {
        if state.connection_generation == generation && state.child.is_some() {
            record_result(
                &mut state,
                EventComponent::Skills,
                EventAction::Enable,
                &result,
                started,
            );
        }
    }
    result
}

pub fn disable_skill(id: String) -> BridgeResult<SkillView> {
    let started = Instant::now();
    let generation = lock()?.connection_generation;
    let result = skills::disable(id);
    if let Ok(mut state) = lock() {
        if state.connection_generation == generation && state.child.is_some() {
            record_result(
                &mut state,
                EventComponent::Skills,
                EventAction::Disable,
                &result,
                started,
            );
        }
    }
    result
}
pub fn summary() -> BridgeResult<Summary> {
    // UI summary polls every 2s and must never hang behind an in-flight SSH
    // operation or spawn `ssh -G` while holding the global Store mutex.
    let (target_for_fp, mut snapshot) = match store().try_lock() {
        Ok(state) => {
            let target_for_fp = state.tool_discovery_fingerprint.as_ref().and_then(|_| {
                state
                    .summary
                    .target
                    .as_ref()
                    .map(|target| target.id.clone())
            });
            (target_for_fp, exposed_state_summary_in_memory(&state))
        }
        Err(_) => {
            let mut cached = store().cached_summary();
            if cached.target_platform != Some(TargetPlatform::Windows) {
                observe_user_proxy_setting(&mut cached);
            }
            return Ok(cached);
        }
    };
    if let Some(target_id) = target_for_fp {
        let fingerprint = ssh::fingerprint(&target_id).ok();
        if let Ok(mut state) = store().try_lock() {
            if state
                .summary
                .target
                .as_ref()
                .is_some_and(|target| target.id == target_id)
            {
                invalidate_tool_discovery(&mut state, fingerprint.as_deref());
            }
            snapshot = exposed_state_summary_in_memory(&state);
        }
    }
    if snapshot.target_platform != Some(TargetPlatform::Windows) {
        observe_user_proxy_setting(&mut snapshot);
    }
    Ok(snapshot)
}

fn record_inactive_tool_route(state: &mut Store, tool: tool_adapter::RemoteToolId) {
    state.events.push(
        if tool == tool_adapter::RemoteToolId::Codex {
            EventComponent::Codex
        } else {
            EventComponent::Claude
        },
        EventAction::ToolSetup,
        EventOutcome::Warning,
        Some(ErrorCategory::LocalRouteInactive),
        None,
    );
}

fn configure_discovered_tools(target_id: &str, fingerprint: &str, generation: u64, ticket: u64) {
    for adapter in tool_adapter::adapters() {
        let tool = adapter.id();
        let should_run = {
            let Ok(mut state) = lock() else { return };
            refresh(&mut state);
            if state.recovery_in_flight
                || !discovery_context_current(&state, target_id, fingerprint, generation, ticket)
                || state.tool_discovery_fingerprint.as_deref() != Some(fingerprint)
            {
                return;
            }
            // Serialize with manual transactions; never replace their pending preview.
            if state.pending.is_some()
                || state.extension_pending.is_some()
                || state.profile_syncing.is_some()
            {
                return;
            }
            if !automatic_tool_setup_allowed(&state, tool) {
                if tool == tool_adapter::RemoteToolId::Codex {
                    state.summary.codex_state = RuntimeState::Ready;
                } else {
                    state.summary.claude_state = RuntimeState::Ready;
                }
                false
            } else {
                true
            }
        };
        if !should_run {
            continue;
        }
        let started = Instant::now();
        // The AI capability is the user's opt-in. Reuse the exact lock-free
        // preview/apply/read-back/rollback transaction outside the Store mutex.
        let result =
            config_preview_live(*adapter).and_then(|preview| config_apply_live(preview.id));
        let Ok(mut state) = lock() else { return };
        if !discovery_context_current(&state, target_id, fingerprint, generation, ticket) {
            return;
        }
        let route_inactive = result
            .as_ref()
            .err()
            .is_some_and(|code| code == "localRouteInactive");
        let runtime = if result.is_ok() || route_inactive {
            RuntimeState::Ready
        } else {
            RuntimeState::Warning
        };
        if tool == tool_adapter::RemoteToolId::Codex {
            state.summary.codex_state = runtime;
        } else {
            state.summary.claude_state = runtime;
        }
        let mut entry = timing(&format!("{}.setup", tool.as_str()), started, result.is_ok());
        if route_inactive {
            entry.outcome = "unsupported".into();
        }
        state.events.push(
            if tool == tool_adapter::RemoteToolId::Codex {
                EventComponent::Codex
            } else {
                EventComponent::Claude
            },
            EventAction::ToolSetup,
            if result.is_ok() {
                EventOutcome::Success
            } else if route_inactive {
                EventOutcome::Warning
            } else {
                EventOutcome::Failed
            },
            result
                .as_ref()
                .err()
                .map(|code| ErrorCategory::from_code(code)),
            Some(entry.duration_ms),
        );
        if let Err(code) = result {
            if !route_inactive {
                state.summary.post_connect_error.get_or_insert(code);
            }
        }
        state.summary.timings.push(entry);
    }
}

pub fn discover_tools(
    target_id: String,
) -> BridgeResult<tool_discovery::RemoteToolDiscoverySnapshot> {
    discover_tools_for_generation(target_id, None)
}

pub(super) fn discover_tools_for_generation(
    target_id: String,
    expected_generation: Option<u64>,
) -> BridgeResult<tool_discovery::RemoteToolDiscoverySnapshot> {
    let _operation = crate::desktop::updates::bridge_operation()?;
    let target = targets()?
        .into_iter()
        .find(|target| target.id == target_id && target.available)
        .ok_or("targetUnsupported")?;
    let fingerprint = ssh::fingerprint(&target.id)?;
    let (generation, ticket, connected, cached_snapshot) = {
        let state = lock()?;
        // DF-CLOSE-06 / R-11: Never execute Linux bash helper scripts against an active Windows target.
        if (state.has_windows_session()
            || state.summary.target_platform == Some(TargetPlatform::Windows))
            && state
                .summary
                .target
                .as_ref()
                .is_some_and(|target| target.id == target_id)
        {
            return Err("remoteUnsupported".into());
        }
        let connected = state.child.is_some()
            && state
                .summary
                .target
                .as_ref()
                .is_some_and(|target| target.id == target_id);
        if expected_generation
            .is_some_and(|generation| generation != state.connection_generation || !connected)
        {
            return Err("stateUnavailable".into());
        }
        if connected && state.target_fingerprint.as_deref() != Some(&fingerprint) {
            return Err("sshConfigChanged".into());
        }
        let cached = state
            .last_tool_discovery_cache
            .as_ref()
            .filter(|(id, fp, gen, at, _)| {
                id == &target_id
                    && fp == &fingerprint
                    && *gen == state.connection_generation
                    && at.elapsed() <= Duration::from_secs(15)
            })
            .map(|(_, _, _, _, snap)| snap.clone());
        (
            state.connection_generation,
            state.tool_discovery_ticket,
            connected,
            cached,
        )
    };
    // DF-CLOSE-07 / R-12: Deduplicate, rate-limit, and cancel background tool
    // discovery storms so rapid focus/open-VS-Code/disconnect sequences never
    // saturate a low-resource VPS with parallel SSH + Node.js scans.
    let sched_priority = if expected_generation.is_some() {
        task_scheduler::TaskPriority::Low
    } else {
        task_scheduler::TaskPriority::Normal
    };
    let sched_throttle = if expected_generation.is_some() {
        Some(Duration::from_secs(10))
    } else {
        Some(Duration::from_secs(2))
    };
    let mut sched_guard = match store().scheduler.try_acquire(
        format!("tool-discover:{target_id}"),
        sched_priority,
        connected.then_some(generation),
        sched_throttle,
        &store().ops,
    ) {
        Ok(guard) => guard,
        Err(task_scheduler::ScheduleSkipReason::FrozenOrStopping) => {
            return Err("operationCancelled".into());
        }
        Err(
            task_scheduler::ScheduleSkipReason::DuplicateInFlight
            | task_scheduler::ScheduleSkipReason::RateLimited
            | task_scheduler::ScheduleSkipReason::BackgroundSaturated,
        ) => {
            if let Some(cached) = cached_snapshot {
                return Ok(cached);
            }
            return Err("bridgeBusy".into());
        }
    };
    let ticket = if connected {
        let mut state = lock()?;
        if state.connection_generation != generation
            || state.child.is_none()
            || store().ops.is_generation_frozen(generation)
        {
            return Err("operationCancelled".into());
        }
        state.tool_discovery_ticket = state.tool_discovery_ticket.wrapping_add(1);
        state.tool_discovery_fingerprint = Some(fingerprint.clone());
        state.summary.tool_installations = tool_adapter::unknown_installations();
        for tool in &mut state.summary.tool_installations {
            tool.state = tool_adapter::RemoteToolInstallState::Checking;
            tool.extension_state = tool_adapter::RemoteToolInstallState::Checking;
        }
        state.tool_discovery_ticket
    } else {
        ticket
    };
    let started = Instant::now();
    let cli_started = Instant::now();
    let cli_result = ssh::remote(&target_id, json!({"operation":"tool-discover"}))
        .and_then(tool_discovery::parse);
    let cli_timing = timing("remoteTools.cliDiscover", cli_started, cli_result.is_ok());
    let mut ext_timing: Option<PhaseTiming> = None;
    let result = cli_result.map(|mut snapshot| {
        if !(connected && store().ops.is_generation_frozen(generation)) {
            let ext_started = Instant::now();
            // Reuse the read-only Remote SSH extension detector, not configuration status.
            let ext_res = extension::discover(&target_id);
            ext_timing = Some(timing(
                "remoteTools.extensionInspect",
                ext_started,
                ext_res.is_ok(),
            ));
            if let Ok(inspection) = ext_res {
                tool_discovery::project_extensions(&mut snapshot.tools, &inspection);
            }
        }
        snapshot
    });
    if result.is_ok() {
        sched_guard.mark_completed();
    }
    drop(sched_guard);
    if ssh::fingerprint(&target_id).ok().as_ref() != Some(&fingerprint) {
        return Err("sshConfigChanged".into());
    }
    if connected {
        let mut state = lock()?;
        if !discovery_context_current(&state, &target_id, &fingerprint, generation, ticket) {
            return Err("stateUnavailable".into());
        }
        state.summary.timings.push(cli_timing);
        if let Some(ext_entry) = ext_timing {
            state.summary.timings.push(ext_entry);
        }
        match &result {
            Ok(snapshot) => {
                state.last_tool_discovery_cache = Some((
                    target_id.clone(),
                    fingerprint.clone(),
                    generation,
                    Instant::now(),
                    snapshot.clone(),
                ));
                state.summary.tool_installations = snapshot.tools.clone();
                state.summary.install_capabilities = snapshot.capabilities.clone();
                for tool in &snapshot.tools {
                    let warning = matches!(
                        tool.state,
                        tool_adapter::RemoteToolInstallState::Unsupported
                            | tool_adapter::RemoteToolInstallState::Broken
                    );
                    state.events.push(
                        if tool.tool == tool_adapter::RemoteToolId::Codex {
                            EventComponent::Codex
                        } else {
                            EventComponent::Claude
                        },
                        EventAction::ToolDiscovery,
                        if warning {
                            EventOutcome::Warning
                        } else {
                            EventOutcome::Success
                        },
                        if warning {
                            Some(ErrorCategory::Unsupported)
                        } else {
                            None
                        },
                        Some(started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)),
                    );
                }
            }
            Err(code) => {
                state.summary.tool_installations = tool_adapter::unknown_installations();
                if state.summary.cc.is_some() {
                    state.summary.codex_state = RuntimeState::Warning;
                    state.summary.claude_state = RuntimeState::Warning;
                }
                let error = if code == "dependencyMissing" {
                    tool_adapter::RemoteToolInstallError::DependencyMissing
                } else if code.starts_with("ssh") {
                    tool_adapter::RemoteToolInstallError::SshUnavailable
                } else {
                    tool_adapter::RemoteToolInstallError::RemoteUnsupported
                };
                for tool in &mut state.summary.tool_installations {
                    tool.checked_at = Some(observations::timestamp());
                    tool.error_code = Some(error);
                }
                state.events.push(
                    EventComponent::Ssh,
                    EventAction::ToolDiscovery,
                    EventOutcome::Warning,
                    Some(ErrorCategory::from_code(code)),
                    None,
                );
            }
        }
        let vscode_bootstrap_pending = state.vscode_bootstrap_pending;
        drop(state);
        if result.is_ok() {
            configure_discovered_tools(&target_id, &fingerprint, generation, ticket);
        }
        if result.is_ok() && vscode_bootstrap_pending {
            let _ = refresh_vscode_network_if_needed_for_generation(generation);
        }
    }
    result
}

pub fn recent_events(limit: usize) -> BridgeResult<Vec<events::BridgeEvent>> {
    // A UI snapshot must not wait behind an SSH operation.
    let state = store().try_lock().map_err(|_| "stateUnavailable")?;
    Ok(state.events.recent(limit))
}

pub fn model_settings() -> BridgeResult<settings::RemoteBridgeSettingsView> {
    let state = lock()?;
    let mut view = settings::current_view(None)?;
    view.profile_state = state.summary.codex_profile_state;
    if let Some(profile) = state.local_codex_profile.as_ref() {
        view.model = Some(profile.model.clone());
        view.profile_hash = Some(profile.hash.clone());
    }
    Ok(view)
}

pub fn save_model_settings(
    settings: settings::RemoteBridgeSettings,
) -> BridgeResult<settings::RemoteBridgeSettingsView> {
    let follow = settings.follow_local_codex_profile;
    let mut view = settings::save(settings, None)?;
    let mut state = lock()?;
    set_follow_local_codex_profile(&mut state, follow);
    view.profile_state = state.summary.codex_profile_state;
    Ok(view)
}

fn set_follow_local_codex_profile(state: &mut Store, follow: bool) {
    state.follow_local_codex_profile = follow;
    if !follow {
        cancel_tool_profile_sync(state, tool_adapter::RemoteToolId::Codex);
        state.local_codex_profile = None;
        state.summary.codex_profile_state = settings::ProfileSyncState::Disabled;
    } else if state.child.is_some() && state.ai_relay.is_some() && state.summary.codex_configured {
        state.summary.codex_profile_state = settings::ProfileSyncState::LocalChanged;
    } else {
        state.summary.codex_profile_state = settings::ProfileSyncState::NotStarted;
    }
}
pub fn report() -> Report {
    // Report generation reads cached observations only: no SSH or socket probes.
    store().report()
}

pub fn targets() -> BridgeResult<Vec<RemoteTarget>> {
    ssh::targets()
}
pub fn add_connection(input: connections::ManualConnectionInput) -> BridgeResult<RemoteTarget> {
    let connection = connections::add(input)?;
    Ok(connections::target(&connection))
}
pub fn update_connection(
    id: String,
    input: connections::ManualConnectionInput,
) -> BridgeResult<RemoteTarget> {
    let connection = connections::update(&id, input)?;
    Ok(connections::target(&connection))
}
pub fn remove_connection(id: String) -> BridgeResult<()> {
    connections::remove(&id)
}
pub fn launch_mobaxterm(target_id: String) -> BridgeResult<()> {
    let (connected_target, _) = connected_terminal_context()?;
    if connected_target != target_id {
        return Err("bridgeUnavailable".into());
    }
    ssh::launch_mobaxterm_target(&target_id)
}
pub fn check(target_id: String) -> BridgeResult<PortAllocation> {
    ssh::validate_target(&target_id)?;
    let ports = check_and_allocate_ports_cancellable(target_id.clone(), true, None)?;
    let mut state = lock()?;
    state.reachable = true;
    state.ssh_auth = SshAuthState {
        mode: SshAuthMode::NonInteractive,
        method: ssh::non_interactive_auth_method(&target_id),
        authenticated: true,
        password_stored: false,
    };
    state.summary.ssh_auth = state.ssh_auth;
    Ok(ports)
}

pub fn probe_target_os(
    target_id: String,
    probe_id: Option<String>,
) -> BridgeResult<TargetPlatformProbe> {
    #[cfg(windows)]
    {
        ssh::probe_target_platform(target_id, probe_id)
    }
    #[cfg(not(windows))]
    {
        let _ = (target_id, probe_id);
        Err("targetUnsupported".into())
    }
}

pub fn cancel_probe(target_id: Option<String>, probe_id: Option<String>) {
    ssh::cancel_probes(target_id.as_deref(), probe_id.as_deref());
}

pub fn windows_target_status(target_id: String) -> BridgeResult<WindowsBridgeView> {
    #[cfg(windows)]
    {
        if let Ok(state) = lock() {
            if let Some(session) = state.windows_session.as_ref() {
                if state
                    .summary
                    .target
                    .as_ref()
                    .is_some_and(|target| target.id == target_id)
                {
                    return Ok(session.view());
                }
            }
        }
        Ok(target_os::windows_bridge::transport::inspect_target_windows_view(&target_id))
    }
    #[cfg(not(windows))]
    {
        let _ = target_id;
        Err("targetUnsupported".into())
    }
}

pub fn launch_windows_managed_terminal(
    shell: String,
    working_dir: Option<String>,
) -> BridgeResult<Summary> {
    #[cfg(windows)]
    {
        let _operation = crate::desktop::updates::bridge_operation()?;
        let parsed_shell =
            target_os::windows_bridge::remote_terminal::RemoteWindowsShell::parse(&shell)
                .ok_or("windowsTerminalShellUnsupported")?;
        if let Some(dir) = working_dir.as_deref() {
            target_os::windows_bridge::remote_terminal::validate_remote_working_directory(dir)?;
        }
        let mut state = lock()?;
        refresh(&mut state);
        let session = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
        session.launch_managed_terminal(parsed_shell, working_dir.as_deref())?;
        state.summary.windows_bridge = Some(session.view());
        Ok(exposed_state_summary(&state))
    }
    #[cfg(not(windows))]
    {
        let _ = (shell, working_dir);
        Err("targetUnsupported".into())
    }
}

pub fn close_windows_managed_terminal() -> BridgeResult<Summary> {
    #[cfg(windows)]
    {
        let _operation = crate::desktop::updates::bridge_operation()?;
        let mut state = lock()?;
        let session = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
        let complete = session.close_managed_terminal(
            Instant::now() + target_os::windows_bridge::transport::NORMAL_CLOSE_BUDGET,
        );
        state.summary.windows_bridge = Some(session.view());
        if !complete {
            let code = "windowsCleanupIncomplete".to_owned();
            state.summary.error = Some(code.clone());
            return Err(code);
        }
        Ok(exposed_state_summary(&state))
    }
    #[cfg(not(windows))]
    {
        Err("targetUnsupported".into())
    }
}
pub fn check_remote_network(target_id: String) -> BridgeResult<RemoteNetworkObservation> {
    check_remote_network_for_generation(target_id, None)
}
fn check_remote_network_for_generation(
    target_id: String,
    expected_generation: Option<u64>,
) -> BridgeResult<RemoteNetworkObservation> {
    let started = Instant::now();
    let (generation, ticket) = {
        let mut state = lock()?;
        // DF-CLOSE-06 / R-11: Never execute Linux bash helper scripts against an active Windows target.
        if (state.has_windows_session()
            || state.summary.target_platform == Some(TargetPlatform::Windows))
            && state
                .summary
                .target
                .as_ref()
                .is_some_and(|target| target.id == target_id)
        {
            return Err("remoteUnsupported".into());
        }
        if expected_generation.is_some_and(|expected| {
            state.connection_generation != expected || state.child.is_none()
        }) {
            return Err("bridgeUnavailable".into());
        }
        let ticket = if state.child.is_some()
            && state.summary.target.as_ref().map(|target| &target.id) == Some(&target_id)
        {
            Some(state.summary.diagnostics.server_direct.begin())
        } else {
            None
        };
        (state.connection_generation, ticket)
    };
    let result: BridgeResult<RemoteNetworkObservation> = (|| {
        ssh::validate_target(&target_id)?;
        let value = ssh::remote(&target_id, json!({"operation":"internet"}))?;
        let server_internet = match value.get("internet").and_then(|entry| entry.as_str()) {
            Some("reachable") => RemoteInternetState::Reachable,
            Some("unreachable") => RemoteInternetState::Unreachable,
            Some("unknown") => RemoteInternetState::Unknown,
            _ => return Err("remoteUnsupported".into()),
        };
        Ok(RemoteNetworkObservation { server_internet })
    })();
    if let Ok(mut state) = lock() {
        refresh(&mut state);
        if state.connection_generation == generation
            && state.child.is_some()
            && state.summary.target.as_ref().map(|target| &target.id) == Some(&target_id)
        {
            if let Some(ticket) = ticket {
                let error = match &result {
                    Ok(observation) => match observation.server_internet {
                        RemoteInternetState::Reachable => None,
                        RemoteInternetState::Unreachable => Some(ErrorCategory::Network),
                        RemoteInternetState::Unknown => Some(ErrorCategory::Unknown),
                    },
                    Err(code) => Some(ErrorCategory::from_code(code)),
                };
                if state.summary.diagnostics.server_direct.finish(
                    ticket,
                    error,
                    elapsed_ms(started),
                ) {
                    state.summary.diagnostics.server_internet =
                        result.as_ref().ok().map(|value| value.server_internet);
                }
            }
            let outcome = match &result {
                Ok(RemoteNetworkObservation {
                    server_internet: RemoteInternetState::Reachable,
                }) => EventOutcome::Success,
                Ok(_) => EventOutcome::Warning,
                Err(_) => EventOutcome::Failed,
            };
            state.events.push(
                EventComponent::Ssh,
                EventAction::ServerDirect,
                outcome,
                result
                    .as_ref()
                    .err()
                    .map(|code| ErrorCategory::from_code(code)),
                Some(elapsed_ms(started)),
            );
        }
    }
    result
}
fn runtime_expected_port(
    target: &RemoteTarget,
    local_protocol: Option<ProxyProtocol>,
) -> Option<u16> {
    if target.can_open_vscode
        && matches!(
            local_protocol,
            Some(ProxyProtocol::Http | ProxyProtocol::Mixed)
        )
    {
        vscode::user_proxy_port()
    } else {
        None
    }
}

fn runtime_proxy_match(expected: Option<u16>, actual: Option<u16>) -> RuntimeProxyMatch {
    match (expected, actual) {
        (Some(expected), Some(actual)) if expected == actual => RuntimeProxyMatch::Matched,
        (Some(_), Some(_)) => RuntimeProxyMatch::Mismatch,
        _ => RuntimeProxyMatch::Unknown,
    }
}

pub fn allocate_ports(target_id: String, prefer_defaults: bool) -> BridgeResult<PortAllocation> {
    allocate_ports_cancellable(target_id, prefer_defaults, None)
}

pub(super) fn check_and_allocate_ports_cancellable(
    target_id: String,
    prefer_defaults: bool,
    cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> BridgeResult<PortAllocation> {
    allocate_ports_cancellable(target_id, prefer_defaults, cancelled)
}

pub(super) fn allocate_ports_cancellable(
    target_id: String,
    prefer_defaults: bool,
    cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> BridgeResult<PortAllocation> {
    let fingerprint = ssh::fingerprint_cancellable(&target_id, cancelled.as_deref())?;
    let verified = ssh::VerifiedLinuxTarget::verify(&target_id, &fingerprint, cancelled.clone())?;
    allocate_ports_for_verified_linux(&verified, prefer_defaults, cancelled.as_deref())
}

fn allocate_ports_for_verified_linux(
    verified: &ssh::VerifiedLinuxTarget,
    prefer_defaults: bool,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> BridgeResult<PortAllocation> {
    let target = verified.public_target();
    let fingerprint = verified.fingerprint().to_owned();
    let local = active::snapshot()
        .ok()
        .and_then(|context| context.available_candidate().cloned());
    let runtime_expected_proxy_port =
        runtime_expected_port(target, local.as_ref().map(|candidate| candidate.protocol));
    let local_port = local.as_ref().map(|candidate| candidate.port);
    let preferred_proxy = runtime_expected_proxy_port
        .or_else(|| local_port.filter(|_| prefer_defaults))
        .unwrap_or_else(|| derived_port(&fingerprint, 0, 0));
    let preferred_cc = if prefer_defaults && DEFAULT_CC_REMOTE_PORT != preferred_proxy {
        Some(DEFAULT_CC_REMOTE_PORT)
    } else {
        (0..24)
            .map(|round| derived_port(&fingerprint, round, 1))
            .find(|&candidate| candidate != preferred_proxy)
    };
    if let Some(preferred_cc) = preferred_cc {
        // Probe both preferred ports and Linux host prerequisites in a single frozen
        // `check` payload to avoid redundant SSH logins in the common conflict-free path.
        match verified.check_ports(&[preferred_proxy, preferred_cc], cancelled) {
            Ok(()) => {
                return Ok(PortAllocation {
                    proxy_port: preferred_proxy,
                    cc_port: preferred_cc,
                    runtime_expected_proxy_port,
                    runtime_port_conflict: false,
                });
            }
            Err(code) if code == "portInUse" => {}
            Err(code) => return Err(code),
        }
    }
    resolve_port_pair(
        &fingerprint,
        local_port,
        runtime_expected_proxy_port,
        prefer_defaults,
        |candidate| match verified.check_ports(&[candidate], cancelled) {
            Ok(_) => Ok(true),
            Err(code) if code == "portInUse" => Ok(false),
            Err(code) => Err(code),
        },
    )
}

pub fn preview(request: &Request) -> BridgeResult<Summary> {
    preview_with_binding(request).map(|(summary, _)| summary)
}

fn preview_with_binding(request: &Request) -> BridgeResult<(Summary, Option<String>)> {
    let target = ssh::target(&request.target_id)?;
    if !target.available || target.compatibility != RemoteTargetCompatibility::Compatible {
        return Err(target
            .unavailable_reason
            .unwrap_or_else(|| "targetUnsupported".into()));
    }
    if request.proxy_port.is_none() && request.cc_port.is_none() {
        return Err("noCapability".into());
    }
    if request.proxy_port.is_some() && request.proxy_port == request.cc_port {
        return Err("portInUse".into());
    }
    let (proxy, bound_proxy_client_identity) = if let Some(remote_port) = request.proxy_port {
        let context = active::verified_snapshot().map_err(|_| "proxyUnavailable")?;
        port(remote_port)?;
        if context.revision != request.expected_revision {
            return Err("activeChanged".into());
        }
        let candidate = context.available_candidate().ok_or("proxyUnavailable")?;
        let local = plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
            .map_err(|_| "proxyUnavailable")?;
        if !listening(&local) {
            return Err("proxyUnavailable".into());
        }
        let bound_identity = candidate
            .client_identity
            .clone()
            .filter(|identity| !identity.is_empty());
        (Some(Endpoint { local, remote_port }), bound_identity)
    } else {
        (None, None)
    };
    let cc = if let Some(remote_port) = request.cc_port {
        port(remote_port)?;
        port(request.cc_local_port)?;
        let local = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: request.cc_local_port,
            protocol: ProxyProtocol::Http,
        };
        let _bound_cc = cc_service::verify_endpoint_for_connect(local.port)?;
        Some(Endpoint { local, remote_port })
    } else {
        None
    };
    // Authenticated relays must never expose their session credential to the
    // WebView. The managed terminal loads a private remote env file instead.
    let environment = String::new();
    let runtime_expected_proxy_port = runtime_expected_port(
        &target,
        proxy.as_ref().map(|endpoint| endpoint.local.protocol),
    );
    let runtime_proxy_match = runtime_proxy_match(runtime_expected_proxy_port, request.proxy_port);
    let mut summary = Summary {
        target: Some(target),
        proxy,
        runtime_expected_proxy_port,
        runtime_proxy_match,
        cc,
        environment,
        active_proxy_revision: request.proxy_port.map(|_| request.expected_revision),
        ..Summary::default()
    };
    sync_tool_states(&mut summary);
    Ok((summary, bound_proxy_client_identity))
}

pub(super) fn complete_interactive_check(auth: SshAuthState) {
    if let Ok(mut state) = lock() {
        state.reachable = true;
        state.ssh_auth = auth;
        state.summary.ssh_auth = auth;
    }
}

struct VerifiedInteractiveConnectPlan {
    summary: Box<Summary>,
    fingerprint: String,
    bound_proxy_client_identity: Option<String>,
    endpoints: Vec<(u16, String, u16)>,
    proxy_relay: Option<authenticated_relay::AuthenticatedRelay>,
    ai_relay: Option<authenticated_relay::AuthenticatedRelay>,
}

enum InteractiveConnectPlan {
    /// Fresh same-operation Linux platform verification succeeded (e.g. using a
    /// cached credential for this exact target fingerprint).
    VerifiedLinux(Box<VerifiedInteractiveConnectPlan>),
    /// Interactive authentication or host-key confirmation must complete via a
    /// platform-neutral `echo` command before positive Linux platform proof is
    /// acquired for this operation; never sends `-R` or Linux payloads upfront.
    VerifyPlatformFirst {
        fingerprint: String,
        bound_proxy_client_identity: Option<String>,
    },
}

fn relays_for(
    summary: &Summary,
) -> BridgeResult<(
    Option<authenticated_relay::AuthenticatedRelay>,
    Option<authenticated_relay::AuthenticatedRelay>,
)> {
    let ai_meta = summary.cc.as_ref().and_then(|endpoint| {
        let state = store().try_lock().ok()?;
        let obs = state.cc_service.current_observation()?;
        if obs.local_port == endpoint.local.port && obs.is_authorized_for_ai() {
            let contract_id = obs.contract_id?;
            Some(authenticated_relay::AiRouteMetadata {
                instance_id: obs.instance_id.clone(),
                install_identity: obs.install_identity.clone(),
                cc_service_revision: state.cc_service.published_ticket(),
                policy: ai_policy::AiRoutePolicy {
                    contract_id,
                    tool_scope: ai_policy::AiToolScope::all(),
                },
            })
        } else {
            None
        }
    });
    let ai = summary
        .cc
        .as_ref()
        .map(|endpoint| match ai_meta.clone() {
            Some(meta) => authenticated_relay::AuthenticatedRelay::start_ai_with_metadata(
                endpoint.local.clone(),
                meta,
            ),
            None => authenticated_relay::AuthenticatedRelay::start(
                endpoint.local.clone(),
                authenticated_relay::RelayMode::AiHttp,
            ),
        })
        .transpose()?;
    let ai_route = ai
        .as_ref()
        .zip(summary.cc.as_ref())
        .map(|(relay, endpoint)| relay.ai_route(endpoint.remote_port));
    let proxy = summary
        .proxy
        .as_ref()
        .map(|endpoint| {
            authenticated_relay::AuthenticatedRelay::start_with_ai_route(
                endpoint.local.clone(),
                authenticated_relay::RelayMode::General(endpoint.local.protocol),
                ai_route,
            )
        })
        .transpose()?;
    Ok((proxy, ai))
}

fn forwarding_endpoints(
    summary: &Summary,
    proxy_relay: Option<&authenticated_relay::AuthenticatedRelay>,
    ai_relay: Option<&authenticated_relay::AuthenticatedRelay>,
) -> BridgeResult<Vec<(u16, String, u16)>> {
    let mut endpoints = Vec::new();
    if let Some(endpoint) = summary.proxy.as_ref() {
        let relay = proxy_relay.ok_or("relayUnavailable")?;
        endpoints.push((endpoint.remote_port, "127.0.0.1".into(), relay.port()));
    }
    if let Some(endpoint) = summary.cc.as_ref() {
        let relay = ai_relay.ok_or("relayUnavailable")?;
        endpoints.push((endpoint.remote_port, "127.0.0.1".into(), relay.port()));
    }
    Ok(endpoints)
}

fn apply_session_environment(
    target_id: &str,
    summary: &Summary,
    session_id: Option<&str>,
) -> BridgeResult<()> {
    let Some(endpoint) = summary.proxy.as_ref() else {
        return Ok(());
    };
    let session_id = session_id.ok_or("relayUnavailable")?;
    ssh::remote(
        target_id,
        json!({
            "operation": "session-env-apply",
            "sessionId": session_id,
            "port": endpoint.remote_port,
            "protocol": endpoint.local.protocol,
        }),
    )?;
    Ok(())
}

fn remove_session_environment(target_id: &str, session_id: &str) -> BridgeResult<()> {
    ssh::remote(
        target_id,
        json!({
            "operation": "session-env-remove",
            "sessionId": session_id,
        }),
    )?;
    Ok(())
}

fn apply_post_connect_environment(
    target_id: &str,
    summary: &Summary,
    session_id: Option<&str>,
    generation: u64,
    fingerprint: Option<&str>,
) -> BridgeResult<()> {
    let _operation = crate::desktop::updates::bridge_operation()?;
    let session_id = session_id.ok_or("relayUnavailable")?;
    let fingerprint = fingerprint.ok_or("sshConfigChanged")?;
    if ssh::fingerprint(target_id)? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    let write_permit = {
        let mut state = lock()?;
        if is_stopping()
            || state.recovery_in_flight
            || state.connection_generation != generation
            || state.child.is_none()
            || state
                .summary
                .target
                .as_ref()
                .map(|target| target.id.as_str())
                != Some(target_id)
            || state.target_fingerprint.as_deref() != Some(fingerprint)
            || state.proxy_relay.as_ref().map(|relay| relay.session_id()) != Some(session_id)
            || state.summary.proxy.is_none()
            || state.environment_write.is_some()
        {
            return Err("bridgeUnavailable".into());
        }
        let permit = acquire_active_write_permit_locked(
            &state,
            session_ops::SessionOpKind::SessionEnvApply,
        )?;
        state.environment_write = Some(session_id.into());
        permit
    };

    if write_permit.check_active().is_err() {
        if let Ok(mut state) = lock() {
            if state.environment_write.as_deref() == Some(session_id) {
                state.environment_write = None;
            }
        }
        return Err("operationCancelled".into());
    }
    let result = apply_session_environment(target_id, summary, Some(session_id));
    let retired = {
        let mut state = lock()?;
        if state.environment_write.as_deref() == Some(session_id) {
            state.environment_write = None;
            false
        } else {
            true
        }
    };
    if retired {
        // Disconnect transferred cleanup to this operation. An error receipt may
        // have arrived after the remote file was committed, so still remove it.
        let cleanup = ssh::fingerprint(target_id).and_then(|current| {
            if current != fingerprint {
                return Err("sshConfigChanged".into());
            }
            remove_session_environment(target_id, session_id)
        });
        if let Err(code) = cleanup {
            logging::record(&events::BridgeEvent {
                timestamp: observations::timestamp(),
                level: events::Level::Warning,
                component: EventComponent::SessionEnvironment,
                action: EventAction::Disconnect,
                outcome: EventOutcome::Warning,
                error_code: Some(ErrorCategory::from_code(&code)),
                duration_ms: None,
            });
            return Err(code);
        }
    }
    result
}

enum PostConnectResult {
    ToolDiscovery(
        BridgeResult<tool_discovery::RemoteToolDiscoverySnapshot>,
        PhaseTiming,
    ),
    Environment(BridgeResult<()>, PhaseTiming),
    Vscode(BridgeResult<()>, PhaseTiming),
}

fn prepare_post_connect(summary: &mut Summary) {
    summary.tool_installations = tool_adapter::unknown_installations();
    for tool in &mut summary.tool_installations {
        tool.state = tool_adapter::RemoteToolInstallState::Checking;
        tool.extension_state = tool_adapter::RemoteToolInstallState::Checking;
    }
    summary.post_connect_status = PostConnectStatus::Preparing;
    summary.session_environment_state = if summary.proxy.is_some() {
        RuntimeState::Preparing
    } else {
        RuntimeState::Ready
    };
    summary.vscode_state = if summary
        .target
        .as_ref()
        .is_some_and(|target| target.can_open_vscode)
        && should_apply_vscode_network(summary.vscode_network_policy, summary.proxy.as_ref())
    {
        RuntimeState::Preparing
    } else {
        RuntimeState::Ready
    };
    let tool_state = if summary.cc.is_some() {
        RuntimeState::Preparing
    } else {
        RuntimeState::Ready
    };
    summary.codex_state = tool_state;
    summary.claude_state = tool_state;
    // Skill discovery and sync use their own monitored transaction and never
    // gate transport readiness.
    summary.skills_state = RuntimeState::Ready;
    summary.post_connect_error = None;
}

fn start_post_connect(generation: u64) {
    if is_stopping() {
        return;
    }
    start_auto_proxy_test(generation);
    std::thread::spawn(move || {
        let post_connect_started = Instant::now();
        let job = {
            let Ok(state) = lock() else {
                return;
            };
            if is_stopping() || state.connection_generation != generation || state.child.is_none() {
                return;
            }
            let Some(target_id) = state
                .summary
                .target
                .as_ref()
                .map(|target| target.id.clone())
            else {
                return;
            };
            (
                target_id,
                state.summary.clone(),
                state
                    .proxy_relay
                    .as_ref()
                    .map(|relay| relay.session_id().to_owned()),
                state
                    .ai_relay
                    .as_ref()
                    .or(state.proxy_relay.as_ref())
                    .map(|relay| relay.session_id().to_owned()),
                state.target_fingerprint.clone(),
            )
        };
        let (target_id, summary, proxy_session, vscode_session, fingerprint) = job;
        let (sender, receiver) = std::sync::mpsc::channel();
        {
            let discovery_sender = sender.clone();
            let discovery_target = target_id.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                let result = discover_tools_for_generation(discovery_target, Some(generation));
                let entry = timing("remoteTools.discovery", started, result.is_ok());
                let _ = discovery_sender.send(PostConnectResult::ToolDiscovery(result, entry));
            });
            if summary.proxy.is_some() {
                let sender = sender.clone();
                let target_id = target_id.clone();
                let summary = summary.clone();
                let proxy_session = proxy_session.clone();
                let fingerprint = fingerprint.clone();
                std::thread::spawn(move || {
                    let started = Instant::now();
                    let result = apply_post_connect_environment(
                        &target_id,
                        &summary,
                        proxy_session.as_deref(),
                        generation,
                        fingerprint.as_deref(),
                    );
                    let _ = sender.send(PostConnectResult::Environment(
                        result.clone(),
                        timing("sessionEnv.apply", started, result.is_ok()),
                    ));
                });
            }
            if summary
                .target
                .as_ref()
                .is_some_and(|target| target.can_open_vscode)
            {
                let sender = sender.clone();
                let target_id = target_id.clone();
                let vscode_session = vscode_session.clone();
                let fingerprint = fingerprint.clone();
                let proxy = summary.proxy.clone();
                std::thread::spawn(move || {
                    let started = Instant::now();
                    let result = match (vscode_session.as_deref(), fingerprint.as_deref()) {
                        (Some(session_id), Some(fingerprint)) => {
                            refresh_owned_vscode_network_for_generation(
                                &target_id,
                                session_id,
                                fingerprint,
                                proxy.as_ref(),
                                generation,
                            )
                        }
                        _ => Err("relayUnavailable".into()),
                    };
                    let _ = sender.send(PostConnectResult::Vscode(
                        result.clone(),
                        timing("vscodeNetwork.refresh", started, result.is_ok()),
                    ));
                });
            }
        }
        drop(sender);

        for result in receiver {
            let Ok(mut state) = lock() else {
                return;
            };
            if state.connection_generation != generation || state.child.is_none() {
                return;
            }
            match result {
                PostConnectResult::ToolDiscovery(result, entry) => {
                    // CLI states are observations, not bridge or configuration failures.
                    if result.is_err() {
                        state
                            .summary
                            .post_connect_error
                            .get_or_insert_with(|| "remoteUnsupported".into());
                    }
                    state.summary.timings.push(entry);
                }
                PostConnectResult::Environment(result, entry) => {
                    state.events.push(
                        EventComponent::SessionEnvironment,
                        EventAction::EnvironmentSetup,
                        if result.is_ok() {
                            EventOutcome::Success
                        } else {
                            EventOutcome::Failed
                        },
                        result
                            .as_ref()
                            .err()
                            .map(|code| ErrorCategory::from_code(code)),
                        Some(entry.duration_ms),
                    );
                    state.summary.session_environment_state = if result.is_ok() {
                        RuntimeState::Ready
                    } else {
                        RuntimeState::Warning
                    };
                    if let Err(code) = result {
                        state.summary.post_connect_error.get_or_insert(code);
                    }
                    state.summary.timings.push(entry);
                }
                PostConnectResult::Vscode(result, entry) => {
                    state.events.push(
                        EventComponent::Vscode,
                        EventAction::VscodeSetup,
                        if result.is_ok() {
                            EventOutcome::Success
                        } else {
                            EventOutcome::Failed
                        },
                        result
                            .as_ref()
                            .err()
                            .map(|code| ErrorCategory::from_code(code)),
                        Some(entry.duration_ms),
                    );
                    state.summary.vscode_state = if result.is_ok() {
                        RuntimeState::Ready
                    } else {
                        RuntimeState::Warning
                    };
                    if let Err(code) = result {
                        state.summary.post_connect_error.get_or_insert(code);
                    }
                    state.summary.timings.push(entry);
                }
            }
        }

        if let Ok(mut state) = lock() {
            if state.connection_generation != generation || state.child.is_none() {
                return;
            }
            let warning = [
                state.summary.session_environment_state,
                state.summary.vscode_state,
                state.summary.codex_state,
                state.summary.claude_state,
                state.summary.skills_state,
            ]
            .into_iter()
            .any(|value| value == RuntimeState::Warning);
            state.summary.post_connect_status = if warning {
                PostConnectStatus::Partial
            } else {
                PostConnectStatus::Ready
            };
            state
                .summary
                .timings
                .push(timing("postConnect.total", post_connect_started, !warning));
        }
    });
}

pub(super) const FORWARD_VERIFY_BUDGET: Duration = Duration::from_secs(10);
const FORWARD_VERIFY_BACKOFF_MS: [u64; 6] = [400, 600, 800, 1000, 1200, 1500];

pub(super) struct InteractiveConnectCompletion {
    pub request: Request,
    pub summary: Summary,
    pub fingerprint: String,
    pub bound_proxy_client_identity: Option<String>,
    pub process: Box<dyn ssh::ManagedSsh>,
    pub auth: SshAuthState,
    pub password: Option<credential_cache::ProtectedPassword>,
    pub auth_duration_ms: u64,
    pub core_duration_ms: u64,
    pub proxy_relay: Option<authenticated_relay::AuthenticatedRelay>,
    pub ai_relay: Option<authenticated_relay::AuthenticatedRelay>,
}

fn verify_forwarded_ports_until(
    verified: &ssh::VerifiedLinuxTarget,
    child: &mut ssh::OwnedChild,
    ports: &[u16],
    deadline: Instant,
    mut check_active: impl FnMut() -> BridgeResult<()>,
    cancel: &std::sync::atomic::AtomicBool,
) -> BridgeResult<()> {
    let mut last_verify_error: Option<String> = None;
    for delay_ms in FORWARD_VERIFY_BACKOFF_MS {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step_deadline = (now + Duration::from_millis(delay_ms)).min(deadline);
        while Instant::now() < step_deadline {
            check_active()?;
            if child
                .child
                .try_wait()
                .map_err(|_| "processFailed")?
                .is_some()
            {
                return Err(child.classify_exit_error("forwardDenied", verified.host_key_policy()));
            }
            let remaining = step_deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(40)));
        }
        check_active()?;
        if child
            .child
            .try_wait()
            .map_err(|_| "processFailed")?
            .is_some()
        {
            return Err(child.classify_exit_error("forwardDenied", verified.host_key_policy()));
        }
        if Instant::now() >= deadline {
            break;
        }
        match verified.verify_ports_before(ports, deadline, Some(cancel)) {
            Ok(()) => return Ok(()),
            Err(code)
                if matches!(
                    code.as_str(),
                    "unsafeBinding"
                        | "sshAuth"
                        | "hostKey"
                        | "hostKeyStrict"
                        | "hostKeyChanged"
                        | "operationCancelled"
                        | "sshConfigChanged"
                ) =>
            {
                return Err(code);
            }
            Err(code) => {
                last_verify_error = Some(code);
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    if child
        .child
        .try_wait()
        .map_err(|_| "processFailed")?
        .is_some()
    {
        return Err(child.classify_exit_error("forwardDenied", verified.host_key_policy()));
    }
    Err(last_verify_error.unwrap_or_else(|| "forwardDenied".into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractiveConnectStage {
    VerifiedLinux,
    VerifyPlatformFirst,
}

fn decide_interactive_connect_stage<F>(
    advisory_platform: Option<TargetPlatform>,
    has_cached_password: bool,
    verify_non_interactive: F,
) -> BridgeResult<InteractiveConnectStage>
where
    F: FnOnce() -> BridgeResult<()>,
{
    // Advisory UI platform cache may only fail-fast on known non-Linux targets;
    // it must NEVER substitute for fresh same-operation Linux verification.
    match advisory_platform {
        Some(TargetPlatform::Windows) => return Err("windowsBridgeUnavailable".into()),
        Some(TargetPlatform::Unsupported) => return Err("remoteUnsupported".into()),
        _ => {}
    }
    if has_cached_password {
        match verify_non_interactive() {
            Ok(()) => return Ok(InteractiveConnectStage::VerifiedLinux),
            Err(code) if matches!(code.as_str(), "sshAuth" | "hostKey") => {}
            Err(code) => return Err(code),
        }
    }
    Ok(InteractiveConnectStage::VerifyPlatformFirst)
}

fn prepare_interactive_connect(request: &Request) -> BridgeResult<InteractiveConnectPlan> {
    let started = Instant::now();
    {
        let mut state = lock()?;
        if state.has_active_transport() || state.connect_cancel.is_some() {
            return Err("alreadyConnected".into());
        }
        require_drained_relays(&mut state)?;
    }
    let fingerprint = ssh::fingerprint(&request.target_id)?;
    let advisory_platform = ssh::verified_platform(&request.target_id, &fingerprint);
    let has_cached_password = credential_cache::contains(&fingerprint);
    // Validate advisory platform rejection before spending any local proxy scan.
    if matches!(
        advisory_platform,
        Some(TargetPlatform::Windows | TargetPlatform::Unsupported)
    ) {
        decide_interactive_connect_stage(advisory_platform, false, || Ok(()))?;
    }
    if request.proxy_port.is_some() {
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
    }
    let (mut summary, bound_proxy_client_identity) = preview_with_binding(request)?;
    let stage = decide_interactive_connect_stage(advisory_platform, has_cached_password, || {
        ssh::VerifiedLinuxTarget::verify(&request.target_id, &fingerprint, None).map(|_| ())
    })?;
    match stage {
        InteractiveConnectStage::VerifiedLinux => {
            let (proxy_relay, ai_relay) = relays_for(&summary)?;
            let endpoints =
                forwarding_endpoints(&summary, proxy_relay.as_ref(), ai_relay.as_ref())?;
            summary
                .timings
                .push(timing("bridge.prepare", started, true));
            Ok(InteractiveConnectPlan::VerifiedLinux(Box::new(
                VerifiedInteractiveConnectPlan {
                    summary: Box::new(summary),
                    fingerprint,
                    bound_proxy_client_identity,
                    endpoints,
                    proxy_relay,
                    ai_relay,
                },
            )))
        }
        InteractiveConnectStage::VerifyPlatformFirst => {
            Ok(InteractiveConnectPlan::VerifyPlatformFirst {
                fingerprint,
                bound_proxy_client_identity,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn establish_verified_interactive_connect(
    id: &str,
    request: Request,
    fingerprint: String,
    expected_proxy_client_identity: Option<String>,
    verified_target: ssh::VerifiedLinuxTarget,
    auth: SshAuthState,
    password: Option<credential_cache::ProtectedPassword>,
    auth_duration_ms: u64,
    cancel: &std::sync::atomic::AtomicBool,
) -> BridgeResult<Summary> {
    let core_started = Instant::now();
    let check_active = || {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err("operationCancelled".into());
        }
        ensure_interactive_connect(id)
    };
    check_active()?;
    if ssh::fingerprint_cancellable(&request.target_id, Some(cancel))? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    if request.proxy_port.is_some() {
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
    }
    let (mut summary, bound_proxy_client_identity) = preview_with_binding(&request)?;
    if request.proxy_port.is_some() && bound_proxy_client_identity != expected_proxy_client_identity
    {
        return Err("activeChanged".into());
    }
    let ports: Vec<_> = summary
        .proxy
        .iter()
        .chain(&summary.cc)
        .map(|endpoint| endpoint.remote_port)
        .collect();
    let port_check_started = Instant::now();
    verified_target.check_ports_before(
        &ports,
        Instant::now() + Duration::from_secs(25),
        Some(cancel),
    )?;
    summary
        .timings
        .push(timing("bridge.portCheck", port_check_started, true));
    check_active()?;
    let (proxy_relay, ai_relay) = relays_for(&summary)?;
    let endpoints = forwarding_endpoints(&summary, proxy_relay.as_ref(), ai_relay.as_ref())?;
    let forward_started = Instant::now();
    let mut child = verified_target.spawn_tunnel(&endpoints, Some(cancel))?;
    summary
        .timings
        .push(timing("bridge.tunnelStart", forward_started, true));
    verify_forwarded_ports_until(
        &verified_target,
        &mut child,
        &ports,
        Instant::now() + FORWARD_VERIFY_BUDGET,
        check_active,
        cancel,
    )?;
    if ssh::fingerprint_cancellable(&request.target_id, Some(cancel))? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    let core_duration_ms = core_started
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    complete_interactive_connect(
        id,
        InteractiveConnectCompletion {
            request,
            summary,
            fingerprint,
            bound_proxy_client_identity,
            process: Box::new(child),
            auth,
            password,
            auth_duration_ms,
            core_duration_ms,
            proxy_relay,
            ai_relay,
        },
    )
}

pub(super) fn mark_interactive_connecting(id: &str) -> BridgeResult<()> {
    let mut state = lock()?;
    if is_stopping() {
        return Err("bridgeUnavailable".into());
    }
    if state.recovery_in_flight {
        return Err("restoreInProgress".into());
    }
    if state.has_active_transport() || state.connect_cancel.is_some() {
        return Err("alreadyConnected".into());
    }
    reconnect::cancel(&mut state);
    require_drained_relays(&mut state)?;
    if store()
        .ops
        .is_generation_frozen(state.connection_generation)
    {
        state.connection_generation = state.connection_generation.wrapping_add(1);
    }
    state.interactive_connect = Some(id.into());
    state.disabled_tools.clear();
    state.pending = None;
    state.extension_pending = None;
    state.summary.status = Status::Connecting;
    state.summary.error = None;
    state.connect_started_at = Some(Instant::now());
    state.events.clear();
    state.events.push(
        EventComponent::Ssh,
        EventAction::Connect,
        EventOutcome::Started,
        None,
        None,
    );
    Ok(())
}

fn check_interactive_connect(state: &Store, id: &str) -> BridgeResult<()> {
    if is_stopping() || state.interactive_connect.as_deref() != Some(id) {
        return Err("sshAuthSessionMissing".into());
    }
    Ok(())
}

pub(super) fn ensure_interactive_connect(id: &str) -> BridgeResult<()> {
    let state = lock()?;
    check_interactive_connect(&state, id)
}

pub(super) fn cancel_interactive_connect(id: &str, cached_target: Option<&str>) -> bool {
    if let Ok(mut state) = lock() {
        if state.interactive_connect.as_deref() == Some(id) {
            state.interactive_connect = None;
            state.connect_started_at = None;
            state.summary.status = Status::Disconnected;
            state.summary.error = None;
            if let Some(fingerprint) = cached_target {
                credential_cache::clear_if_matches(fingerprint);
            }
            return true;
        }
    }
    false
}

pub(super) fn complete_interactive_connect(
    id: &str,
    completion: InteractiveConnectCompletion,
) -> BridgeResult<Summary> {
    ensure_interactive_connect(id)?;
    let InteractiveConnectCompletion {
        request,
        mut summary,
        fingerprint,
        bound_proxy_client_identity,
        process,
        mut auth,
        password,
        auth_duration_ms,
        core_duration_ms,
        proxy_relay,
        ai_relay,
    } = completion;
    if ssh::fingerprint(&request.target_id)? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    if request.proxy_port.is_some() {
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
        verify_bound_proxy_context(
            request.expected_revision,
            summary.proxy.as_ref().map(|endpoint| &endpoint.local),
            bound_proxy_client_identity.as_deref(),
        )?;
        let (_, rechecked_identity) = preview_with_binding(&request)?;
        if rechecked_identity != bound_proxy_client_identity {
            return Err("activeChanged".into());
        }
    }
    summary.target_platform = Some(TargetPlatform::Linux);
    summary.status = Status::Connected;
    summary.proxy_status = summary.proxy.as_ref().map(|_| Status::Connected);
    summary.cc_status = summary.cc.as_ref().map(|_| Status::Connected);
    summary.timings.push(PhaseTiming {
        phase: "ssh.authenticate".into(),
        duration_ms: auth_duration_ms,
        outcome: "success".into(),
    });
    summary.timings.push(PhaseTiming {
        phase: "coreBridge.total".into(),
        duration_ms: core_duration_ms,
        outcome: "success".into(),
    });
    summary.timings.push(PhaseTiming {
        phase: "bridge.forwardReady".into(),
        duration_ms: core_duration_ms,
        outcome: "success".into(),
    });
    prepare_post_connect(&mut summary);
    let mut state = lock()?;
    check_interactive_connect(&state, id)?;
    require_drained_relays(&mut state)?;
    if let Some(password) = password {
        credential_cache::store(fingerprint.clone(), password)?;
    }
    auth.password_stored = credential_cache::contains(&fingerprint);
    summary.ssh_auth = auth;
    state.interactive_connect = None;
    if let Some(started) = state.connect_started_at.take() {
        summary.timings.push(timing("bridge.total", started, true));
    }
    state.bound_proxy_client_identity = bound_proxy_client_identity;
    summary.route_generation = proxy_relay
        .as_ref()
        .map(authenticated_relay::AuthenticatedRelay::route_generation);
    summary.ai_route_generation = ai_relay
        .as_ref()
        .map(authenticated_relay::AuthenticatedRelay::route_generation);
    summary.network_migration_state = summary.proxy.as_ref().map(|_| NetworkMigrationState::Idle);
    summary.network_migration_candidate = None;
    summary.ai_migration_state = summary.cc.as_ref().map(|_| AiMigrationState::Idle);
    summary.ai_migration_candidate = None;
    state.network_migration_state = NetworkMigrationState::Idle;
    state.migration_in_flight = None;
    state.ai_migration_state = AiMigrationState::Idle;
    state.ai_migration_in_flight = None;
    state.bound_cc_instance = summary.cc.as_ref().and_then(|cc| {
        let rev = state.cc_service.published_ticket();
        state
            .cc_service
            .current_observation()
            .filter(|obs| obs.local_port == cc.local.port)
            .and_then(|obs| obs.to_bound_instance(rev, rev))
    });
    state.summary = summary;
    state.last_request = Some(request);
    state.proxy_status = Status::Connected;
    state.cc_status = Status::Connected;
    state.child = Some(process);
    state.proxy_relay = proxy_relay;
    state.ai_relay = ai_relay;
    state.reachable = true;
    state.target_fingerprint = Some(fingerprint);
    state.vscode_bootstrap_pending = false;
    state.ssh_auth = auth;
    state.events.push(
        EventComponent::Ssh,
        EventAction::Connect,
        EventOutcome::Success,
        None,
        Some(core_duration_ms),
    );
    let generation = state.connection_generation;
    let snapshot = exposed_state_summary(&state);
    drop(state);
    start_post_connect(generation);
    Ok(snapshot)
}

#[allow(clippy::large_enum_variant)]
enum ConnectAttemptOutcome {
    Linux {
        summary: Box<Summary>,
        fingerprint: String,
        bound_proxy_client_identity: Option<String>,
        child: ssh::OwnedChild,
        proxy_relay: Option<authenticated_relay::AuthenticatedRelay>,
        ai_relay: Option<authenticated_relay::AuthenticatedRelay>,
        auth: SshAuthState,
    },
    #[cfg(windows)]
    Windows {
        summary: Box<Summary>,
        fingerprint: String,
        bound_proxy_client_identity: Option<String>,
        staged: Box<target_os::windows_bridge::transport::StagedWindowsSession>,
    },
}

fn check_connect_still_active(
    generation: u64,
    cancel: &std::sync::atomic::AtomicBool,
) -> BridgeResult<()> {
    if is_stopping() || cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err("operationCancelled".into());
    }
    let state = lock()?;
    if state.connection_generation != generation {
        return Err("operationCancelled".into());
    }
    Ok(())
}

pub fn connect(request: Request, confirmed: bool) -> BridgeResult<Summary> {
    if !confirmed {
        return Err("confirmationRequired".into());
    }
    let _operation = crate::desktop::updates::bridge_operation()?;
    if request.proxy_port.is_some() {
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
    }
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connect_started = Instant::now();
    // Claim the connection slot under a short Store lock, then release Store
    // BEFORE running any slow SSH/authority/network I/O so disconnect, cancel,
    // tray/status reads, and shutdown never block on Store lock.
    let generation = {
        let mut state = lock()?;
        if is_stopping() {
            return Err("bridgeUnavailable".into());
        }
        if state.recovery_in_flight {
            return Err("restoreInProgress".into());
        }
        if state.has_active_transport()
            || state.connect_cancel.is_some()
            || state.interactive_connect.is_some()
        {
            return Err("alreadyConnected".into());
        }
        reconnect::cancel(&mut state);
        require_drained_relays(&mut state)?;
        if store()
            .ops
            .is_generation_frozen(state.connection_generation)
        {
            state.connection_generation = state.connection_generation.wrapping_add(1);
        }
        state.disabled_tools.clear();
        state.pending = None;
        state.extension_pending = None;
        state.connect_cancel = Some(std::sync::Arc::clone(&cancel));
        state.connect_started_at = Some(connect_started);
        state.summary.status = Status::Connecting;
        state.summary.error = None;
        state.events.clear();
        state.events.push(
            EventComponent::Ssh,
            EventAction::Connect,
            EventOutcome::Started,
            None,
            None,
        );
        state.connection_generation
    };

    let attempt: BridgeResult<ConnectAttemptOutcome> = (|| {
        check_connect_still_active(generation, &cancel)?;
        let fingerprint = ssh::fingerprint_cancellable(&request.target_id, Some(&cancel))?;
        let (mut next, bound_proxy_client_identity) = preview_with_binding(&request)?;
        check_connect_still_active(generation, &cancel)?;

        let verified_linux = match ssh::VerifiedLinuxTarget::verify(
            &request.target_id,
            &fingerprint,
            Some(std::sync::Arc::clone(&cancel)),
        ) {
            Ok(verified) => Some(verified),
            #[cfg(windows)]
            Err(code) if code == "windowsBridgeUnavailable" || code == "remoteUnsupported" => {
                let probe = ssh::probe_with_login_cancellable(
                    request.target_id.clone(),
                    None,
                    Some(std::sync::Arc::clone(&cancel)),
                )?;
                if probe.platform == TargetPlatform::Windows {
                    let ai_plan = if let Some(cc_endpoint) = next.cc.as_ref() {
                        let meta = {
                            let state = store().lock().map_err(|_| "stateUnavailable")?;
                            let obs = state
                                .cc_service
                                .current_observation()
                                .filter(|obs| {
                                    obs.local_port == cc_endpoint.local.port
                                        && obs.is_authorized_for_ai()
                                })
                                .ok_or("ccUnavailable")?;
                            let contract_id = obs.contract_id.ok_or("ccUnavailable")?;
                            authenticated_relay::AiRouteMetadata {
                                instance_id: obs.instance_id.clone(),
                                install_identity: obs.install_identity.clone(),
                                cc_service_revision: state.cc_service.published_ticket(),
                                policy: ai_policy::AiRoutePolicy {
                                    contract_id,
                                    tool_scope: ai_policy::AiToolScope::all(),
                                },
                            }
                        };
                        Some(target_os::windows_bridge::transport::WindowsAiPlanInput {
                            remote_ai_port: cc_endpoint.remote_port,
                            local_cc_upstream: cc_endpoint.local.clone(),
                            metadata: meta,
                        })
                    } else {
                        None
                    };
                    let plan = match (request.proxy_port, ai_plan) {
                        (Some(remote_proxy_port), None) => {
                            target_os::windows_bridge::transport::WindowsCapabilityPlan::NetworkOnly {
                                remote_proxy_port,
                                expected_proxy_revision: request.expected_revision,
                            }
                        }
                        (None, Some(ai)) => {
                            target_os::windows_bridge::transport::WindowsCapabilityPlan::AiOnly {
                                ai,
                            }
                        }
                        (Some(remote_proxy_port), Some(ai)) => {
                            target_os::windows_bridge::transport::WindowsCapabilityPlan::Both {
                                remote_proxy_port,
                                expected_proxy_revision: request.expected_revision,
                                ai,
                            }
                        }
                        (None, None) => return Err("noCapability".into()),
                    };
                    let staged =
                        target_os::windows_bridge::transport::establish_windows_bridge_with_plan(
                            &request.target_id,
                            generation,
                            plan,
                            &probe.windows_probe,
                            Some(cancel.as_ref()),
                        )?;
                    check_connect_still_active(generation, &cancel)?;
                    if ssh::fingerprint_cancellable(&request.target_id, Some(&cancel))?
                        != staged.target_fingerprint()
                    {
                        return Err("sshConfigChanged".into());
                    }
                    if request.proxy_port.is_some() {
                        verify_bound_proxy_context(
                            request.expected_revision,
                            staged.bound_proxy_endpoint(),
                            staged.bound_proxy_client_identity(),
                        )?;
                        let (_, rechecked_identity) = preview_with_binding(&request)?;
                        if rechecked_identity != bound_proxy_client_identity {
                            return Err("activeChanged".into());
                        }
                    }
                    next.target_platform = Some(TargetPlatform::Windows);
                    next.status = Status::Connected;
                    next.proxy_status = next.proxy.as_ref().map(|_| Status::Connected);
                    next.cc_status = next.cc.as_ref().map(|_| Status::Connected);
                    next.post_connect_status = PostConnectStatus::Ready;
                    next.session_environment_state = RuntimeState::Ready;
                    next.vscode_state = RuntimeState::Ready;
                    next.codex_state = RuntimeState::Ready;
                    next.claude_state = RuntimeState::Ready;
                    next.skills_state = RuntimeState::Ready;
                    // DF-CLOSE-06: Explicitly mark Linux remote CLI/extension automation unsupported
                    // on Windows targets so callers never mistake Windows targets for Linux helpers.
                    next.tool_installations = tool_adapter::unknown_installations()
                        .into_iter()
                        .map(|mut tool| {
                            tool.state = tool_adapter::RemoteToolInstallState::Unsupported;
                            tool.extension_state =
                                tool_adapter::RemoteToolInstallState::Unsupported;
                            tool
                        })
                        .collect();
                    next.timings
                        .push(timing("coreBridge.total", connect_started, true));
                    let fp = staged.target_fingerprint().to_owned();
                    return Ok(ConnectAttemptOutcome::Windows {
                        summary: Box::new(next),
                        fingerprint: fp,
                        bound_proxy_client_identity,
                        staged: Box::new(staged),
                    });
                }
                return Err(code);
            }
            Err(code) => return Err(code),
        };

        let verified_target = verified_linux.ok_or("remoteUnsupported")?;
        let ports: Vec<_> = next
            .proxy
            .iter()
            .chain(&next.cc)
            .map(|endpoint| endpoint.remote_port)
            .collect();
        let port_check_started = Instant::now();
        verified_target.check_ports(&ports, Some(&cancel))?;
        next.timings
            .push(timing("bridge.portCheck", port_check_started, true));
        let (proxy_relay, ai_relay) = relays_for(&next)?;
        let endpoints = forwarding_endpoints(&next, proxy_relay.as_ref(), ai_relay.as_ref())?;
        let forward_started = Instant::now();
        let mut child = verified_target.spawn_tunnel(&endpoints, Some(&cancel))?;
        next.timings
            .push(timing("bridge.tunnelStart", forward_started, true));
        verify_forwarded_ports_until(
            &verified_target,
            &mut child,
            &ports,
            Instant::now() + FORWARD_VERIFY_BUDGET,
            || check_connect_still_active(generation, &cancel),
            &cancel,
        )?;
        if ssh::fingerprint_cancellable(&request.target_id, Some(&cancel))? != fingerprint {
            return Err("sshConfigChanged".into());
        }
        // Recheck captured revision, endpoint, and bound client identity after the SSH handshake.
        if request.proxy_port.is_some() {
            verify_bound_proxy_context(
                request.expected_revision,
                next.proxy.as_ref().map(|endpoint| &endpoint.local),
                bound_proxy_client_identity.as_deref(),
            )?;
            let (_, rechecked_identity) = preview_with_binding(&request)?;
            if rechecked_identity != bound_proxy_client_identity {
                return Err("activeChanged".into());
            }
        }
        next.target_platform = Some(TargetPlatform::Linux);
        next.status = Status::Connected;
        next.proxy_status = next.proxy.as_ref().map(|_| Status::Connected);
        next.cc_status = next.cc.as_ref().map(|_| Status::Connected);
        next.timings
            .push(timing("bridge.forwardReady", forward_started, true));
        next.timings
            .push(timing("coreBridge.total", connect_started, true));
        prepare_post_connect(&mut next);
        let auth = SshAuthState {
            mode: SshAuthMode::NonInteractive,
            method: ssh::non_interactive_auth_method(&request.target_id),
            authenticated: true,
            password_stored: false,
        };
        Ok(ConnectAttemptOutcome::Linux {
            summary: Box::new(next),
            fingerprint,
            bound_proxy_client_identity,
            child,
            proxy_relay,
            ai_relay,
            auth,
        })
    })();

    let mut state = lock()?;
    let still_current = state.connection_generation == generation
        && !is_stopping()
        && !cancel.load(std::sync::atomic::Ordering::Acquire)
        && state
            .connect_cancel
            .as_ref()
            .is_some_and(|active| std::sync::Arc::ptr_eq(active, &cancel));
    if state
        .connect_cancel
        .as_ref()
        .is_some_and(|active| std::sync::Arc::ptr_eq(active, &cancel))
    {
        state.connect_cancel = None;
        state.connect_started_at = None;
    }
    if !still_current {
        // Disconnect or shutdown invalidated this attempt while I/O was in flight.
        // Dropping `attempt` closes any staged child/relays/frozen resources.
        drop(attempt);
        return Err("operationCancelled".into());
    }

    let mut run_linux_post_connect = false;
    let result: BridgeResult<Summary> = match attempt {
        Ok(ConnectAttemptOutcome::Linux {
            summary,
            fingerprint,
            bound_proxy_client_identity,
            child,
            proxy_relay,
            ai_relay,
            auth,
        }) => {
            if let Err(code) = require_drained_relays(&mut state) {
                Err(code)
            } else {
                state.bound_proxy_client_identity = bound_proxy_client_identity;
                let mut summary = *summary;
                summary.route_generation = proxy_relay
                    .as_ref()
                    .map(authenticated_relay::AuthenticatedRelay::route_generation);
                summary.ai_route_generation = ai_relay
                    .as_ref()
                    .map(authenticated_relay::AuthenticatedRelay::route_generation);
                summary.network_migration_state =
                    summary.proxy.as_ref().map(|_| NetworkMigrationState::Idle);
                summary.network_migration_candidate = None;
                summary.ai_migration_state = summary.cc.as_ref().map(|_| AiMigrationState::Idle);
                summary.ai_migration_candidate = None;
                state.network_migration_state = NetworkMigrationState::Idle;
                state.migration_in_flight = None;
                state.ai_migration_state = AiMigrationState::Idle;
                state.ai_migration_in_flight = None;
                state.bound_cc_instance = summary.cc.as_ref().and_then(|cc| {
                    let rev = state.cc_service.published_ticket();
                    state
                        .cc_service
                        .current_observation()
                        .filter(|obs| obs.local_port == cc.local.port)
                        .and_then(|obs| obs.to_bound_instance(rev, rev))
                });
                state.summary = summary;
                state.last_request = Some(request.clone());
                state.proxy_status = Status::Connected;
                state.cc_status = Status::Connected;
                state.child = Some(Box::new(child));
                state.proxy_relay = proxy_relay;
                state.ai_relay = ai_relay;
                state.ssh_auth = auth;
                state.summary.ssh_auth = auth;
                state.reachable = true;
                state.target_fingerprint = Some(fingerprint);
                state.vscode_bootstrap_pending = false;
                run_linux_post_connect = true;
                Ok(exposed_state_summary(&state))
            }
        }
        #[cfg(windows)]
        Ok(ConnectAttemptOutcome::Windows {
            mut summary,
            fingerprint,
            bound_proxy_client_identity,
            staged,
        }) => {
            if let Err(code) = require_drained_relays(&mut state) {
                Err(code)
            } else {
                match staged.activate() {
                    Ok(owner) => {
                        summary.windows_bridge = Some(owner.view());
                        summary.route_generation = owner
                            .has_network_lane()
                            .then(|| owner.current_route_generation());
                        summary.ai_route_generation = owner.ai_route_generation();
                        summary.network_migration_state =
                            summary.proxy.as_ref().map(|_| NetworkMigrationState::Idle);
                        summary.network_migration_candidate = None;
                        summary.ai_migration_state =
                            summary.cc.as_ref().map(|_| AiMigrationState::Idle);
                        summary.ai_migration_candidate = None;
                        state.network_migration_state = NetworkMigrationState::Idle;
                        state.migration_in_flight = None;
                        state.ai_migration_state = AiMigrationState::Idle;
                        state.ai_migration_in_flight = None;
                        state.bound_cc_instance = summary.cc.as_ref().and_then(|cc| {
                            let rev = state.cc_service.published_ticket();
                            state
                                .cc_service
                                .current_observation()
                                .filter(|obs| obs.local_port == cc.local.port)
                                .and_then(|obs| obs.to_bound_instance(rev, rev))
                        });
                        state.bound_proxy_client_identity = bound_proxy_client_identity;
                        let has_proxy = summary.proxy.is_some();
                        let has_cc = summary.cc.is_some();
                        state.summary = *summary;
                        state.last_request = Some(request.clone());
                        state.proxy_status = if has_proxy {
                            Status::Connected
                        } else {
                            Status::Disconnected
                        };
                        state.cc_status = if has_cc {
                            Status::Connected
                        } else {
                            Status::Disconnected
                        };
                        state.windows_session = Some(owner);
                        state.ssh_auth = SshAuthState {
                            mode: SshAuthMode::NonInteractive,
                            method: SshAuthMethod::IdentityFile,
                            authenticated: true,
                            password_stored: false,
                        };
                        state.summary.ssh_auth = state.ssh_auth;
                        state.reachable = true;
                        state.target_fingerprint = Some(fingerprint);
                        Ok(exposed_state_summary(&state))
                    }
                    Err(code) => Err(code),
                }
            }
        }
        Err(code) => Err(code),
    };

    if let Err(code) = &result {
        state.summary.status = Status::Error;
        state.summary.error = Some(code.clone());
    }
    record_result(
        &mut state,
        EventComponent::Ssh,
        EventAction::Connect,
        &result,
        connect_started,
    );
    let generation = state.connection_generation;
    drop(state);
    if run_linux_post_connect {
        start_post_connect(generation);
    }
    result
}
pub fn disconnect(confirmed: bool) -> BridgeResult<Summary> {
    let deadline = Instant::now() + authenticated_relay::SHUTDOWN_BUDGET;
    let outcome = disconnect_inner_at(confirmed, false, deadline, true)?;
    Ok(outcome.summary)
}

struct DisconnectCleanupOutcome {
    summary: Summary,
    data_plane_error: Option<String>,
    cleanup_warnings: Vec<String>,
    uncertain_inflight_ops: Vec<String>,
    disconnect_generation: u64,
    target_fingerprint: Option<String>,
}

/// Core data-plane shutdown shared by plain `disconnect` and 5-stage
/// `disconnect_with_mode` (DF-CLOSE-01 / R-06):
/// - Freezes the departing generation in `store().ops` BEFORE cutting off the
///   data plane and waits boundedly within the shared absolute `deadline` for
///   in-flight remote writes to drain.
/// - `restore_vscode_session_only == false` (Stage 2 `Cutoff` of
///   `disconnect_with_mode`): NEVER runs unconditional VS Code restore before
///   the user's selected plan executes in Stage 3 (`RecoverUser`).
/// - `restore_vscode_session_only == true` (plain/emergency `disconnect`):
///   restores ONLY VS Code network ownership created by this session.
/// - NEVER drops `remove_session_environment` errors, VS Code restore errors,
///   or cleanup thread join panics; NEVER wipes a newer session's credentials
///   or platform cache if `connection_generation` already advanced.
fn disconnect_inner_at(
    confirmed: bool,
    retain_control_for_recovery: bool,
    deadline: Instant,
    restore_vscode_session_only: bool,
) -> BridgeResult<DisconnectCleanupOutcome> {
    if !confirmed {
        return Err("confirmationRequired".into());
    }
    // Phase 1 (under Store lock, <1ms, ZERO blocking I/O):
    // Freeze the departing generation, advance connection_generation, revoke
    // relays, detach live transport handles, and mark Store disconnected so UI
    // summary polling never freezes.
    struct DisconnectDetached {
        old_generation: u64,
        disconnect_generation: u64,
        child: Option<Box<dyn ssh::ManagedSsh>>,
        additional_tunnels: Vec<Box<dyn ssh::ManagedSsh>>,
        #[cfg(windows)]
        windows_session: Option<target_os::windows_bridge::transport::WindowsSessionOwner>,
        teardown_state: Store,
        target_id: Option<String>,
        target_fingerprint: Option<String>,
        session_id: Option<String>,
        vscode_session_id: Option<String>,
        environment_write: Option<String>,
    }

    let mut detached = {
        let mut state = lock()?;
        let old_generation = state.connection_generation;
        // Freeze the departing generation so zero new writes can start for it
        // and every in-flight write permit sees cancellation immediately.
        store().ops.freeze_generation(old_generation);
        state.connection_generation = old_generation.wrapping_add(1);
        let disconnect_generation = state.connection_generation;
        if let Some(retry) = state.reconnect.as_mut() {
            retry.cancel_in_flight();
        }
        if let Some(cancel) = state.connect_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        state.interactive_connect = None;
        state.connect_started_at = None;
        state.last_request = None;
        state.reconnect = None;
        state.summary.reconnect_state = reconnect::State::Idle;
        #[cfg(windows)]
        let windows_session = state.windows_session.take();
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone());
        let target_fingerprint = state.target_fingerprint.clone();
        let session_id = state
            .proxy_relay
            .as_ref()
            .map(|relay| relay.session_id().to_owned());
        let vscode_session_id = state
            .ai_relay
            .as_ref()
            .or(state.proxy_relay.as_ref())
            .map(|relay| relay.session_id().to_owned());
        let environment_write = state.environment_write.take();
        // Revoke both relays immediately under lock so zero traffic passes while
        // detached cleanup drains sockets outside the global Store mutex.
        if let Some(relay) = state.ai_relay.as_ref() {
            relay.revoke();
        }
        if let Some(relay) = state.proxy_relay.as_ref() {
            relay.revoke();
        }
        let teardown_state = Store {
            summary: Summary {
                target: state.summary.target.clone(),
                ..Summary::default()
            },
            ai_relay: state.ai_relay.take(),
            proxy_relay: state.proxy_relay.take(),
            retiring_relays: std::mem::take(&mut state.retiring_relays),
            ..Store::default()
        };
        let child = state.child.take();
        let additional_tunnels = std::mem::take(&mut state.additional_tunnels);
        state.pending = None;
        state.extension_pending = None;
        state.profile_syncing = None;
        state.paused_proxy = None;
        state.bound_proxy_client_identity = None;
        state.migration_in_flight = None;
        state.network_migration_state = NetworkMigrationState::Idle;
        state.summary.route_generation = None;
        state.summary.network_migration_state = None;
        state.summary.network_migration_candidate = None;
        state.paused_cc = None;
        state.bound_cc_instance = None;
        state.ai_migration_in_flight = None;
        state.ai_migration_state = AiMigrationState::Idle;
        state.summary.ai_route_generation = None;
        state.summary.ai_migration_state = None;
        state.summary.ai_migration_candidate = None;
        state.paused_tools.clear();
        state.capability_vscode_managed = false;
        state.vscode_bootstrap_pending = false;
        state.local_codex_profile = None;
        state.local_claude_profile = None;
        state.summary.claude_profile_state = settings::ProfileSyncState::NotStarted;
        state.summary.codex_profile_state = if state.follow_local_codex_profile {
            settings::ProfileSyncState::NotStarted
        } else {
            settings::ProfileSyncState::Disabled
        };
        state.summary.status = Status::Disconnected;
        state.summary.proxy_status = state.summary.proxy.as_ref().map(|_| Status::Disconnected);
        state.summary.cc_status = state.summary.cc.as_ref().map(|_| Status::Disconnected);
        state.proxy_status = Status::Disconnected;
        state.cc_status = Status::Disconnected;
        invalidate_tool_verification(&mut state.summary);
        state.summary.diagnostics.general_proxy_egress.reset();
        state.summary.diagnostics.server_direct.reset();
        state.summary.diagnostics.server_internet = None;
        DisconnectDetached {
            old_generation,
            disconnect_generation,
            child,
            additional_tunnels,
            #[cfg(windows)]
            windows_session,
            teardown_state,
            target_id,
            target_fingerprint,
            session_id,
            vscode_session_id,
            environment_write,
        }
    };

    // Phase 2 (OUTSIDE Store lock, strictly under shared absolute `deadline`):
    // 2a. Wait boundedly for any in-flight write permits of `old_generation` to drain.
    let freeze_wait_deadline = deadline.min(Instant::now() + Duration::from_millis(1500));
    let undrained_ops = store()
        .ops
        .wait_for_generation_drain(detached.old_generation, freeze_wait_deadline);
    let uncertain_inflight_ops: Vec<String> = undrained_ops
        .into_iter()
        .map(|op| op.as_str().to_owned())
        .collect();

    // 2b. Kill reverse-forward SSH tunnels first so remote VS Code / Claude TCP
    // sockets receive EOF immediately instead of holding relays for the full
    // shutdown budget, then drain relays and run bounded session cleanup.
    drop(detached.child);
    drop(detached.additional_tunnels);

    #[cfg(windows)]
    let (windows_cleanup_error, windows_view) = if let Some(mut session) = detached.windows_session
    {
        let (report, leftover_relay) = session.close(
            target_os::windows_bridge::safety::runtime::local::End::Cancelled,
            deadline,
        );
        if let Some(relay) = leftover_relay {
            detached.teardown_state.retiring_relays.push(relay);
        }
        let view = Some(session.view());
        let err = if !report.is_complete() {
            Some("windowsCleanupIncomplete".to_owned())
        } else {
            None
        };
        (err, view)
    } else {
        (None, None)
    };
    #[cfg(not(windows))]
    let windows_cleanup_error: Option<String> = None;

    // Revoke and drain both local capabilities before any potentially slow SSH cleanup.
    let relay_cleanup = close_bridge_relays(&mut detached.teardown_state, deadline);

    let mut cleanup_warnings = Vec::new();
    for op in &uncertain_inflight_ops {
        cleanup_warnings.push(format!("inflightWriteUncertain:{op}"));
    }

    let (env_cleanup_error, vscode_restore_error) = std::thread::scope(|scope| {
        let env_job = match (
            detached.target_id.as_deref(),
            detached.session_id.as_deref(),
        ) {
            (Some(tid), Some(sid)) if detached.environment_write.as_deref() != Some(sid) => {
                Some(scope.spawn(move || remove_session_environment(tid, sid)))
            }
            _ => None,
        };
        let vscode_restore_error = if restore_vscode_session_only {
            match (
                detached.target_id.as_deref(),
                detached.vscode_session_id.as_deref(),
            ) {
                (Some(tid), Some(sid)) => vscode_network::restore_for_session(tid, sid).err(),
                (Some(tid), None) => vscode_network::restore(tid).err(),
                _ => None,
            }
        } else {
            None
        };
        let env_cleanup_error = match env_job {
            Some(job) => match job.join() {
                Ok(Ok(())) => None,
                Ok(Err(code)) => Some(code),
                Err(_) => Some("cleanupThreadPanicked".to_owned()),
            },
            None => None,
        };
        (env_cleanup_error, vscode_restore_error)
    });

    if let Some(ref err) = env_cleanup_error {
        cleanup_warnings.push(format!("envCleanup:{err}"));
    }
    if let Some(ref err) = vscode_restore_error {
        cleanup_warnings.push(format!("vscodeCleanup:{err}"));
    }

    // Phase 3 (brief Store lock): commit cleanup outcome & retiring relays.
    // NEVER overwrite or clear credentials/probes/platforms of a newer session!
    let mut state = lock()?;
    state
        .retiring_relays
        .extend(detached.teardown_state.retiring_relays);
    let data_plane_error =
        windows_cleanup_error.or_else(|| relay_cleanup.relay_error().map(String::from));
    let combined_error = data_plane_error
        .clone()
        .or(vscode_restore_error)
        .or(env_cleanup_error)
        .or_else(|| {
            (!uncertain_inflight_ops.is_empty()).then(|| "inflightWriteUncertain".to_owned())
        });
    let cleanup_error = combined_error.as_deref().map(ErrorCategory::from_code);
    let same_generation = state.connection_generation == detached.disconnect_generation;
    if same_generation {
        #[cfg(windows)]
        if let Some(view) = windows_view {
            state.summary.windows_bridge = Some(view);
        }
        state.summary.error = combined_error;
    }
    state.events.push(
        EventComponent::Ssh,
        EventAction::Disconnect,
        if cleanup_error.is_some() {
            EventOutcome::Warning
        } else {
            EventOutcome::Success
        },
        cleanup_error,
        None,
    );
    if !retain_control_for_recovery {
        if same_generation {
            credential_cache::clear();
            ssh::cancel_probes(None, None);
            ssh::clear_verified_platforms();
        } else if let Some(ref old_fp) = detached.target_fingerprint {
            // A new session already connected: NEVER wipe the new session's
            // credentials or probes; only evict the old fingerprint if unused.
            if state.target_fingerprint.as_deref() != Some(old_fp.as_str()) {
                credential_cache::clear_if_matches(old_fp);
            }
        }
    }
    let summary = exposed_state_summary(&state);
    Ok(DisconnectCleanupOutcome {
        summary,
        data_plane_error,
        cleanup_warnings,
        uncertain_inflight_ops,
        disconnect_generation: detached.disconnect_generation,
        target_fingerprint: detached.target_fingerprint,
    })
}

struct RecoveryControlTeardownGuard {
    clear_control: bool,
    disconnect_generation: Option<u64>,
    target_fingerprint: Option<String>,
}
impl Drop for RecoveryControlTeardownGuard {
    fn drop(&mut self) {
        if !self.clear_control {
            return;
        }
        let Ok(state) = lock() else {
            if let Some(ref fp) = self.target_fingerprint {
                credential_cache::clear_if_matches(fp);
            }
            return;
        };
        let same_generation = self
            .disconnect_generation
            .is_none_or(|g| state.connection_generation == g && !state.has_active_transport());
        if same_generation {
            credential_cache::clear();
            ssh::cancel_probes(None, None);
            ssh::clear_verified_platforms();
        } else if let Some(ref old_fp) = self.target_fingerprint {
            if state.target_fingerprint.as_deref() != Some(old_fp.as_str()) {
                credential_cache::clear_if_matches(old_fp);
            }
        }
    }
}

struct RecoveryFlightGuard;
impl Drop for RecoveryFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = lock() {
            state.recovery_in_flight = false;
        }
    }
}

fn recovery_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

const OBSERVATION_REUSE_WINDOW_SECS: u64 = 15;
const MAX_CACHED_RESTORE_PLANS: usize = 8;

#[cfg(windows)]
fn build_windows_target_finalize_dispatcher(
    device_id: &str,
    target_fingerprint: &str,
    generation: u64,
    now: u64,
) -> Option<Box<dyn recovery::adapter::TargetFinalizeDispatcher>> {
    let target = ssh::target(device_id).ok()?;
    let host = target.host?;
    let account = target.user?;
    let port = target.port.unwrap_or(22);
    target_os::windows_bridge::build_target_finalize_dispatcher(
        &host,
        &account,
        port,
        target_fingerprint,
        generation,
        now,
    )
}

#[cfg(not(windows))]
fn build_windows_target_finalize_dispatcher(
    _device_id: &str,
    _target_fingerprint: &str,
    _generation: u64,
    _now: u64,
) -> Option<Box<dyn recovery::adapter::TargetFinalizeDispatcher>> {
    None
}

/// Resolves real authorization status for a historical (non-currently-connected)
/// device (DF-CLOSE-03 / R-05). NEVER blindly grants `auth_active = true` via
/// `!is_current`:
/// - `Windows`: requires a valid, unexpired, unrevoked owner enrollment +
///   verified client auth key (fails closed to `false` otherwise).
/// - `Linux`: user-space SSH targets do not use Windows owner authority; remote
///   operations remain bounded by `reachable` and live SSH auth.
/// - `MacOsReserved` / `Unknown`: fails closed (`false`).
fn resolve_historical_authorization_active(
    device_id: &str,
    platform: recovery::TargetPlatformKind,
    now: u64,
) -> bool {
    match platform {
        recovery::TargetPlatformKind::Windows => {
            #[cfg(windows)]
            {
                build_windows_target_finalize_dispatcher(device_id, "", 0, now).is_some()
            }
            #[cfg(not(windows))]
            {
                let _ = (device_id, now);
                false
            }
        }
        recovery::TargetPlatformKind::Linux => true,
        recovery::TargetPlatformKind::MacOsReserved | recovery::TargetPlatformKind::Unknown => {
            false
        }
    }
}

/// Incrementally updates the whole-session observation cache owned by `Store`
/// after a verified write readback so subsequent preview/restore opens need
/// zero redundant SSH probes (DF-CLOSE-04 / R-08).
#[allow(clippy::too_many_arguments)]
pub(super) fn record_verified_session_observation(
    device_id: &str,
    host_fingerprint: &str,
    account: &str,
    platform: recovery::TargetPlatformKind,
    generation: u64,
    journal_revision: u64,
    resource_id: &str,
    written_value: Option<String>,
    privileged: bool,
    now: u64,
) {
    if let Ok(mut state) = lock() {
        let auth_active = state.windows_authorization_active();
        state.session_observations.record_verified_write(
            device_id,
            host_fingerprint,
            account,
            platform,
            generation,
            journal_revision,
            resource_id,
            written_value,
            privileged,
            auth_active,
            now,
        );
    }
}

/// Resolves the profile's default partial-retain resource IDs in a single pass
/// when the UI opens the dialog with `use_default_retain = true` (DF-CLOSE-04 / R-08).
fn resolve_effective_preview_mode(
    profile: &recovery::model::DeviceRecoveryProfile,
    requested: &recovery::ExitRestoreMode,
    use_default_retain: bool,
) -> recovery::ExitRestoreMode {
    if !use_default_retain {
        return requested.clone();
    }
    match requested {
        recovery::ExitRestoreMode::PartialRestore {
            retain_resource_ids,
        } if retain_resource_ids.is_empty() => {
            let mut ids: Vec<String> = profile
                .records
                .iter()
                .filter(|r| {
                    r.state != recovery::model::ResourceState::Restored
                        && r.retainable
                        && r.can_auto_restore()
                        && recovery::platform_policy::is_kind_applicable_for_execution(
                            profile.platform,
                            r.kind,
                        )
                        && (r.platform == recovery::TargetPlatformKind::Unknown
                            || r.platform == profile.platform)
                        && if profile.default_retain_kinds.is_empty() {
                            r.kind.default_partial_retain_for(profile.platform)
                        } else {
                            profile.default_retain_kinds.contains(&r.kind)
                        }
                })
                .map(|r| r.resource_id.clone())
                .collect();
            ids.sort();
            ids.dedup();
            recovery::ExitRestoreMode::PartialRestore {
                retain_resource_ids: ids,
            }
        }
        _ => requested.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_authoritative_preview(
    device_id: String,
    target_fingerprint: String,
    requested_platform: recovery::TargetPlatformKind,
    generation: u64,
    is_live_session: bool,
    target_reachable: bool,
    authorization_active: bool,
    mode: &recovery::ExitRestoreMode,
    use_default_retain: bool,
) -> BridgeResult<recovery::RestorePreview> {
    let now = recovery_now_secs();
    let journal = recovery::RecoveryJournal::open_default()?;
    let profile = journal.load_profile(&device_id, requested_platform, now)?;
    let effective_mode = resolve_effective_preview_mode(&profile, mode, use_default_retain);
    let record_set_digest = recovery::compute_change_set_digest(&device_id, &profile.records);

    let (
        cached_observations,
        cached_observed_at,
        target_display_name,
        target_address,
        account_hint,
    ) = {
        let state = lock()?;
        let account = state
            .summary
            .target
            .as_ref()
            .filter(|t| t.id == device_id)
            .and_then(|t| t.user.clone())
            .unwrap_or_default();
        // 1. Check whole-session `SessionObservationCache` first (strictly keyed
        //    by device + host_fingerprint + account + platform + generation +
        //    resource_id + journal_revision; preserves TRUE observed_at!).
        let from_session_cache = state.session_observations.lookup_profile_snapshot(
            &device_id,
            &target_fingerprint,
            &account,
            profile.platform,
            generation,
            profile.revision,
            &profile.records,
            authorization_active,
            now,
        );
        // 2. Fallback to short-lived observation snapshot from active_restore_plans
        //    within OBSERVATION_REUSE_WINDOW_SECS (for unverified/offline snapshots).
        let found = from_session_cache.or_else(|| {
            state
                .active_restore_plans
                .values()
                .filter(|plan| {
                    plan.device_id == device_id
                        && plan.host_fingerprint == target_fingerprint
                        && plan.platform == profile.platform
                        && plan.generation == generation
                        && plan.journal_revision == profile.revision
                        && plan.record_set_digest == record_set_digest
                        && plan.is_live_session == is_live_session
                        && plan.authorization_active == authorization_active
                        && now.saturating_sub(plan.observed_at) <= OBSERVATION_REUSE_WINDOW_SECS
                })
                .max_by_key(|plan| plan.observed_at)
                .map(|plan| (plan.observations.clone(), plan.observed_at))
        });
        let (obs, obs_at) = match found {
            Some((o, t)) => (Some(o), Some(t)),
            None => (None, None),
        };
        let (display_name, address) = state
            .summary
            .target
            .as_ref()
            .filter(|t| t.id == device_id)
            .map(|t| (Some(t.display_name.clone()), t.host.clone()))
            .unwrap_or((None, None));
        (obs, obs_at, display_name, address, account)
    };
    let (target_display_name, target_address, account) =
        if target_display_name.is_some() || target_address.is_some() {
            (target_display_name, target_address, account_hint)
        } else {
            ssh::target(&device_id)
                .ok()
                .map(|t| {
                    (
                        Some(t.display_name),
                        t.host,
                        t.user.unwrap_or(account_hint.clone()),
                    )
                })
                .unwrap_or((None, None, account_hint))
        };

    let mut fresh_live_observations = false;
    let (mut preview, observations) = if let Some(obs) = cached_observations {
        let true_observed_at = cached_observed_at.unwrap_or(now);
        let mut cached_adapter = recovery::CachedObservationAdapter::new(obs, true_observed_at);
        let (mut cached_preview, cached_obs) = recovery::RestoreEngine::build_live_preview(
            &profile,
            generation,
            &effective_mode,
            is_live_session,
            now,
            &mut cached_adapter,
        );
        // DF-CLOSE-04 invariant: NEVER overwrite true observation timestamp with `now`
        // when recomputing from cached observations!
        cached_preview.observed_at = true_observed_at;
        (cached_preview, cached_obs)
    } else {
        fresh_live_observations = true;
        let ctx = recovery::RecoveryTargetContext {
            target_id: device_id.clone(),
            target_fingerprint: target_fingerprint.clone(),
            platform: profile.platform,
            reachable: target_reachable,
            authorization_active,
            known_hosts_path: None,
            authorized_keys_path: None,
        };
        let mut live_adapter = recovery::LiveRecoveryAdapter::with_context(ctx, now);
        if profile.platform == recovery::TargetPlatformKind::Windows && authorization_active {
            if let Some(dispatcher) = build_windows_target_finalize_dispatcher(
                &device_id,
                &target_fingerprint,
                generation,
                now,
            ) {
                live_adapter = live_adapter.with_target_dispatcher(dispatcher);
            }
        }
        let (mut fresh_preview, fresh_observations) = recovery::RestoreEngine::build_live_preview(
            &profile,
            generation,
            &effective_mode,
            is_live_session,
            now,
            &mut live_adapter,
        );
        let finished_at = recovery_now_secs().max(now);
        fresh_preview.observed_at = finished_at;
        fresh_preview.expires_at =
            finished_at.saturating_add(recovery::engine::PREVIEW_PLAN_TTL_SECS);
        (fresh_preview, fresh_observations)
    };
    preview.target_display_name = target_display_name;
    preview.target_address = target_address;

    let cache_now = recovery_now_secs().max(now);
    {
        let mut state = lock()?;
        if fresh_live_observations {
            state.session_observations.record_live_batch(
                &device_id,
                &target_fingerprint,
                &account,
                profile.platform,
                generation,
                profile.revision,
                &observations,
                cache_now,
            );
        }
        state
            .active_restore_plans
            .retain(|_, plan| plan.expires_at > cache_now);
        while state.active_restore_plans.len() >= MAX_CACHED_RESTORE_PLANS {
            if let Some(oldest_key) = state
                .active_restore_plans
                .iter()
                .min_by_key(|(_, p)| p.observed_at)
                .map(|(k, _)| k.clone())
            {
                state.active_restore_plans.remove(&oldest_key);
            } else {
                break;
            }
        }
        state.active_restore_plans.insert(
            preview.plan_id.clone(),
            recovery::CachedRestorePlan {
                plan_id: preview.plan_id.clone(),
                device_id: preview.device_id.clone(),
                host_fingerprint: target_fingerprint,
                platform: preview.platform,
                generation: preview.generation,
                journal_revision: preview.journal_revision,
                is_live_session,
                authorization_active,
                mode: effective_mode,
                plan_digest: preview.change_set_digest.clone(),
                record_set_digest,
                preview_risks: preview.risks.clone(),
                observed_at: preview.observed_at,
                expires_at: preview.expires_at,
                observations,
            },
        );
    }

    Ok(preview)
}

pub fn disconnect_preview(
    mode: recovery::ExitRestoreMode,
    use_default_retain: bool,
) -> BridgeResult<recovery::RestorePreview> {
    let (device_id, target_fingerprint, platform, generation, reachable, auth_active) = {
        let state = lock()?;
        let device_id = state
            .summary
            .target
            .as_ref()
            .map(|t| t.id.clone())
            .ok_or("bridgeUnavailable")?;
        let fp = state.target_fingerprint.clone().unwrap_or_default();
        let platform = state.resolved_target_platform();
        let auth_active = state.windows_authorization_active();
        (
            device_id,
            fp,
            platform,
            state.connection_generation,
            state.reachable,
            auth_active,
        )
    };
    build_authoritative_preview(
        device_id,
        target_fingerprint,
        platform,
        generation,
        true,
        reachable,
        auth_active,
        &mode,
        use_default_retain,
    )
}

pub fn restore_retained_preview(
    device_id: String,
    platform: Option<recovery::TargetPlatformKind>,
    mode: recovery::ExitRestoreMode,
    use_default_retain: bool,
) -> BridgeResult<recovery::RestorePreview> {
    let now = recovery_now_secs();
    let (live_match, current_fp, resolved_platform, generation, reachable, current_auth) = {
        let state = lock()?;
        let is_current = state
            .summary
            .target
            .as_ref()
            .is_some_and(|t| t.id == device_id && state.summary.status == Status::Connected);
        let resolved_platform = if is_current {
            state.resolved_target_platform()
        } else {
            platform.unwrap_or(recovery::TargetPlatformKind::Unknown)
        };
        let fp = if is_current {
            state.target_fingerprint.clone()
        } else {
            None
        };
        (
            is_current,
            fp,
            resolved_platform,
            if is_current {
                state.connection_generation
            } else {
                0
            },
            is_current && state.reachable,
            state.windows_authorization_active(),
        )
    };
    // Perform ssh::fingerprint and journal/enrollment reads strictly OUTSIDE Store lock.
    let target_fingerprint = match current_fp {
        Some(fp) => fp,
        None => ssh::fingerprint(&device_id).unwrap_or_default(),
    };
    let journal = recovery::RecoveryJournal::open_default()?;
    let profile = journal.load_profile(&device_id, resolved_platform, now)?;
    // DF-CLOSE-03 / R-05: NEVER auto-grant authorization for disconnected historical devices!
    let auth_active = if live_match {
        current_auth
    } else {
        resolve_historical_authorization_active(&device_id, profile.platform, now)
    };
    let effective_gen = if live_match {
        generation
    } else {
        profile.revision
    };
    build_authoritative_preview(
        device_id,
        target_fingerprint,
        profile.platform,
        effective_gen,
        false,
        reachable,
        auth_active,
        &mode,
        use_default_retain,
    )
}

pub fn disconnect_with_mode(
    request: recovery::DisconnectWithModeRequest,
) -> BridgeResult<recovery::DisconnectWithModeResult> {
    if !request.confirmed {
        return Err("confirmationRequired".into());
    }
    let _update_guard = crate::desktop::updates::bridge_operation()?;
    let now = recovery_now_secs();
    // Stage 1 (`Freeze`): claim single-flight ticket & validate authoritative plan.
    let (
        device_id,
        target_fingerprint,
        platform,
        generation,
        reachable,
        auth_active,
        verified_record_digest,
    ) = {
        let mut state = lock()?;
        if state.recovery_in_flight {
            return Err("restoreInProgress".into());
        }
        if state.connection_generation != request.generation {
            return Err("restorePreviewStale".into());
        }
        let device_id = state
            .summary
            .target
            .as_ref()
            .map(|t| t.id.clone())
            .ok_or("bridgeUnavailable")?;
        let fp = state.target_fingerprint.clone().unwrap_or_default();
        let platform = state.resolved_target_platform();
        let reachable = state.reachable;
        let auth_active = state.windows_authorization_active();
        // DF-CLOSE-03 / R-05: Production execution MUST present a non-empty,
        // unexpired, single-use authoritative preview `plan_id` bound to the
        // exact device, host fingerprint, platform, generation, mode, digest,
        // and authorization state. `plan_id: None` is strictly rejected.
        let plan_id = request
            .plan_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("restorePreviewStale")?;
        let plan = state
            .active_restore_plans
            .remove(plan_id)
            .ok_or("restorePreviewStale")?;
        if plan.plan_id != plan_id
            || plan.device_id != device_id
            || (!plan.host_fingerprint.is_empty() && plan.host_fingerprint != fp)
            || plan.platform != platform
            || !plan.is_live_session
            || plan.generation != request.generation
            || plan.plan_digest != request.change_set_digest
            || plan.mode != request.mode
            || plan.authorization_active != auth_active
            || now > plan.expires_at
        {
            return Err("restorePreviewStale".into());
        }
        let _preview_risks = plan.preview_risks;
        let verified_record_digest = Some(plan.record_set_digest);
        let current_gen = state.connection_generation;
        state.recovery_in_flight = true;
        state
            .session_observations
            .invalidate_generation(current_gen);
        store().ops.freeze_generation(current_gen);
        (
            device_id,
            fp,
            platform,
            state.connection_generation,
            reachable,
            auth_active,
            verified_record_digest,
        )
    };
    let _guard = RecoveryFlightGuard;
    // Stage 5 (`CloseControl`): guaranteed control teardown AFTER Stages 3–4 finish,
    // strictly scoped to this departing generation so a newer session is never wiped.
    let mut control_teardown = RecoveryControlTeardownGuard {
        clear_control: true,
        disconnect_generation: None,
        target_fingerprint: Some(target_fingerprint.clone()),
    };

    // Shared absolute 5s budget across Freeze drain + Stage 2 Cutoff.
    let shared_cutoff_deadline = Instant::now() + authenticated_relay::SHUTDOWN_BUDGET;
    let freeze_wait_deadline =
        shared_cutoff_deadline.min(Instant::now() + Duration::from_millis(1500));
    let mut pre_cutoff_uncertain: Vec<String> = store()
        .ops
        .wait_for_generation_drain(generation, freeze_wait_deadline)
        .into_iter()
        .map(|op| op.as_str().to_owned())
        .collect();

    let journal = recovery::RecoveryJournal::open_default()?;
    let ctx = recovery::RecoveryTargetContext {
        target_id: device_id.clone(),
        target_fingerprint: target_fingerprint.clone(),
        platform,
        reachable,
        authorization_active: auth_active,
        known_hosts_path: None,
        authorized_keys_path: None,
    };
    let mut adapter = recovery::LiveRecoveryAdapter::with_context(ctx, now);
    if platform == recovery::TargetPlatformKind::Windows && auth_active {
        if let Some(dispatcher) = build_windows_target_finalize_dispatcher(
            &device_id,
            &target_fingerprint,
            generation,
            now,
        ) {
            adapter = adapter.with_target_dispatcher(dispatcher);
        }
    }
    let mut disconnected_summary: Option<Summary> = None;
    let mut cutoff_warnings: Vec<String> = Vec::new();
    let mut cutoff_uncertain: Vec<String> = Vec::new();

    let mut report = recovery::RestoreEngine::execute_fallible(
        &journal,
        &device_id,
        platform,
        generation,
        request.plan_id,
        &request.change_set_digest,
        verified_record_digest.as_deref(),
        &request.mode,
        now,
        || {
            // Stage 2 (`Cutoff`): stop data plane immediately, keep bounded SSH control
            // for Stage 3 user recovery, defer VS Code restore to unified RestoreEngine
            // Stage 3 according to plan & ownership, and propagate fatal cleanup errors
            // honestly (DF-CLOSE-01 / R-06).
            let outcome = disconnect_inner_at(true, true, shared_cutoff_deadline, false)?;
            disconnected_summary = Some(outcome.summary);
            control_teardown.disconnect_generation = Some(outcome.disconnect_generation);
            if let Some(fp) = outcome.target_fingerprint {
                control_teardown.target_fingerprint = Some(fp);
            }
            cutoff_warnings.extend(outcome.cleanup_warnings);
            cutoff_uncertain.extend(outcome.uncertain_inflight_ops);
            if let Some(err) = outcome.data_plane_error {
                return Err(err);
            }
            Ok(())
        },
        &mut adapter,
    )?;

    for op in pre_cutoff_uncertain.drain(..) {
        if !cutoff_uncertain.contains(&op) {
            cutoff_uncertain.push(op.clone());
        }
        let warn = format!("inflightWriteUncertain:{op}");
        if !cutoff_warnings.contains(&warn) {
            cutoff_warnings.push(warn);
        }
    }
    if !cutoff_warnings.is_empty() || !cutoff_uncertain.is_empty() {
        report.cleanup_incomplete = true;
        report.cleanup_warnings = cutoff_warnings;
        report.uncertain_inflight_ops = cutoff_uncertain;
    }

    let summary = match disconnected_summary {
        Some(summary) => summary,
        None => summary()?,
    };
    Ok(recovery::DisconnectWithModeResult { summary, report })
}

pub fn device_recovery_profile(
    device_id: String,
    platform: Option<recovery::TargetPlatformKind>,
) -> BridgeResult<recovery::DeviceRecoverySummary> {
    let journal = recovery::RecoveryJournal::open_default()?;
    let profile = journal.load_profile(
        &device_id,
        platform.unwrap_or(recovery::TargetPlatformKind::Unknown),
        recovery_now_secs(),
    )?;
    Ok(profile.to_summary())
}

pub fn save_restore_preference(
    device_id: String,
    platform: Option<recovery::TargetPlatformKind>,
    default_mode: recovery::ExitRestoreModeKind,
    default_retain_kinds: Vec<recovery::ManagedResourceKind>,
) -> BridgeResult<recovery::DeviceRecoverySummary> {
    let journal = recovery::RecoveryJournal::open_default()?;
    let profile = journal.save_preference(
        &device_id,
        platform.unwrap_or(recovery::TargetPlatformKind::Unknown),
        default_mode,
        default_retain_kinds,
        recovery_now_secs(),
    )?;
    Ok(profile.to_summary())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateEndpointProbeInput {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateEndpointProbeResult {
    pub host: String,
    pub port: u16,
    pub reachable: bool,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

fn parse_safe_probe_unicast_ip(raw: &str) -> Option<std::net::IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.contains('/') {
        return None;
    }
    let ip: std::net::IpAddr = trimmed.parse().ok()?;
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || o[0] >= 224
            {
                None
            } else {
                Some(ip)
            }
        }
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() || is_link_local {
                None
            } else {
                Some(ip)
            }
        }
    }
}

/// Explicit user-consented bounded TCP reachability probe for ONLY the concrete
/// candidate IP/port entries imported from a Windows discovery report (max 8
/// endpoints, 1.5s connect timeout per address, NEVER subnet scanning and NEVER
/// substituting for SSH host-key verification) (DF-CLOSE-05 / R-10).
pub fn probe_candidate_endpoints(
    candidates: Vec<CandidateEndpointProbeInput>,
) -> BridgeResult<Vec<CandidateEndpointProbeResult>> {
    const MAX_CANDIDATES: usize = 8;
    const PER_TARGET_TIMEOUT: Duration = Duration::from_millis(1500);
    if candidates.is_empty() || candidates.len() > MAX_CANDIDATES {
        return Err("invalidRequest".into());
    }
    let mut handles = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let host = candidate.host.trim().to_owned();
        let port = candidate.port;
        if port == 0 {
            handles.push(std::thread::spawn(move || CandidateEndpointProbeResult {
                host,
                port,
                reachable: false,
                latency_ms: None,
                error: Some("invalidPort".into()),
            }));
            continue;
        }
        let Some(ip) = parse_safe_probe_unicast_ip(&host) else {
            handles.push(std::thread::spawn(move || CandidateEndpointProbeResult {
                host,
                port,
                reachable: false,
                latency_ms: None,
                error: Some("invalidHost".into()),
            }));
            continue;
        };
        handles.push(std::thread::spawn(move || {
            let addr = std::net::SocketAddr::new(ip, port);
            let started = Instant::now();
            match std::net::TcpStream::connect_timeout(&addr, PER_TARGET_TIMEOUT) {
                Ok(_stream) => CandidateEndpointProbeResult {
                    host,
                    port,
                    reachable: true,
                    latency_ms: Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64),
                    error: None,
                },
                Err(err) => CandidateEndpointProbeResult {
                    host,
                    port,
                    reachable: false,
                    latency_ms: None,
                    error: Some(match err.kind() {
                        std::io::ErrorKind::TimedOut => "sshTimeout".into(),
                        std::io::ErrorKind::ConnectionRefused => "sshConnectionRefused".into(),
                        _ => "sshHostUnreachable".into(),
                    }),
                },
            }
        }));
    }
    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        results.push(handle.join().map_err(|_| "processFailed")?);
    }
    Ok(results)
}

pub fn restore_retained_settings(
    request: recovery::RestoreRetainedRequest,
) -> BridgeResult<recovery::RestoreReport> {
    let _update_guard = crate::desktop::updates::bridge_operation()?;
    let now = recovery_now_secs();
    // Resolve historical fingerprint OUTSIDE Store lock so subprocess I/O never holds Store.
    let pre_fp = ssh::fingerprint(&request.device_id).unwrap_or_default();
    // DF-CLOSE-01 / F24 + DF-CLOSE-03 / R-05:
    // - Historical device recovery uses a PER-DEVICE recovery mutex (never blocks another active session).
    // - Production execution REQUIRES a non-empty, unexpired, single-use `plan_id`.
    // - Historical authorization is NEVER auto-granted via `!is_current`.
    let (
        is_current_target,
        target_fingerprint,
        reachable,
        current_auth,
        expected_plan_platform,
        plan_auth_active,
        verified_record_digest,
        _historical_guard,
        _active_flight_guard,
    ) = {
        let mut state = lock()?;
        let is_current = state.summary.target.as_ref().is_some_and(|t| {
            t.id == request.device_id && state.summary.status == Status::Connected
        });
        if is_current && state.recovery_in_flight {
            return Err("restoreInProgress".into());
        }
        let historical_guard = store()
            .ops
            .try_acquire_device_recovery(&request.device_id)?;
        let fp = if is_current {
            state
                .target_fingerprint
                .clone()
                .unwrap_or_else(|| pre_fp.clone())
        } else {
            pre_fp.clone()
        };
        let reachable = is_current && state.reachable;
        let current_auth = state.windows_authorization_active();
        let plan_id = request
            .plan_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("restorePreviewStale")?;
        let plan = state
            .active_restore_plans
            .remove(plan_id)
            .ok_or("restorePreviewStale")?;
        if plan.plan_id != plan_id
            || plan.device_id != request.device_id
            || (!plan.host_fingerprint.is_empty() && !fp.is_empty() && plan.host_fingerprint != fp)
            || plan.is_live_session
            || plan.journal_revision != request.expected_revision
            || plan.plan_digest != request.change_set_digest
            || plan.mode != request.mode
            || now > plan.expires_at
        {
            return Err("restorePreviewStale".into());
        }
        let _preview_risks = plan.preview_risks;
        state
            .session_observations
            .invalidate_device(&request.device_id);
        let active_flight_guard = if is_current {
            state.recovery_in_flight = true;
            Some(RecoveryFlightGuard)
        } else {
            None
        };
        (
            is_current,
            fp,
            reachable,
            current_auth,
            plan.platform,
            plan.authorization_active,
            Some(plan.record_set_digest),
            historical_guard,
            active_flight_guard,
        )
    };

    let journal = recovery::RecoveryJournal::open_default()?;
    let profile = journal.load_profile(&request.device_id, expected_plan_platform, now)?;
    if profile.revision != request.expected_revision {
        return Err("restorePreviewStale".into());
    }
    let auth_active = if is_current_target {
        current_auth
    } else {
        resolve_historical_authorization_active(&request.device_id, profile.platform, now)
    };
    if plan_auth_active != auth_active {
        return Err(if !auth_active {
            "authorizationRevoked".into()
        } else {
            "restorePreviewStale".into()
        });
    }
    let ctx = recovery::RecoveryTargetContext {
        target_id: request.device_id.clone(),
        target_fingerprint: target_fingerprint.clone(),
        platform: profile.platform,
        reachable,
        authorization_active: auth_active,
        known_hosts_path: None,
        authorized_keys_path: None,
    };
    let mut adapter = recovery::LiveRecoveryAdapter::with_context(ctx, now);
    if profile.platform == recovery::TargetPlatformKind::Windows && auth_active {
        if let Some(dispatcher) = build_windows_target_finalize_dispatcher(
            &request.device_id,
            &target_fingerprint,
            profile.revision,
            now,
        ) {
            adapter = adapter.with_target_dispatcher(dispatcher);
        }
    }
    recovery::RestoreEngine::execute_fallible(
        &journal,
        &request.device_id,
        profile.platform,
        profile.revision,
        request.plan_id,
        &request.change_set_digest,
        verified_record_digest.as_deref(),
        &request.mode,
        now,
        || Ok(()),
        &mut adapter,
    )
}

pub fn retry_reconnect() -> BridgeResult<Summary> {
    let mut state = lock()?;
    if state.migration_in_flight.is_some() || state.ai_migration_in_flight.is_some() {
        return Err("migrationInProgress".into());
    }
    refresh(&mut state);
    reconnect::resume(&mut state)?;
    Ok(exposed_state_summary(&state))
}
pub fn clear_session_credential() {
    credential_cache::clear();
    if let Ok(mut state) = lock() {
        state.ssh_auth.password_stored = false;
        state.summary.ssh_auth.password_stored = false;
        state.events.push(
            EventComponent::Ssh,
            EventAction::CredentialClear,
            EventOutcome::Success,
            None,
            None,
        );
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ShutdownOutcome {
    Completed,
    TimedOut,
    Failed,
}

fn close_bridge_relays(state: &mut Store, deadline: Instant) -> ShutdownOutcome {
    let relays = [state.ai_relay.take(), state.proxy_relay.take()];
    for relay in relays.into_iter().flatten() {
        relay.revoke();
        state.retiring_relays.push(relay);
    }
    reap_retiring_relays(state, deadline)
}

impl ShutdownOutcome {
    fn relay_error(self) -> Option<&'static str> {
        match self {
            Self::Completed => None,
            Self::TimedOut => Some("relayCleanupPending"),
            Self::Failed => Some("relayCleanupFailed"),
        }
    }
}

fn require_drained_relays(state: &mut Store) -> BridgeResult<()> {
    match reap_retiring_relays(state, Instant::now()).relay_error() {
        Some(code) => Err(code.into()),
        None => Ok(()),
    }
}

fn reap_retiring_relays(state: &mut Store, deadline: Instant) -> ShutdownOutcome {
    let mut failed = false;
    let mut incomplete = false;
    state.retiring_relays.retain_mut(|relay| {
        let report = relay.close_until(deadline);
        failed |= report.failed;
        if report.complete() {
            false
        } else {
            incomplete = true;
            true
        }
    });
    let outcome = if failed {
        ShutdownOutcome::Failed
    } else if incomplete {
        ShutdownOutcome::TimedOut
    } else {
        ShutdownOutcome::Completed
    };
    if matches!(
        state.summary.error.as_deref(),
        None | Some("relayCleanupPending" | "relayCleanupFailed")
    ) {
        state.summary.error = outcome.relay_error().map(String::from);
    }
    outcome
}

fn begin_shutdown(deadline: Option<Instant>) -> Option<std::sync::mpsc::Receiver<ShutdownOutcome>> {
    if STOPPING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    // Immediately freeze all session write permits and cancel active read-only
    // probes so bounded shutdown never stacks sequential waits on a 25s SSH call.
    store().ops.freeze_all();
    ssh::cancel_probes(None, None);

    let (finished, completion) = std::sync::mpsc::channel();
    let relay_deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_millis(200));
    std::thread::spawn(move || {
        let ops_drain_deadline = if deadline.is_some() {
            relay_deadline.min(Instant::now() + Duration::from_millis(600))
        } else {
            relay_deadline.min(Instant::now() + Duration::from_millis(50))
        };
        let undrained_ops = store().ops.wait_for_all_drain(ops_drain_deadline);
        let drained = deadline.is_none_or(crate::desktop::updates::wait_for_bridge_operations)
            && undrained_ops.is_empty();
        let mut retired = store().retire_for_shutdown();
        #[cfg(windows)]
        let windows_incomplete = if let Some(mut session) = retired.windows_session.take() {
            let (report, leftover_relay) = session.close(
                target_os::windows_bridge::safety::runtime::local::End::ApplicationExit,
                relay_deadline,
            );
            if let Some(relay) = leftover_relay {
                retired.retiring_relays.push(relay);
            }
            !report.is_complete()
        } else {
            false
        };
        #[cfg(not(windows))]
        let windows_incomplete = false;
        let relay_outcome = close_bridge_relays(&mut retired, relay_deadline);
        drop(retired);
        ssh_auth::shutdown();
        if deadline.is_none() {
            logging::shutdown();
        }
        let outcome = if relay_outcome == ShutdownOutcome::Failed {
            ShutdownOutcome::Failed
        } else if !drained || windows_incomplete {
            ShutdownOutcome::TimedOut
        } else {
            relay_outcome
        };
        let _ = finished.send(outcome);
    });
    Some(completion)
}

pub(crate) fn coordinate_shutdown(
    after_cleanup: impl FnOnce(ShutdownOutcome) + Send + 'static,
) -> bool {
    use std::sync::mpsc::RecvTimeoutError;

    let deadline = Instant::now() + Duration::from_secs(3);
    let Some(completion) = begin_shutdown(Some(deadline)) else {
        return false;
    };
    std::thread::spawn(move || {
        let outcome =
            match completion.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(outcome) => outcome,
                Err(RecvTimeoutError::Timeout) => ShutdownOutcome::TimedOut,
                Err(RecvTimeoutError::Disconnected) => ShutdownOutcome::Failed,
            };
        logging::finish_application_exit(outcome);
        after_cleanup(outcome);
    });
    true
}

pub fn shutdown() {
    // Final events that could not request a coordinated exit retain a short
    // fallback opportunity for cleanup.
    if let Some(completion) = begin_shutdown(None) {
        let _ = completion.recv_timeout(Duration::from_millis(200));
    }
}
pub fn test() -> BridgeResult<()> {
    test_for_generation(None)
}
fn test_for_generation(expected_generation: Option<u64>) -> BridgeResult<()> {
    test_proxy_egress(expected_generation, false)
}

fn should_auto_proxy_test(summary: &Summary, connected: bool) -> bool {
    capability_ready(connected, summary.proxy_status)
        && summary.proxy.is_some()
        && summary.diagnostics.general_proxy_egress.state == DiagnosticState::NotTested
}

fn start_auto_proxy_test(generation: u64) {
    // Independent of post-connect setup and paid model verification.
    std::thread::spawn(move || {
        let _ = test_proxy_egress(Some(generation), true);
    });
}

fn test_proxy_egress(expected_generation: Option<u64>, only_unchecked: bool) -> BridgeResult<()> {
    let _operation = crate::desktop::updates::bridge_operation()?;
    let started = Instant::now();
    let (endpoint, target_id, fingerprint, generation, ticket) = {
        let mut state = lock()?;
        if expected_generation.is_some_and(|expected| state.connection_generation != expected) {
            return Err("bridgeUnavailable".into());
        }
        refresh(&mut state);
        // Check and claim under the same lock: duplicate background work must
        // neither repeat a completed probe nor replace an in-flight result.
        if only_unchecked && !should_auto_proxy_test(&state.summary, state.child.is_some()) {
            return Ok(());
        }
        if !capability_ready(state.child.is_some(), state.summary.proxy_status) {
            return Err("bridgeUnavailable".into());
        }
        if state.summary.diagnostics.general_proxy_egress.state == DiagnosticState::Testing {
            return Err("bridgeBusy".into());
        }
        let endpoint = state.summary.proxy.clone().ok_or("proxyUnavailable")?;
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone())
            .ok_or("invalidTarget")?;
        let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        if ssh::fingerprint(&target_id)? != fingerprint {
            return Err("sshConfigChanged".into());
        }
        let ticket = state.summary.diagnostics.general_proxy_egress.begin();
        state.events.push(
            EventComponent::GeneralProxy,
            EventAction::EgressTest,
            EventOutcome::Started,
            None,
            None,
        );
        (
            endpoint,
            target_id,
            fingerprint,
            state.connection_generation,
            ticket,
        )
    };
    // Keep UI snapshots and Disconnect available while the existing probe runs.
    let result = ssh::remote(
        &target_id,
        json!({
            "operation":"test",
            "port":endpoint.remote_port,
            "protocol":endpoint.local.protocol
        }),
    )
    .and_then(|_| {
        if ssh::fingerprint(&target_id)? == fingerprint {
            Ok(())
        } else {
            Err("sshConfigChanged".into())
        }
    });
    let mut state = lock()?;
    refresh(&mut state);
    if state.connection_generation != generation
        || state.summary.target.as_ref().map(|target| &target.id) != Some(&target_id)
        || state.target_fingerprint.as_ref() != Some(&fingerprint)
        || state.summary.proxy.as_ref().is_none_or(|current| {
            current.remote_port != endpoint.remote_port || current.local != endpoint.local
        })
        || !capability_ready(state.child.is_some(), state.summary.proxy_status)
        || !state
            .summary
            .diagnostics
            .general_proxy_egress
            .current(ticket)
    {
        return Err("bridgeUnavailable".into());
    }
    state.summary.diagnostics.general_proxy_egress.finish(
        ticket,
        result
            .as_ref()
            .err()
            .map(|code| ErrorCategory::from_code(code)),
        elapsed_ms(started),
    );
    record_result(
        &mut state,
        EventComponent::GeneralProxy,
        EventAction::EgressTest,
        &result,
        started,
    );
    result
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn record_result<T>(
    state: &mut Store,
    component: EventComponent,
    action: EventAction,
    result: &BridgeResult<T>,
    started: Instant,
) {
    state.events.push(
        component,
        action,
        if result.is_ok() {
            EventOutcome::Success
        } else {
            EventOutcome::Failed
        },
        result
            .as_ref()
            .err()
            .map(|code| ErrorCategory::from_code(code)),
        Some(elapsed_ms(started)),
    );
}
fn connected_terminal_context() -> BridgeResult<(String, String)> {
    let (target_id, target_fingerprint) = {
        let mut state = lock()?;
        refresh(&mut state);
        if !state.has_active_transport() {
            return Err("bridgeUnavailable".into());
        }
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone())
            .ok_or("invalidTarget")?;
        (target_id, state.target_fingerprint.clone())
    };
    if Some(ssh::fingerprint(&target_id)?) != target_fingerprint {
        return Err("sshConfigChanged".into());
    }
    let fingerprint = target_fingerprint.ok_or("sshConfigChanged")?;
    Ok((target_id, fingerprint))
}
fn proxy_terminal_context() -> BridgeResult<(String, String, String)> {
    let (target_id, fingerprint) = connected_terminal_context()?;
    let (session_id, needs_env_prepare, generation, summary_snapshot, env_permit) = {
        let mut state = lock()?;
        refresh(&mut state);
        if state.recovery_in_flight || is_stopping() {
            return Err("restoreInProgress".into());
        }
        if !capability_ready(state.child.is_some(), state.summary.proxy_status)
            || state
                .summary
                .target
                .as_ref()
                .map(|target| target.id.as_str())
                != Some(target_id.as_str())
            || state.target_fingerprint.as_deref() != Some(fingerprint.as_str())
        {
            return Err("bridgeUnavailable".into());
        }
        state.summary.proxy.as_ref().ok_or("proxyUnavailable")?;
        let session_id = state
            .proxy_relay
            .as_ref()
            .map(|relay| relay.session_id().to_owned())
            .ok_or("relayUnavailable")?;
        let needs_env_prepare = state.summary.session_environment_state != RuntimeState::Ready;
        let permit = if needs_env_prepare {
            Some(acquire_active_write_permit_locked(
                &state,
                session_ops::SessionOpKind::SessionEnvApply,
            )?)
        } else {
            None
        };
        (
            session_id,
            needs_env_prepare,
            state.connection_generation,
            state.summary.clone(),
            permit,
        )
    };
    // The core bridge is shown before optional background setup completes.
    // Never hand a terminal a source command for an unprepared env.sh, and
    // NEVER hold the global Store lock across SSH I/O.
    if needs_env_prepare {
        if let Some(permit) = env_permit.as_ref() {
            permit.check_active()?;
        }
        let result = apply_session_environment(&target_id, &summary_snapshot, Some(&session_id));
        if let Ok(mut state) = lock() {
            if state.connection_generation == generation
                && env_permit.as_ref().is_none_or(|p| !p.is_cancelled())
            {
                state.summary.session_environment_state = if result.is_ok() {
                    RuntimeState::Ready
                } else {
                    RuntimeState::Warning
                };
            }
        }
        result?;
    }
    Ok((target_id, session_id, fingerprint))
}
pub fn launch_proxy_terminal() -> BridgeResult<()> {
    let (target_id, session_id, fingerprint) = proxy_terminal_context()?;
    ssh::launch_managed_terminal(&target_id, &session_id, &fingerprint)
}

/// Updates the explicit host-side VS Code Remote Server network policy
/// (`followActiveProxy`, `directServerNetwork`, `preserveExisting`) without
/// mutating frozen Linux helper payloads (DF-CLOSE-07 / R-12).
pub fn set_vscode_network_policy(policy: VscodeNetworkPolicy) -> BridgeResult<Summary> {
    let restore_target = {
        let mut state = lock()?;
        state.vscode_network_policy = policy;
        state.summary.vscode_network_policy = policy;
        if state.child.is_some()
            && !should_apply_vscode_network(policy, state.summary.proxy.as_ref())
        {
            state.summary.target.as_ref().map(|t| t.id.clone())
        } else {
            None
        }
    };
    if let Some(target_id) = restore_target {
        if vscode_network::is_managed(&target_id).unwrap_or(false) {
            let _ = vscode_network::restore(&target_id);
        }
    }
    let state = lock()?;
    Ok(exposed_state_summary(&state))
}

fn refresh_owned_vscode_network_for_generation(
    target_id: &str,
    session_id: &str,
    fingerprint: &str,
    proxy: Option<&Endpoint>,
    generation: u64,
) -> BridgeResult<()> {
    if !vscode_network::is_managed(target_id)? {
        return Ok(());
    }
    let (policy, permit) = {
        let state = lock()?;
        if is_stopping()
            || state.recovery_in_flight
            || state.connection_generation != generation
            || state.child.is_none()
            || state.target_fingerprint.as_deref() != Some(fingerprint)
        {
            return Ok(());
        }
        (
            state.vscode_network_policy,
            acquire_active_write_permit_locked(
                &state,
                session_ops::SessionOpKind::VscodeNetworkApply,
            )?,
        )
    };
    // DF-CLOSE-07 / R-12: In AI-only mode (`proxy.is_none()`) or when user chose
    // `DirectServerNetwork` / `PreserveExisting`, NEVER send `network-apply` over
    // `Machine/settings.json`; cleanly restore any prior RouteSpan-owned entry!
    if !should_apply_vscode_network(policy, proxy) {
        permit.check_active()?;
        return vscode_network::restore(target_id);
    }
    vscode_network::apply_fenced(target_id, session_id, fingerprint, proxy, &permit)
}

pub(super) fn refresh_vscode_network_if_needed_for_generation(generation: u64) -> BridgeResult<()> {
    let (target_id, fingerprint, session_id, proxy, policy, bootstrap_pending, permit) = {
        let state = lock()?;
        if is_stopping()
            || state.recovery_in_flight
            || state.connection_generation != generation
            || state.child.is_none()
        {
            return Ok(());
        }
        let Some(target) = state.summary.target.as_ref() else {
            return Ok(());
        };
        if !target.can_open_vscode {
            return Ok(());
        }
        let policy = state.vscode_network_policy;
        if !should_apply_vscode_network(policy, state.summary.proxy.as_ref()) {
            return Ok(());
        }
        let Some(fingerprint) = state.target_fingerprint.clone() else {
            return Ok(());
        };
        let Some(session_id) = state
            .ai_relay
            .as_ref()
            .or(state.proxy_relay.as_ref())
            .map(|relay| relay.session_id().to_owned())
        else {
            return Ok(());
        };
        let Ok(permit) = acquire_active_write_permit_locked(
            &state,
            session_ops::SessionOpKind::VscodeNetworkApply,
        ) else {
            return Ok(());
        };
        (
            target.id.clone(),
            fingerprint,
            session_id,
            state.summary.proxy.clone(),
            policy,
            state.vscode_bootstrap_pending,
            permit,
        )
    };
    if !should_apply_vscode_network(policy, proxy.as_ref()) {
        return Ok(());
    }
    permit.check_active()?;
    let Ok(mut _sched_guard) = store().scheduler.try_acquire(
        format!("vscode-refresh:{target_id}"),
        task_scheduler::TaskPriority::Low,
        Some(generation),
        Some(Duration::from_secs(5)),
        &store().ops,
    ) else {
        return Ok(());
    };
    if !bootstrap_pending && !vscode_network::is_managed(&target_id)? {
        return Ok(());
    }
    if ssh::fingerprint(&target_id)? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    let write_started = Instant::now();
    let result = vscode_network::apply_fenced(
        &target_id,
        &session_id,
        &fingerprint,
        proxy.as_ref(),
        &permit,
    );
    let write_timing = timing("vscode.configWrite", write_started, result.is_ok());
    if result.is_ok() {
        _sched_guard.mark_completed();
    }
    if let Ok(mut state) = lock() {
        if !permit.is_cancelled()
            && state.connection_generation == generation
            && state.child.is_some()
        {
            state.summary.timings.push(write_timing);
            match &result {
                Ok(()) => {
                    state.vscode_bootstrap_pending = false;
                    // Honest IDE state: config is written, but IDE Remote-SSH / PTY
                    // readiness is only confirmed inside VS Code itself.
                    state.summary.vscode_state = RuntimeState::Launched;
                }
                Err(code)
                    if matches!(
                        code.as_str(),
                        "vscodeServerMissing" | "remoteNodeMissing" | "remoteNodeUnsupported"
                    ) =>
                {
                    state.vscode_bootstrap_pending = true;
                    state.summary.vscode_state = RuntimeState::Warning;
                }
                Err(_) => {
                    state.summary.vscode_state = RuntimeState::Warning;
                }
            }
        }
    }
    result
}

/// Configure only the connected remote VS Code Server, never local user settings.
/// The user invokes this through Open in VS Code; credentials stay out of IPC.
///
/// DF-CLOSE-07 / R-12 invariants:
/// - Never blocks first native `code --new-window --remote...` launch behind
///   remote extension scanning or slow SSH `extension-helper.cjs` writes.
/// - In AI-only mode (`proxy.is_none()`) or when policy is `DirectServerNetwork`
///   / `PreserveExisting`, NEVER triggers remote `network-apply` over existing
///   `http.proxy` / `terminal.integrated.env.linux`.
/// - Records separate phase timings (`vscode.sshCheck`, `vscode.ideLaunch`,
///   `vscode.configWrite`) and sets honest `RuntimeState::Launched` / `Preparing`
///   (never prematurely asserting IDE PTY/terminal `Ready` upon local spawn).
pub fn open_vscode(target: String) -> BridgeResult<Option<String>> {
    let (generation, expected_fingerprint, should_prepare, session_id, proxy, write_permit) = {
        let mut state = lock()?;
        refresh(&mut state);
        if state.recovery_in_flight || is_stopping() {
            return Err("restoreInProgress".into());
        }
        if !state.has_active_transport()
            || state.summary.target.as_ref().map(|item| item.id.as_str()) != Some(target.as_str())
        {
            return Err("bridgeUnavailable".into());
        }
        if !state
            .summary
            .target
            .as_ref()
            .is_some_and(|item| item.can_open_vscode)
        {
            return Err("vscodeConfigMismatch".into());
        }
        let expected_fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        let is_linux = state.child.is_some();
        let should_prepare = is_linux
            && should_apply_vscode_network(
                state.vscode_network_policy,
                state.summary.proxy.as_ref(),
            );
        let (session_id, write_permit) = if should_prepare {
            let sid = state
                .ai_relay
                .as_ref()
                .or(state.proxy_relay.as_ref())
                .ok_or("bridgeUnavailable")?
                .session_id()
                .to_owned();
            let permit = acquire_active_write_permit_locked(
                &state,
                session_ops::SessionOpKind::VscodeNetworkApply,
            )?;
            (Some(sid), Some(permit))
        } else {
            (None, None)
        };
        (
            state.connection_generation,
            expected_fingerprint,
            should_prepare,
            session_id,
            state.summary.proxy.clone(),
            write_permit,
        )
    };

    let ssh_check_started = Instant::now();
    let fingerprint = ssh::fingerprint(&target)?;
    let ssh_check_ok = expected_fingerprint == fingerprint;
    let ssh_check_timing = timing("vscode.sshCheck", ssh_check_started, ssh_check_ok);
    if !ssh_check_ok {
        return Err("sshConfigChanged".into());
    }

    let already_applied = should_prepare
        && session_id.as_deref().is_some_and(|sid| {
            vscode_network::is_managed_by_session(&target, sid).unwrap_or(false)
        });
    let needs_background_prepare = should_prepare && !already_applied;

    let launch_started = Instant::now();
    let preflight_ok = write_permit
        .as_ref()
        .map(session_ops::SessionWritePermit::check_active)
        .transpose();
    let launch_result = open_vscode_non_blocking(
        || preflight_ok.map(|_| ()),
        || vscode::open(target.clone()),
        || {
            if !needs_background_prepare {
                return;
            }
            let Some(sid) = session_id else {
                return;
            };
            let Some(permit) = write_permit else {
                return;
            };
            let bg_target = target.clone();
            let bg_fp = fingerprint.clone();
            let bg_proxy = proxy.clone();
            std::thread::spawn(move || {
                if permit.check_active().is_err() {
                    return;
                }
                let Ok(mut sched_guard) = store().scheduler.try_acquire(
                    format!("vscode-config:{bg_target}"),
                    task_scheduler::TaskPriority::Normal,
                    Some(generation),
                    None,
                    &store().ops,
                ) else {
                    return;
                };
                let write_started = Instant::now();
                let res = vscode_network::apply_fenced(
                    &bg_target,
                    &sid,
                    &bg_fp,
                    bg_proxy.as_ref(),
                    &permit,
                );
                let write_timing = timing("vscode.configWrite", write_started, res.is_ok());
                if res.is_ok() {
                    sched_guard.mark_completed();
                }
                drop(sched_guard);
                if let Ok(mut state) = lock() {
                    if !permit.is_cancelled()
                        && state.connection_generation == generation
                        && state.child.is_some()
                    {
                        state.summary.timings.push(write_timing);
                        state.events.push(
                            EventComponent::Vscode,
                            EventAction::VscodeSetup,
                            if res.is_ok() {
                                EventOutcome::Success
                            } else {
                                EventOutcome::Warning
                            },
                            res.as_ref()
                                .err()
                                .map(|code| ErrorCategory::from_code(code)),
                            Some(elapsed_ms(write_started)),
                        );
                        match &res {
                            Ok(()) => {
                                state.vscode_bootstrap_pending = false;
                                state.summary.vscode_state = RuntimeState::Launched;
                            }
                            Err(code)
                                if matches!(
                                    code.as_str(),
                                    "vscodeServerMissing"
                                        | "remoteNodeMissing"
                                        | "remoteNodeUnsupported"
                                ) =>
                            {
                                state.vscode_bootstrap_pending = true;
                                state.summary.vscode_state = RuntimeState::Warning;
                            }
                            Err(_) => {
                                state.summary.vscode_state = RuntimeState::Warning;
                            }
                        }
                    }
                }
            });
        },
    );
    let launch_timing = timing("vscode.ideLaunch", launch_started, launch_result.is_ok());

    if let Ok(mut state) = lock() {
        if state.connection_generation == generation && state.has_active_transport() {
            state.summary.timings.push(ssh_check_timing);
            state.summary.timings.push(launch_timing);
            if launch_result.is_ok() {
                state.summary.vscode_state = if needs_background_prepare {
                    RuntimeState::Preparing
                } else {
                    RuntimeState::Launched
                };
                state.events.push(
                    EventComponent::Vscode,
                    EventAction::VscodeSetup,
                    EventOutcome::Success,
                    None,
                    Some(elapsed_ms(launch_started)),
                );
            }
        }
    }

    launch_result.map(|()| None)
}

/// Non-blocking VS Code launch coordinator (DF-CLOSE-07 / R-12):
/// 1. Runs fast local security/config preflight (fail-closed before spawning IDE).
/// 2. Launches native `code --new-window --remote...` immediately without waiting
///    for remote SSH / extension-helper round-trips.
/// 3. Schedules any required remote config application asynchronously after launch.
fn open_vscode_non_blocking(
    preflight: impl FnOnce() -> BridgeResult<()>,
    launch: impl FnOnce() -> BridgeResult<()>,
    schedule_configure: impl FnOnce(),
) -> BridgeResult<()> {
    preflight()?;
    launch()?;
    schedule_configure();
    Ok(())
}

#[allow(dead_code)]
fn open_vscode_with_setup(
    launch: impl FnOnce() -> BridgeResult<()>,
    configure: impl FnOnce() -> BridgeResult<()>,
) -> BridgeResult<Option<String>> {
    match configure() {
        Ok(()) => {
            launch()?;
            Ok(None)
        }
        // Opening the reviewed SSH target is still useful when the optional
        // pre-launch configuration connection cannot authenticate or is
        // transiently unavailable. VS Code owns its Remote-SSH authentication,
        // so surface the isolation failure as a warning instead of blocking the
        // launch. Security and configuration validation failures remain fatal.
        Err(code) if vscode_setup_allows_launch(&code) => {
            launch()?;
            Ok(Some(code))
        }
        Err(code) => Err(code),
    }
}

fn vscode_setup_allows_launch(code: &str) -> bool {
    matches!(
        code,
        "vscodeServerMissing"
            | "remoteNodeMissing"
            | "remoteNodeUnsupported"
            | "sshAuth"
            | "sshFailed"
            | "sshTimeout"
    )
}

#[cfg(test)]
mod vscode_launch_tests {
    use super::*;

    #[test]
    fn remote_setup_precedes_launch() {
        let calls = std::cell::RefCell::new(Vec::new());
        let warning = open_vscode_with_setup(
            || {
                calls.borrow_mut().push("launch");
                Ok(())
            },
            || {
                calls.borrow_mut().push("configure");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(warning, None);
        assert_eq!(*calls.borrow(), ["configure", "launch"]);
    }

    #[test]
    fn unsafe_remote_setup_prevents_launch() {
        let opened = std::cell::Cell::new(false);
        assert_eq!(
            open_vscode_with_setup(
                || {
                    opened.set(true);
                    Ok(())
                },
                || Err("unsafePath".into()),
            )
            .unwrap_err(),
            "unsafePath"
        );
        assert!(!opened.get());
    }

    #[test]
    fn missing_vscode_server_allows_bootstrap_with_warning() {
        let opened = std::cell::Cell::new(false);
        let warning = open_vscode_with_setup(
            || {
                opened.set(true);
                Ok(())
            },
            || Err("vscodeServerMissing".into()),
        )
        .unwrap();
        assert!(opened.get());
        assert_eq!(warning.as_deref(), Some("vscodeServerMissing"));
    }

    #[test]
    fn setup_transport_failure_does_not_block_remote_ssh_launch() {
        for code in [
            "sshAuth",
            "sshFailed",
            "sshTimeout",
            "remoteNodeMissing",
            "remoteNodeUnsupported",
        ] {
            let opened = std::cell::Cell::new(false);
            let warning = open_vscode_with_setup(
                || {
                    opened.set(true);
                    Ok(())
                },
                || Err(code.into()),
            )
            .unwrap();
            assert!(opened.get(), "{code} should not block VS Code");
            assert_eq!(warning.as_deref(), Some(code));
        }
    }

    #[test]
    fn failed_launch_is_reported_after_successful_setup() {
        assert_eq!(
            open_vscode_with_setup(|| Err("vscodeMissing".into()), || Ok(())).unwrap_err(),
            "vscodeMissing"
        );
    }

    #[test]
    fn timed_out_bridge_relays_stay_owned_until_connections_drain() {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};

        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: upstream.local_addr().unwrap().port(),
            protocol: ProxyProtocol::Http,
        };
        let relay = authenticated_relay::AuthenticatedRelay::start(
            endpoint,
            authenticated_relay::RelayMode::AiHttp,
        )
        .unwrap();
        let port = relay.port();
        let held = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let mut state = Store {
            ai_relay: Some(relay),
            ..Store::default()
        };

        assert_eq!(
            close_bridge_relays(&mut state, Instant::now()),
            ShutdownOutcome::TimedOut
        );
        assert!(state.ai_relay.is_none());
        assert_eq!(state.retiring_relays.len(), 1);

        drop(held);
        assert_eq!(
            reap_retiring_relays(&mut state, Instant::now() + Duration::from_secs(2)),
            ShutdownOutcome::Completed
        );
        assert!(state.retiring_relays.is_empty());
    }

    #[test]
    fn state_store_publishes_cached_summary_so_reads_never_block_behind_lock() {
        struct DummySsh;
        impl ssh::ManagedSsh for DummySsh {
            fn is_running(&mut self) -> BridgeResult<bool> {
                Ok(true)
            }
        }

        let store = StateStore::default();
        {
            let mut guard = store.lock().unwrap();
            guard.child = Some(Box::new(DummySsh));
            guard.summary.status = Status::Connected;
        }
        // Hold the exclusive mutex while verifying cached summary reads stay lock-free.
        let _held = store.lock().unwrap();
        assert!(store.try_lock().is_err());
        let cached = store.cached_summary();
        assert_eq!(cached.status, Status::Connected);
        assert_eq!(cached.target_platform, Some(TargetPlatform::Linux));
    }

    #[test]
    fn killing_tunnel_before_relay_drain_unblocks_active_remote_sockets_quickly() {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};

        struct TunnelHoldingSocket(Option<TcpStream>);
        impl ssh::ManagedSsh for TunnelHoldingSocket {
            fn is_running(&mut self) -> BridgeResult<bool> {
                Ok(true)
            }
        }
        impl Drop for TunnelHoldingSocket {
            fn drop(&mut self) {
                self.0.take();
            }
        }

        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: upstream.local_addr().unwrap().port(),
            protocol: ProxyProtocol::Http,
        };
        let relay = authenticated_relay::AuthenticatedRelay::start(
            endpoint,
            authenticated_relay::RelayMode::AiHttp,
        )
        .unwrap();
        let port = relay.port();
        let held = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let tunnel: Option<Box<dyn ssh::ManagedSsh>> =
            Some(Box::new(TunnelHoldingSocket(Some(held))));
        let mut teardown = Store {
            ai_relay: Some(relay),
            ..Store::default()
        };

        let started = Instant::now();
        // Matches disconnect_inner Phase 2: revoke, drop SSH tunnel first, then drain relays.
        if let Some(r) = teardown.ai_relay.as_ref() {
            r.revoke();
        }
        drop(tunnel);
        let outcome = close_bridge_relays(
            &mut teardown,
            Instant::now() + authenticated_relay::SHUTDOWN_BUDGET,
        );
        assert_eq!(outcome, ShutdownOutcome::Completed);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "relay should drain promptly once SSH tunnel closes"
        );
    }

    #[test]
    fn df_close_05_probe_candidate_endpoints_bounds_and_rejects_unsafe_targets() {
        // Empty and >8 candidate batches must be rejected to prevent subnet scanning.
        assert_eq!(
            probe_candidate_endpoints(vec![]).unwrap_err(),
            "invalidRequest"
        );
        let too_many: Vec<CandidateEndpointProbeInput> = (1..=9)
            .map(|i| CandidateEndpointProbeInput {
                host: format!("192.0.2.{i}"),
                port: 22,
            })
            .collect();
        assert_eq!(
            probe_candidate_endpoints(too_many).unwrap_err(),
            "invalidRequest"
        );

        // Loopback, link-local, unspecified, multicast, CIDR, wildcard, hostname, and port 0 are rejected locally without network calls.
        assert!(parse_safe_probe_unicast_ip("127.0.0.1").is_none());
        assert!(parse_safe_probe_unicast_ip("::1").is_none());
        assert!(parse_safe_probe_unicast_ip("169.254.1.2").is_none());
        assert!(parse_safe_probe_unicast_ip("fe80::1").is_none());
        assert!(parse_safe_probe_unicast_ip("0.0.0.0").is_none());
        assert!(parse_safe_probe_unicast_ip("224.0.0.1").is_none());
        assert!(parse_safe_probe_unicast_ip("192.168.1.0/24").is_none());
        assert!(parse_safe_probe_unicast_ip("192.168.1.*").is_none());
        assert!(parse_safe_probe_unicast_ip("example.com").is_none());
        assert!(parse_safe_probe_unicast_ip("192.168.1.25").is_some());
        assert!(parse_safe_probe_unicast_ip("10.0.0.8").is_some());
        assert!(parse_safe_probe_unicast_ip("fd00::42").is_some());

        let rejected = probe_candidate_endpoints(vec![
            CandidateEndpointProbeInput {
                host: "127.0.0.1".into(),
                port: 22,
            },
            CandidateEndpointProbeInput {
                host: "192.168.1.0/24".into(),
                port: 22,
            },
            CandidateEndpointProbeInput {
                host: "192.168.1.25".into(),
                port: 0,
            },
        ])
        .expect("probe returns per-item validation errors");
        assert_eq!(rejected.len(), 3);
        assert!(!rejected[0].reachable);
        assert_eq!(rejected[0].error.as_deref(), Some("invalidHost"));
        assert!(!rejected[1].reachable);
        assert_eq!(rejected[1].error.as_deref(), Some("invalidHost"));
        assert!(!rejected[2].reachable);
        assert_eq!(rejected[2].error.as_deref(), Some("invalidPort"));
    }

    #[test]
    fn df_close_07_ai_only_and_explicit_network_policies_never_touch_general_vscode_proxy() {
        let ep = Endpoint {
            local: ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 7897,
                protocol: ProxyProtocol::Http,
            },
            remote_port: 17897,
        };
        // AI-only (`proxy = None`) MUST NEVER apply general http.proxy / terminal proxy overrides.
        assert!(!should_apply_vscode_network(
            VscodeNetworkPolicy::FollowActiveProxy,
            None
        ));
        // DirectServerNetwork & PreserveExisting MUST NEVER overwrite existing user proxy settings even with active proxy.
        assert!(!should_apply_vscode_network(
            VscodeNetworkPolicy::DirectServerNetwork,
            Some(&ep)
        ));
        assert!(!should_apply_vscode_network(
            VscodeNetworkPolicy::PreserveExisting,
            Some(&ep)
        ));
        // Only FollowActiveProxy + active General Proxy triggers managed VS Code proxy isolation.
        assert!(should_apply_vscode_network(
            VscodeNetworkPolicy::FollowActiveProxy,
            Some(&ep)
        ));
    }

    #[test]
    fn df_close_07_high_latency_remote_setup_never_blocks_vscode_launch_and_unsafe_preflight_fails_closed(
    ) {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        // 1. High-latency remote SSH setup (500ms) runs in background; launch returns immediately (<100ms).
        let bg_done = Arc::new(AtomicBool::new(false));
        let bg_done_clone = Arc::clone(&bg_done);
        let launched = Arc::new(AtomicBool::new(false));
        let launched_clone = Arc::clone(&launched);
        let started = Instant::now();
        let bg_handle = std::cell::RefCell::new(None);
        open_vscode_non_blocking(
            || Ok(()),
            || {
                launched_clone.store(true, Ordering::SeqCst);
                Ok(())
            },
            || {
                let handle = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(450));
                    bg_done_clone.store(true, Ordering::SeqCst);
                });
                *bg_handle.borrow_mut() = Some(handle);
            },
        )
        .expect("non-blocking launch succeeds immediately");
        assert!(launched.load(Ordering::SeqCst));
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "VS Code launch must NOT block behind remote SSH setup (elapsed {:?})",
            started.elapsed()
        );
        assert!(
            !bg_done.load(Ordering::SeqCst),
            "background setup should still be running asynchronously"
        );
        bg_handle.into_inner().unwrap().join().unwrap();
        assert!(bg_done.load(Ordering::SeqCst));

        // 2. Unsafe preflight (fingerprint change / cancelled permit) blocks launch fail-closed.
        let opened = std::cell::Cell::new(false);
        let scheduled = std::cell::Cell::new(false);
        assert_eq!(
            open_vscode_non_blocking(
                || Err("sshConfigChanged".into()),
                || {
                    opened.set(true);
                    Ok(())
                },
                || scheduled.set(true),
            )
            .unwrap_err(),
            "sshConfigChanged"
        );
        assert!(!opened.get());
        assert!(!scheduled.get());
    }

    #[test]
    fn df_close_07_background_discovery_storm_coalesces_throttles_and_cancels_on_freeze() {
        let ops = session_ops::SessionOperationRegistry::default();
        let scheduler = task_scheduler::TaskScheduler::default();

        // First discovery acquires slot; concurrent duplicate is skipped (single-flight).
        let mut g1 = scheduler
            .try_acquire(
                "tool-discover:vps-01",
                task_scheduler::TaskPriority::Low,
                Some(42),
                Some(Duration::from_secs(10)),
                &ops,
            )
            .expect("first discovery acquires");
        assert_eq!(
            scheduler
                .try_acquire(
                    "tool-discover:vps-01",
                    task_scheduler::TaskPriority::Low,
                    Some(42),
                    Some(Duration::from_secs(10)),
                    &ops,
                )
                .err(),
            Some(task_scheduler::ScheduleSkipReason::DuplicateInFlight)
        );
        g1.mark_completed();
        drop(g1);

        // Immediately repeating within 10s window is throttled cleanly.
        assert_eq!(
            scheduler
                .try_acquire(
                    "tool-discover:vps-01",
                    task_scheduler::TaskPriority::Low,
                    Some(42),
                    Some(Duration::from_secs(10)),
                    &ops,
                )
                .err(),
            Some(task_scheduler::ScheduleSkipReason::RateLimited)
        );

        // Freezing generation (disconnect/cancel) cancels immediately before SSH.
        ops.freeze_generation(42);
        assert_eq!(
            scheduler
                .try_acquire(
                    "tool-discover:vps-01",
                    task_scheduler::TaskPriority::Low,
                    Some(42),
                    None,
                    &ops,
                )
                .err(),
            Some(task_scheduler::ScheduleSkipReason::FrozenOrStopping)
        );
    }
}
fn capability_ready(ssh_running: bool, status: Option<Status>) -> bool {
    ssh_running && status == Some(Status::Connected)
}

pub fn session_environment_command() -> BridgeResult<String> {
    let (_, session_id, _) = proxy_terminal_context()?;
    Ok(target_os::linux::session_environment_source_command(
        &session_id,
    ))
}
pub fn launch_manual_terminal() -> BridgeResult<()> {
    // AI-only bridges also need a plain remote terminal, not proxy exports.
    let (target_id, fingerprint) = connected_terminal_context()?;
    ssh::launch_manual_terminal(&target_id, &fingerprint)
}
pub fn config_preview(tool: String) -> BridgeResult<ConfigPreview> {
    let _operation = crate::desktop::updates::bridge_operation()?;
    let adapter = tool_adapter::by_name(&tool)?;
    config_preview_live(adapter)
}

pub fn config_apply(id: String, confirmed: bool) -> BridgeResult<()> {
    if !confirmed {
        return Err("confirmationRequired".into());
    }
    let _operation = crate::desktop::updates::bridge_operation()?;
    config_apply_live(id)
}

pub fn verify_tool(tool: String) -> BridgeResult<ToolVerificationResult> {
    verify_tool_for_generation(tool, None)
}
#[cfg(test)]
mod tests;
