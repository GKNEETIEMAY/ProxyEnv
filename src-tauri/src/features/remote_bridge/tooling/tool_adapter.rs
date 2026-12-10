use super::{BridgeResult, Summary};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ToolSupportBand {
    VerifiedCompatible,
    KnownUnsupported,
    UnknownFutureVersion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolVersionCapabilities {
    pub wire_api: &'static str,
    pub streaming_sse: bool,
    pub websockets: bool,
    pub safe_token_injection: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolVersionContract {
    pub tool: RemoteToolId,
    pub min_version: (u16, u16, u16),
    pub max_verified_version: (u16, u16, u16),
    pub evidence_ref: &'static str,
    pub capabilities: ToolVersionCapabilities,
}

/// Static auditable Codex & Claude Code version compatibility matrix (D08 + D09).
/// Upper-bounded so unverified future major/minor versions default to
/// `UnknownFutureVersion` (fail-closed) instead of blindly assuming compatibility.
pub static TOOL_VERSION_MATRIX: &[ToolVersionContract] = &[
    ToolVersionContract {
        tool: RemoteToolId::Codex,
        min_version: (0, 134, 0),
        max_verified_version: (0, 299, 999),
        evidence_ref: "routespan-v0.3.0:codex-responses-toml-contract@0.134.0-0.2xx",
        capabilities: ToolVersionCapabilities {
            wire_api: "responses",
            streaming_sse: true,
            websockets: false,
            safe_token_injection: true,
        },
    },
    ToolVersionContract {
        tool: RemoteToolId::Claude,
        min_version: (2, 1, 227),
        max_verified_version: (2, 2, 999),
        evidence_ref: "routespan-v0.3.0:claude-messages-settings-contract@2.1.227",
        capabilities: ToolVersionCapabilities {
            wire_api: "messages",
            streaming_sse: true,
            websockets: false,
            safe_token_injection: true,
        },
    },
];

/// Explicit Claude Code configuration precedence (D09):
/// Modifying `~/.claude/settings.json` (UserGlobalSettings) NEVER silently
/// overrides process environment variables (`ANTHROPIC_API_KEY`) or project-level
/// `.claude/settings.json`.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub enum ClaudeConfigPrecedence {
    ProcessEnv,
    ProjectSettings,
    UserGlobalSettings,
}

/// Typed remote loopback AI endpoint (D08 + D09 + D-T29).
/// Ensures remote tool configuration always points to the verified remote
/// loopback port (`127.0.0.1:<remote_port>`), never a local CC Switch port or
/// local Relay ingress port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedRemoteAiEndpoint {
    remote_port: u16,
}

impl VerifiedRemoteAiEndpoint {
    pub fn new(remote_port: u16) -> BridgeResult<Self> {
        if remote_port < 1024 {
            return Err("invalidPort".into());
        }
        Ok(Self { remote_port })
    }

    pub fn remote_port(self) -> u16 {
        self.remote_port
    }

    pub fn codex_base_url(self) -> String {
        format!("http://127.0.0.1:{}/v1", self.remote_port)
    }

    pub fn claude_base_url(self) -> String {
        format!("http://127.0.0.1:{}", self.remote_port)
    }
}

pub fn parse_tool_version(version: &str) -> Option<(u16, u16, u16)> {
    if !valid_version(version) {
        return None;
    }
    let mut fields = version.split('.');
    let major = fields.next()?.parse::<u16>().ok()?;
    let minor = fields.next()?.parse::<u16>().ok()?;
    let patch = fields.next()?.parse::<u16>().ok()?;
    fields.next().is_none().then_some((major, minor, patch))
}

pub fn evaluate_tool_version(tool: RemoteToolId, version: &str) -> ToolSupportBand {
    let Some(parsed) = parse_tool_version(version) else {
        return ToolSupportBand::KnownUnsupported;
    };
    let Some(contract) = TOOL_VERSION_MATRIX.iter().find(|entry| entry.tool == tool) else {
        return ToolSupportBand::KnownUnsupported;
    };
    if parsed < contract.min_version {
        ToolSupportBand::KnownUnsupported
    } else if parsed <= contract.max_verified_version {
        ToolSupportBand::VerifiedCompatible
    } else {
        ToolSupportBand::UnknownFutureVersion
    }
}

/// Validates a Codex model identifier so TOML / shell / config injection is
/// impossible (D08 + D-T28).
pub fn validate_safe_model_name(model: &str) -> BridgeResult<&str> {
    if model.is_empty()
        || model.len() > 256
        || model.contains("..")
        || model.contains("://")
        || model.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '"' | '\'' | '\\' | '`' | '$' | ';' | '|' | '&' | '[' | ']' | '<' | '>' | '#'
                )
        })
    {
        return Err("localCodexProfileInvalid".into());
    }
    Ok(model)
}

/// Validates a relative Codex model catalog filename (rejects absolute paths,
/// parent traversal `..`, control chars, and shell metacharacters, D08 + D-T28).
pub fn validate_safe_relative_catalog_path(path: &str) -> BridgeResult<&str> {
    if path.is_empty()
        || path.len() > 256
        || path.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '"' | '\'' | '\\' | '`' | '$' | ';' | '|' | '&' | '<' | '>' | ':'
                )
        })
    {
        return Err("unsafePath".into());
    }
    let parsed = Path::new(path);
    if parsed.is_absolute()
        || parsed
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("unsafePath".into());
    }
    Ok(path)
}

/// Safe TOML-parsed field merge for remote Codex `config.toml` (D08 + D-T26 + D-T28).
/// Preserves unrelated user providers, MCP servers, Skills, and preferences.
pub fn merge_codex_config_toml(
    existing: Option<&str>,
    endpoint: VerifiedRemoteAiEndpoint,
    profile_model: Option<&str>,
    catalog_rel_path: Option<&str>,
    allow_route_update: bool,
) -> BridgeResult<String> {
    let mut root: toml::Table = match existing {
        Some(text) if !text.trim().is_empty() => {
            toml::from_str(text).map_err(|_| "configConflict")?
        }
        _ => toml::Table::new(),
    };
    if !allow_route_update {
        let foreign_provider = root
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .and_then(|providers| providers.get("proxyenv_bridge"))
            .is_some();
        if foreign_provider {
            return Err("configConflict".into());
        }
    }
    if let Some(model) = profile_model.filter(|m| !m.is_empty()) {
        let safe_model = validate_safe_model_name(model)?;
        root.insert("model".into(), toml::Value::String(safe_model.to_owned()));
    }
    root.insert(
        "model_provider".into(),
        toml::Value::String("proxyenv_bridge".into()),
    );
    if let Some(catalog) = catalog_rel_path {
        let safe_catalog = validate_safe_relative_catalog_path(catalog)?;
        root.insert(
            "model_catalog_json".into(),
            toml::Value::String(safe_catalog.to_owned()),
        );
    }
    let providers = root
        .entry("model_providers".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or("configConflict")?;
    let mut bridge_provider = toml::Table::new();
    bridge_provider.insert(
        "name".into(),
        toml::Value::String("ProxyEnv Local Bridge".into()),
    );
    bridge_provider.insert(
        "base_url".into(),
        toml::Value::String(endpoint.codex_base_url()),
    );
    bridge_provider.insert("wire_api".into(), toml::Value::String("responses".into()));
    bridge_provider.insert("requires_openai_auth".into(), toml::Value::Boolean(false));
    bridge_provider.insert("supports_websockets".into(), toml::Value::Boolean(false));
    providers.insert(
        "proxyenv_bridge".into(),
        toml::Value::Table(bridge_provider),
    );
    toml::to_string(&root).map_err(|_| "remoteConfigWriteFailed".into())
}

/// Safe JSON-parsed field merge for remote Claude Code `settings.json` (D09 + D-T27 + D-T28).
/// Preserves permissions, hooks, MCP servers, plugins, and Skills; detects
/// conflicting API keys or foreign base URLs without importing real credentials.
pub fn merge_claude_settings_json(
    existing: Option<&str>,
    endpoint: VerifiedRemoteAiEndpoint,
    projected_model: Option<&str>,
    allow_route_update: bool,
) -> BridgeResult<String> {
    let mut root = match existing {
        Some(text) if !text.trim().is_empty() => {
            serde_json::from_str::<serde_json::Value>(text).map_err(|_| "configConflict")?
        }
        _ => serde_json::json!({}),
    };
    let obj = root.as_object_mut().ok_or("configConflict")?;
    if obj.contains_key("apiKeyHelper") {
        return Err("configConflict".into());
    }
    let env_val = obj
        .entry("env".to_owned())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let env = env_val.as_object_mut().ok_or("configConflict")?;
    if env.contains_key("ANTHROPIC_API_KEY") {
        return Err("configConflict".into());
    }
    if let Some(existing_token) = env.get("ANTHROPIC_AUTH_TOKEN").and_then(|v| v.as_str()) {
        if existing_token != "PROXY_MANAGED" {
            return Err("configConflict".into());
        }
    }
    if let Some(existing_url) = env.get("ANTHROPIC_BASE_URL").and_then(|v| v.as_str()) {
        let is_loopback_route = existing_url.starts_with("http://127.0.0.1:");
        if !allow_route_update || !is_loopback_route {
            return Err("configConflict".into());
        }
    }
    env.insert(
        "ANTHROPIC_BASE_URL".into(),
        serde_json::Value::String(endpoint.claude_base_url()),
    );
    env.insert(
        "ANTHROPIC_AUTH_TOKEN".into(),
        serde_json::Value::String("PROXY_MANAGED".into()),
    );
    if let Some(model) = projected_model.filter(|m| !m.is_empty()) {
        let safe_model = validate_safe_model_name(model)?;
        obj.insert(
            "model".into(),
            serde_json::Value::String(safe_model.to_owned()),
        );
    }
    serde_json::to_string(&root)
        .map(|s| format!("{s}\n"))
        .map_err(|_| "remoteConfigWriteFailed".into())
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolId {
    Codex,
    Claude,
}

impl RemoteToolId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolRouteMode {
    CcSwitch,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolRequestPolicy {
    Passthrough,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteConfigProjection {
    RouteOnly,
    RouteAndClientProfile,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolCompatibility {
    Compatible,
    Unsupported,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolInstallState {
    #[default]
    Unknown,
    Checking,
    Installed,
    Missing,
    Unsupported,
    Broken,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolInstallError {
    CliMissing,
    CliUnsupported,
    CliBroken,
    DependencyMissing,
    SshUnavailable,
    RemoteUnsupported,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteToolInstallation {
    pub tool: RemoteToolId,
    pub state: RemoteToolInstallState,
    pub version: Option<String>,
    pub checked_at: Option<u64>,
    pub error_code: Option<RemoteToolInstallError>,
    pub extension_state: RemoteToolInstallState,
    pub extension_version: Option<String>,
}

pub fn unknown_installations() -> Vec<RemoteToolInstallation> {
    adapters()
        .iter()
        .map(|adapter| RemoteToolInstallation {
            tool: adapter.id(),
            state: RemoteToolInstallState::Unknown,
            version: None,
            checked_at: None,
            error_code: None,
            extension_state: RemoteToolInstallState::Unknown,
            extension_version: None,
        })
        .collect()
}

pub(super) fn valid_version(version: &str) -> bool {
    let fields: Vec<_> = version.split('.').collect();
    fields.len() == 3
        && fields.iter().all(|field| {
            !field.is_empty()
                && field.len() <= 5
                && field.bytes().all(|byte| byte.is_ascii_digit())
                && (field.len() == 1 || !field.starts_with('0'))
                && field.parse::<u16>().is_ok()
        })
}

pub fn project_installation(
    tool: RemoteToolId,
    found: bool,
    runnable: bool,
    version: Option<&str>,
) -> RemoteToolInstallation {
    use RemoteToolInstallState::*;
    let version = version.filter(|value| valid_version(value));
    let (state, error_code) = if !found {
        (Missing, Some(RemoteToolInstallError::CliMissing))
    } else if !runnable || version.is_none() {
        (Broken, Some(RemoteToolInstallError::CliBroken))
    } else if by_id(tool).compatibility(version.unwrap_or_default())
        == RemoteToolCompatibility::Compatible
    {
        (Installed, None)
    } else {
        (Unsupported, Some(RemoteToolInstallError::CliUnsupported))
    };
    RemoteToolInstallation {
        tool,
        state,
        version: if found && runnable {
            version.map(str::to_owned)
        } else {
            None
        },
        checked_at: Some(super::observations::timestamp()),
        error_code,
        extension_state: RemoteToolInstallState::Unknown,
        extension_version: None,
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteToolVerification {
    #[default]
    NotConfigured,
    VerifyPending,
    Verified,
    AuthenticationRequired,
    RouteUnavailable,
    TimedOut,
    Failed,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteToolState {
    pub id: RemoteToolId,
    pub display_name: &'static str,
    pub configured: bool,
    pub verification: RemoteToolVerification,
    pub verification_supported: bool,
    pub supported_route_modes: &'static [RemoteToolRouteMode],
    pub request_policy: RemoteToolRequestPolicy,
    pub config_projection: RemoteConfigProjection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteToolPlan {
    pub path: &'static str,
    pub content: String,
    pub launch: &'static str,
}

pub trait RemoteToolAdapter: Sync {
    fn id(&self) -> RemoteToolId;
    fn display_name(&self) -> &'static str;
    fn config_path(&self) -> &'static str;
    fn launch(&self) -> &'static str;
    fn render(&self, port: u16, profile_model: Option<&str>) -> String;
    fn request_policy(&self) -> RemoteToolRequestPolicy;
    fn config_projection(&self) -> RemoteConfigProjection;
    fn configured(&self, summary: &Summary) -> bool;
    fn set_configured(&self, summary: &mut Summary, configured: bool);
    fn verification(&self, summary: &Summary) -> RemoteToolVerification;
    fn set_verification(&self, summary: &mut Summary, verification: RemoteToolVerification);
    fn compatibility(&self, version: &str) -> RemoteToolCompatibility;
    fn verification_supported(&self) -> bool {
        false
    }

    fn detect(&self, version: &str) -> bool {
        self.compatibility(version) == RemoteToolCompatibility::Compatible
    }

    fn inspect(&self, summary: &Summary) -> RemoteToolState {
        let configured = self.configured(summary);
        RemoteToolState {
            id: self.id(),
            display_name: self.display_name(),
            configured,
            verification: self.verification(summary),
            verification_supported: self.verification_supported()
                && summary
                    .tool_installations
                    .iter()
                    .find(|tool| tool.tool == self.id())
                    .is_none_or(|tool| tool.state == RemoteToolInstallState::Installed),
            supported_route_modes: self.supported_route_modes(),
            request_policy: self.request_policy(),
            config_projection: self.config_projection(),
        }
    }

    fn preview(&self, port: u16, profile_model: Option<&str>) -> RemoteToolPlan {
        RemoteToolPlan {
            path: self.config_path(),
            content: self.render(port, profile_model),
            launch: self.launch(),
        }
    }

    fn apply(&self, summary: &mut Summary) {
        if self.verification_supported() {
            summary.diagnostics.ai_route_verification.reset();
        }
        self.set_configured(summary, true);
        self.set_verification(summary, RemoteToolVerification::VerifyPending);
    }

    fn restore(&self, summary: &mut Summary) {
        if self.verification_supported() {
            summary.diagnostics.ai_route_verification.reset();
        }
        self.set_configured(summary, false);
        self.set_verification(summary, RemoteToolVerification::NotConfigured);
    }

    fn verify(&self, summary: &mut Summary, verification: RemoteToolVerification) {
        if self.configured(summary) && self.verification_supported() {
            if verification == RemoteToolVerification::VerifyPending {
                summary.diagnostics.ai_route_verification.reset();
            }
            self.set_verification(summary, verification);
        }
    }

    fn supported_route_modes(&self) -> &'static [RemoteToolRouteMode] {
        &[RemoteToolRouteMode::CcSwitch]
    }
}

struct CodexCliAdapter;
struct ClaudeCliAdapter;

impl RemoteToolAdapter for CodexCliAdapter {
    fn id(&self) -> RemoteToolId {
        RemoteToolId::Codex
    }

    fn display_name(&self) -> &'static str {
        "Codex CLI"
    }

    fn config_path(&self) -> &'static str {
        "~/.codex/config.toml"
    }

    fn launch(&self) -> &'static str {
        "codex"
    }

    fn render(&self, port: u16, profile_model: Option<&str>) -> String {
        let model = profile_model
            .and_then(|value| validate_safe_model_name(value).ok())
            .unwrap_or("<local-selected-model>");
        let Ok(endpoint) = VerifiedRemoteAiEndpoint::new(port) else {
            return String::new();
        };
        // Preview rendering uses the exact same injection-safe TOML serializer as
        // production merges while preserving the "<local-selected-model>" placeholder.
        let mut root: toml::Table = merge_codex_config_toml(
            None,
            endpoint,
            None,
            Some("proxyenv-codex-model-catalog.json"),
            true,
        )
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default();
        root.insert("model".into(), toml::Value::String(model.to_owned()));
        toml::to_string(&root).unwrap_or_default()
    }

    fn request_policy(&self) -> RemoteToolRequestPolicy {
        RemoteToolRequestPolicy::Passthrough
    }

    fn config_projection(&self) -> RemoteConfigProjection {
        RemoteConfigProjection::RouteAndClientProfile
    }

    fn configured(&self, summary: &Summary) -> bool {
        summary.codex_configured
    }

    fn set_configured(&self, summary: &mut Summary, configured: bool) {
        summary.codex_configured = configured;
    }

    fn verification(&self, summary: &Summary) -> RemoteToolVerification {
        summary.codex_verification
    }

    fn set_verification(&self, summary: &mut Summary, verification: RemoteToolVerification) {
        summary.codex_verification = verification;
    }

    fn compatibility(&self, version: &str) -> RemoteToolCompatibility {
        if evaluate_tool_version(RemoteToolId::Codex, version)
            == ToolSupportBand::VerifiedCompatible
        {
            RemoteToolCompatibility::Compatible
        } else {
            RemoteToolCompatibility::Unsupported
        }
    }
}

impl RemoteToolAdapter for ClaudeCliAdapter {
    fn id(&self) -> RemoteToolId {
        RemoteToolId::Claude
    }

    fn display_name(&self) -> &'static str {
        "Claude Code CLI"
    }

    fn config_path(&self) -> &'static str {
        "~/.claude/settings.json"
    }

    fn launch(&self) -> &'static str {
        "claude"
    }

    fn render(&self, port: u16, _profile_model: Option<&str>) -> String {
        VerifiedRemoteAiEndpoint::new(port)
            .and_then(|endpoint| merge_claude_settings_json(None, endpoint, None, true))
            .unwrap_or_default()
    }

    fn request_policy(&self) -> RemoteToolRequestPolicy {
        RemoteToolRequestPolicy::Passthrough
    }

    fn config_projection(&self) -> RemoteConfigProjection {
        RemoteConfigProjection::RouteOnly
    }

    fn configured(&self, summary: &Summary) -> bool {
        summary.claude_configured
    }

    fn set_configured(&self, summary: &mut Summary, configured: bool) {
        summary.claude_configured = configured;
    }

    fn verification(&self, summary: &Summary) -> RemoteToolVerification {
        summary.claude_verification
    }

    fn set_verification(&self, summary: &mut Summary, verification: RemoteToolVerification) {
        summary.claude_verification = verification;
    }

    fn verification_supported(&self) -> bool {
        true
    }

    fn compatibility(&self, version: &str) -> RemoteToolCompatibility {
        if evaluate_tool_version(RemoteToolId::Claude, version)
            == ToolSupportBand::VerifiedCompatible
        {
            RemoteToolCompatibility::Compatible
        } else {
            RemoteToolCompatibility::Unsupported
        }
    }
}

static CODEX: CodexCliAdapter = CodexCliAdapter;
static CLAUDE: ClaudeCliAdapter = ClaudeCliAdapter;
static ADAPTERS: [&dyn RemoteToolAdapter; 2] = [&CODEX, &CLAUDE];

pub fn adapters() -> &'static [&'static dyn RemoteToolAdapter] {
    &ADAPTERS
}

pub fn by_id(id: RemoteToolId) -> &'static dyn RemoteToolAdapter {
    match id {
        RemoteToolId::Codex => &CODEX,
        RemoteToolId::Claude => &CLAUDE,
    }
}

pub fn by_name(id: &str) -> BridgeResult<&'static dyn RemoteToolAdapter> {
    adapters()
        .iter()
        .copied()
        .find(|adapter| adapter.id().as_str() == id)
        .ok_or_else(|| "invalidRequest".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_profile_changes_invalidate_in_flight_and_cached_model_proof() {
        use super::super::observations::DiagnosticState;
        let mut summary = Summary::default();
        CLAUDE.apply(&mut summary);
        let old = summary.diagnostics.ai_route_verification.begin();
        CLAUDE.apply(&mut summary);
        assert!(!summary
            .diagnostics
            .ai_route_verification
            .finish(old, None, 10));
        assert_eq!(
            summary.diagnostics.ai_route_verification.state,
            DiagnosticState::NotTested
        );
        let current = summary.diagnostics.ai_route_verification.begin();
        summary
            .diagnostics
            .ai_route_verification
            .finish(current, None, 12);
        CODEX.apply(&mut summary);
        assert_eq!(
            summary.diagnostics.ai_route_verification.state,
            DiagnosticState::Passed,
            "Codex configuration must not invalidate independent Claude proof"
        );
        CLAUDE.restore(&mut summary);
        assert_eq!(
            summary.diagnostics.ai_route_verification.state,
            DiagnosticState::NotTested
        );
    }

    #[test]
    fn registry_contains_unique_supported_cli_adapters() {
        assert_eq!(adapters().len(), 2);
        assert_ne!(adapters()[0].id(), adapters()[1].id());
        assert!(by_name("openclaw").is_err());
        for adapter in adapters() {
            assert_eq!(
                adapter.supported_route_modes(),
                &[RemoteToolRouteMode::CcSwitch]
            );
            assert!(!adapter.config_path().is_empty());
            assert!(!adapter.launch().is_empty());
        }
        assert_eq!(CODEX.request_policy(), RemoteToolRequestPolicy::Passthrough);
        assert_eq!(
            CLAUDE.request_policy(),
            RemoteToolRequestPolicy::Passthrough
        );
    }

    #[test]
    fn adapters_own_version_compatibility_and_configuration_content() {
        assert!(CODEX.detect("0.134.0"));
        assert!(!CODEX.detect("0.133.9"));
        assert!(!CLAUDE.detect("2.1.226"));
        assert!(CLAUDE.detect("2.1.227"));
        assert!(CLAUDE.detect("2.2.0"));
        assert!(!CLAUDE.detect("3.0.0"));
        assert!(!CLAUDE.detect("1.9.9"));
        assert!(CODEX
            .preview(25721, Some("deepseek-flash"))
            .content
            .contains("model_provider"));
        assert!(CODEX
            .preview(25721, Some("deepseek-flash"))
            .content
            .contains("requires_openai_auth = false"));
        assert!(CODEX
            .preview(25721, Some("deepseek-flash"))
            .content
            .contains("model = \"deepseek-flash\""));
        assert!(CODEX
            .preview(25721, Some("deepseek-flash"))
            .content
            .contains("model_catalog_json"));
        assert!(CODEX
            .preview(25721, Some("deepseek-flash"))
            .content
            .contains("supports_websockets = false"));
        assert!(!CODEX
            .preview(25721, Some("deepseek-flash"))
            .content
            .contains("requires_openai_auth = true"));
        assert!(CLAUDE
            .preview(25721, None)
            .content
            .contains("ANTHROPIC_BASE_URL"));
        assert_eq!(CODEX.config_path(), "~/.codex/config.toml");
        assert_eq!(CODEX.launch(), "codex");
        assert_eq!(CLAUDE.config_path(), "~/.claude/settings.json");
        assert_eq!(CLAUDE.launch(), "claude");
    }

    #[test]
    fn configured_state_remains_pending_until_real_verification() {
        let mut summary = Summary::default();
        for adapter in adapters() {
            assert_eq!(
                adapter.verification(&summary),
                RemoteToolVerification::NotConfigured
            );
            adapter.apply(&mut summary);
            let state = adapter.inspect(&summary);
            assert!(state.configured);
            assert_eq!(state.verification, RemoteToolVerification::VerifyPending);
            adapter.restore(&mut summary);
        }
    }

    #[test]
    fn serialized_state_is_allowlisted_and_uses_stable_wire_names() {
        let mut summary = Summary::default();
        CODEX.apply(&mut summary);
        let value = serde_json::to_value(CODEX.inspect(&summary)).expect("serialize tool state");

        assert_eq!(value["id"], "codex");
        assert_eq!(value["displayName"], "Codex CLI");
        assert_eq!(value["configured"], true);
        assert_eq!(value["verification"], "verifyPending");
        assert_eq!(value["verificationSupported"], false);
        assert_eq!(value["supportedRouteModes"][0], "ccSwitch");
        assert_eq!(value["requestPolicy"], "passthrough");
        assert_eq!(value["configProjection"], "routeAndClientProfile");
        assert_eq!(value.as_object().map(serde_json::Map::len), Some(8));
    }

    #[test]
    fn only_claude_accepts_a_real_verification_result_in_m6() {
        let mut summary = Summary::default();
        CODEX.apply(&mut summary);
        CLAUDE.apply(&mut summary);
        assert!(!CODEX.verification_supported());
        assert!(CLAUDE.verification_supported());

        CLAUDE.verify(&mut summary, RemoteToolVerification::Verified);
        assert_eq!(
            CLAUDE.verification(&summary),
            RemoteToolVerification::Verified
        );
        CODEX.verify(&mut summary, RemoteToolVerification::Verified);
        assert_eq!(
            CODEX.verification(&summary),
            RemoteToolVerification::VerifyPending
        );
    }

    #[test]
    fn d_t26_codex_version_bounds_and_toml_merge_preserve_user_fields() {
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Codex, "0.134.0"),
            ToolSupportBand::VerifiedCompatible
        );
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Codex, "0.133.9"),
            ToolSupportBand::KnownUnsupported
        );
        // Unverified future versions fail closed instead of blindly trusting semver.
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Codex, "0.200.0"),
            ToolSupportBand::VerifiedCompatible
        );
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Codex, "0.300.0"),
            ToolSupportBand::UnknownFutureVersion
        );
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Codex, "1.0.0"),
            ToolSupportBand::UnknownFutureVersion
        );
        assert!(CODEX.detect("0.200.0"));
        assert!(!CODEX.detect("0.300.0"));
        assert!(!CODEX.detect("1.0.0"));

        let existing = r#"
approval_policy = "on-request"
[mcp_servers.local_git]
command = "git-mcp"
[model_providers.custom_user]
base_url = "https://user-provider.invalid/v1"
"#;
        let endpoint = VerifiedRemoteAiEndpoint::new(25721).unwrap();
        let merged = merge_codex_config_toml(
            Some(existing),
            endpoint,
            Some("deepseek-r1"),
            Some("proxyenv-codex-model-catalog.json"),
            false,
        )
        .unwrap();
        let parsed: toml::Table = toml::from_str(&merged).unwrap();
        assert_eq!(parsed["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(
            parsed["mcp_servers"]["local_git"]["command"].as_str(),
            Some("git-mcp")
        );
        assert_eq!(
            parsed["model_providers"]["custom_user"]["base_url"].as_str(),
            Some("https://user-provider.invalid/v1")
        );
        assert_eq!(
            parsed["model_providers"]["proxyenv_bridge"]["base_url"].as_str(),
            Some("http://127.0.0.1:25721/v1")
        );
        assert_eq!(
            parsed["model_providers"]["proxyenv_bridge"]["wire_api"].as_str(),
            Some("responses")
        );
        assert_eq!(
            parsed["model_providers"]["proxyenv_bridge"]["requires_openai_auth"].as_bool(),
            Some(false)
        );
        assert_eq!(
            parsed["model_providers"]["proxyenv_bridge"]["supports_websockets"].as_bool(),
            Some(false)
        );
        // Pre-existing proxyenv_bridge without allow_route_update -> configConflict
        assert_eq!(
            merge_codex_config_toml(Some(&merged), endpoint, Some("deepseek-r1"), None, false)
                .unwrap_err(),
            "configConflict"
        );
    }

    #[test]
    fn d_t27_claude_version_bounds_and_json_merge_detect_conflicts_and_preserve_fields() {
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Claude, "2.1.227"),
            ToolSupportBand::VerifiedCompatible
        );
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Claude, "2.2.0"),
            ToolSupportBand::VerifiedCompatible
        );
        assert_eq!(
            evaluate_tool_version(RemoteToolId::Claude, "2.3.0"),
            ToolSupportBand::UnknownFutureVersion
        );
        assert!(!CLAUDE.detect("2.3.0"));
        assert!(!CLAUDE.detect("3.0.0"));

        let existing = r#"{
            "permissions": {"allow": ["Bash(git status)"]},
            "hooks": {"PreToolUse": [{"matcher": "Bash"}]},
            "mcpServers": {"docs": {"command": "docs-mcp"}},
            "enabledPlugins": {"alpha": true}
        }"#;
        let endpoint = VerifiedRemoteAiEndpoint::new(26721).unwrap();
        let merged = merge_claude_settings_json(Some(existing), endpoint, None, false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(parsed["permissions"]["allow"][0], "Bash(git status)");
        assert_eq!(parsed["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(parsed["mcpServers"]["docs"]["command"], "docs-mcp");
        assert_eq!(parsed["enabledPlugins"]["alpha"], true);
        assert_eq!(
            parsed["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:26721"
        );
        assert_eq!(parsed["env"]["ANTHROPIC_AUTH_TOKEN"], "PROXY_MANAGED");

        // Conflicts: existing apiKeyHelper, ANTHROPIC_API_KEY, foreign token, or foreign URL
        for conflicting in [
            r#"{"apiKeyHelper":"/usr/local/bin/key-helper"}"#,
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-real-secret"}}"#,
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"real-user-token"}}"#,
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.anthropic.com"}}"#,
        ] {
            assert_eq!(
                merge_claude_settings_json(Some(conflicting), endpoint, None, false).unwrap_err(),
                "configConflict",
                "{conflicting}"
            );
        }
    }

    #[test]
    fn d_t28_and_d_t29_reject_injection_and_bind_only_verified_remote_loopback_port() {
        let local_cc_port = 15721u16;
        let local_relay_port = 51234u16;
        let verified_remote = VerifiedRemoteAiEndpoint::new(25721).unwrap();
        assert_ne!(verified_remote.remote_port(), local_cc_port);
        assert_ne!(verified_remote.remote_port(), local_relay_port);
        assert!(VerifiedRemoteAiEndpoint::new(80).is_err());

        // Injection strings in model name or catalog path MUST fail closed!
        for bad_model in [
            "evil\"\n[model_providers.pwn]\nbase_url=\"http://evil.test\"",
            "model; rm -rf /",
            "model$(whoami)",
            "https://evil.test/model",
            "../secret",
        ] {
            assert!(validate_safe_model_name(bad_model).is_err(), "{bad_model}");
            assert!(
                merge_codex_config_toml(None, verified_remote, Some(bad_model), None, false)
                    .is_err()
            );
            // Direct adapter preview also sanitizes malicious model strings safely.
            let rendered = CODEX.render(verified_remote.remote_port(), Some(bad_model));
            assert!(!rendered.contains("pwn") && !rendered.contains("whoami"));
            assert!(toml::from_str::<toml::Table>(&rendered).is_ok());
        }
        for bad_catalog in [
            "../outside.json",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "models.json;id",
        ] {
            assert!(
                validate_safe_relative_catalog_path(bad_catalog).is_err(),
                "{bad_catalog}"
            );
            assert!(
                merge_codex_config_toml(None, verified_remote, None, Some(bad_catalog), false)
                    .is_err()
            );
        }

        // Config exclusively points to verified remote loopback port, never local CC or local Relay.
        let codex_cfg =
            merge_codex_config_toml(None, verified_remote, Some("gpt-5"), None, false).unwrap();
        assert!(codex_cfg.contains("http://127.0.0.1:25721/v1"));
        assert!(!codex_cfg.contains(&local_cc_port.to_string()));
        assert!(!codex_cfg.contains(&local_relay_port.to_string()));
        let claude_cfg = merge_claude_settings_json(None, verified_remote, None, false).unwrap();
        assert!(claude_cfg.contains("http://127.0.0.1:25721"));
        assert!(!claude_cfg.contains(&local_cc_port.to_string()));
        assert!(!claude_cfg.contains(&local_relay_port.to_string()));
    }
}
