//! AI HTTP request allowlist and per-tool route scope policy (D02, D05, D06).
//!
//! This module is a pure policy evaluator consulted by `AuthenticatedRelay` and
//! `codex_relay` — it is NOT a second Relay implementation.
//!
//! Security invariants:
//! - Never trusts client-supplied headers (`User-Agent`, `X-Tool`, etc.) as
//!   tool identity; enforces strict `(method, normalized_path)` allowlists from
//!   the verified CC Switch contract (`cc_compatibility::CC_COMPATIBILITY_MATRIX`).
//! - Rejects `/status`, `/health`, management routes, path traversal (`..`,
//!   encoded dots/slashes, double slashes, NUL bytes), `CONNECT`, WebSocket
//!   upgrades, and arbitrary destinations.
//! - Revoking one tool (`codex` or `claude`) immediately blocks that tool's
//!   dedicated paths without interrupting the other authorized tool.

use super::{
    cc_compatibility::{self, CcContractId},
    tool_adapter::RemoteToolId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct AiToolScope {
    pub codex_enabled: bool,
    pub claude_enabled: bool,
}

impl AiToolScope {
    pub(in crate::features::remote_bridge) const fn all() -> Self {
        Self {
            codex_enabled: true,
            claude_enabled: true,
        }
    }

    #[cfg(test)]
    pub(in crate::features::remote_bridge) const fn for_tools(codex: bool, claude: bool) -> Self {
        Self {
            codex_enabled: codex,
            claude_enabled: claude,
        }
    }

    pub(in crate::features::remote_bridge) fn set_enabled(
        &mut self,
        tool: RemoteToolId,
        enabled: bool,
    ) {
        match tool {
            RemoteToolId::Codex => self.codex_enabled = enabled,
            RemoteToolId::Claude => self.claude_enabled = enabled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct AiRoutePolicy {
    pub contract_id: CcContractId,
    pub tool_scope: AiToolScope,
}

impl Default for AiRoutePolicy {
    fn default() -> Self {
        Self {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::all(),
        }
    }
}

fn path_contains_unsafe_segments(path_only: &str) -> bool {
    if !path_only.starts_with('/') || path_only.starts_with("//") {
        return true;
    }
    let lower = path_only.to_ascii_lowercase();
    lower.contains("..")
        || lower.contains("//")
        || lower.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
        || path_only.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_forbidden_management_or_internal_path(path_only: &str) -> bool {
    let lower = path_only.to_ascii_lowercase();
    lower == "/health"
        || lower == "/status"
        || lower.starts_with("/health/")
        || lower.starts_with("/status/")
        || lower.starts_with("/admin")
        || lower.starts_with("/proxy")
        || lower.starts_with("/internal")
        || lower.starts_with("/debug")
        || lower.starts_with("/metrics")
}

fn requests_websocket_or_upgrade(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("upgrade")
            || name.eq_ignore_ascii_case("sec-websocket-key")
            || (name.eq_ignore_ascii_case("connection")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade")))
    })
}

/// Validates an authenticated AI HTTP request against the active CC Switch
/// contract and authorized per-tool route scope.
pub(in crate::features::remote_bridge) fn validate_ai_http_request(
    method: &str,
    normalized_path: &str,
    headers: &[(String, String)],
    policy: &AiRoutePolicy,
) -> Result<(), &'static str> {
    if requests_websocket_or_upgrade(headers) {
        return Err("aiPathForbidden");
    }
    if !matches!(method, "POST" | "GET") {
        return Err("aiPathForbidden");
    }
    let path_only = normalized_path
        .split_once('?')
        .map_or(normalized_path, |(p, _)| p);
    if path_contains_unsafe_segments(path_only)
        || is_forbidden_management_or_internal_path(path_only)
    {
        return Err("aiPathForbidden");
    }
    let contract = cc_compatibility::contract_by_id(policy.contract_id);
    let allowed_for_codex = policy.tool_scope.codex_enabled
        && contract.allows_route(RemoteToolId::Codex, method, path_only);
    let allowed_for_claude = policy.tool_scope.claude_enabled
        && contract.allows_route(RemoteToolId::Claude, method, path_only);
    if allowed_for_codex || allowed_for_claude {
        Ok(())
    } else {
        Err("aiPathForbidden")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d_t15_enforces_contract_path_allowlist_and_blocks_management_and_upgrades() {
        let v451 = AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::all(),
        };
        let v418 = AiRoutePolicy {
            contract_id: CcContractId::V4_0_18,
            tool_scope: AiToolScope::all(),
        };

        assert!(validate_ai_http_request("POST", "/v1/responses", &[], &v451).is_ok());
        assert!(validate_ai_http_request("POST", "/v1/responses/compact", &[], &v451).is_ok());
        assert!(validate_ai_http_request("POST", "/v1/responses/compact", &[], &v418).is_err());
        assert!(validate_ai_http_request("POST", "/v1/messages", &[], &v451).is_ok());
        assert!(validate_ai_http_request("GET", "/v1/models?limit=10", &[], &v451).is_ok());

        for (method, path) in [
            ("GET", "/status"),
            ("GET", "/health"),
            ("GET", "/admin/providers"),
            ("POST", "/v1/chat/completions"),
            ("DELETE", "/v1/responses"),
            ("HEAD", "/v1/models"),
            ("POST", "/v1/../status"),
            ("POST", "/v1/%2e%2e/status"),
            ("POST", "//127.0.0.1/v1/responses"),
            ("GET", "/"),
        ] {
            assert_eq!(
                validate_ai_http_request(method, path, &[], &v451),
                Err("aiPathForbidden"),
                "{method} {path}"
            );
        }

        // WebSocket upgrade rejected
        assert_eq!(
            validate_ai_http_request(
                "GET",
                "/v1/responses",
                &[
                    ("Connection".into(), "Upgrade".into()),
                    ("Upgrade".into(), "websocket".into())
                ],
                &v451
            ),
            Err("aiPathForbidden")
        );
    }

    #[test]
    fn d_t25_tool_scope_isolates_codex_and_claude_independently() {
        let codex_only = AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::for_tools(true, false),
        };
        assert!(validate_ai_http_request("POST", "/v1/responses", &[], &codex_only).is_ok());
        assert_eq!(
            validate_ai_http_request("POST", "/v1/messages", &[], &codex_only),
            Err("aiPathForbidden")
        );

        // Forged client header claiming codex MUST NOT unlock claude path.
        assert_eq!(
            validate_ai_http_request(
                "POST",
                "/v1/messages",
                &[("X-Tool".into(), "codex".into())],
                &codex_only
            ),
            Err("aiPathForbidden")
        );

        let claude_only = AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::for_tools(false, true),
        };
        assert!(validate_ai_http_request("POST", "/v1/messages", &[], &claude_only).is_ok());
        assert_eq!(
            validate_ai_http_request("POST", "/v1/responses", &[], &claude_only),
            Err("aiPathForbidden")
        );

        let none = AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::for_tools(false, false),
        };
        assert_eq!(
            validate_ai_http_request("GET", "/v1/models", &[], &none),
            Err("aiPathForbidden")
        );
    }

    #[test]
    fn df_t01_ai_path_filter_blocks_all_unsafe_segments_and_control_bytes() {
        let policy = AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::all(),
        };
        for unsafe_path in [
            "v1/responses",
            "//v1/responses",
            "/v1//responses",
            "/v1/../responses",
            "/v1\\responses",
            "/v1/%2e/responses",
            "/v1/%2E%2E/responses",
            "/v1/%2fresponses",
            "/v1/%2Fresponses",
            "/v1/%5cresponses",
            "/v1/%5Cresponses",
            "/v1/responses%00",
            "/v1/responses\x01",
            "/v1/responses\x1f",
            "/v1/responses\x7f",
        ] {
            assert!(
                path_contains_unsafe_segments(unsafe_path),
                "expected unsafe: {unsafe_path:?}"
            );
            assert_eq!(
                validate_ai_http_request("POST", unsafe_path, &[], &policy),
                Err("aiPathForbidden"),
                "expected forbidden: {unsafe_path:?}"
            );
        }
        assert!(!path_contains_unsafe_segments("/v1/responses"));
        assert!(!path_contains_unsafe_segments("/v1/messages"));
        assert!(!path_contains_unsafe_segments("/v1/models"));
        assert!(validate_ai_http_request("POST", "/v1/responses", &[], &policy).is_ok());
    }
}
