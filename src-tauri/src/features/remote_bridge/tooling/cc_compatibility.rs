//! Static auditable CC Switch version & HTTP API compatibility matrix (D02).
//!
//! Design invariants:
//! - Compatibility is decided jointly by verified installation version AND live
//!   service health/mode evidence. `/health` success alone NEVER upgrades an
//!   unknown or incompatible version to compatible.
//! - Future versions beyond the verified upper bound default to `UnknownVersion`
//!   (fail-closed) rather than blindly trusting semver minor/major bumps.
//! - RouteSpan first edition supports CC Switch **routing** mode only; `direct`
//!   mode is not a bridge upstream (and RouteSpan never rewrites CC Switch to
//!   routing mode), and `aggregation` mode remains explicitly unsupported until
//!   audited separately.
//! - All local probes use loopback-only, `no_proxy`, no redirects, strict
//!   timeout (`350ms`), and bounded body reads (`<= 4096` bytes).

use super::cc_identity::{parse_semver_triplet, CcIdentityStatus, CcProcessIdentity, HostPlatform};
use serde::Serialize;
use std::{io::Read, time::Duration};

pub const LOCAL_HEALTH_TIMEOUT: Duration = Duration::from_millis(350);
pub const MAX_HEALTH_RESPONSE_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcContractId {
    V4_0_18,
    V4_0_51,
}

impl CcContractId {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V4_0_18 => "cc-switch-4.0.18",
            Self::V4_0_51 => "cc-switch-4.0.51",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcEvidenceLevel {
    SourceVerified,
    Unverified,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcRouteMode {
    Routing,
    Direct,
    Aggregation,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcCompatibilityStatus {
    Compatible,
    UnknownVersion,
    IncompatibleVersion,
    DirectModeOnly,
    AggregationUnsupported,
    HealthFailed,
    UntrustedProcess,
    UnsupportedPlatform,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CcContractCapabilities {
    pub streaming_sse: bool,
    pub http_chunked: bool,
    pub websockets: bool,
    pub model_list: bool,
    pub responses_compact: bool,
    pub claude_count_tokens: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CcHttpRouteRule {
    pub method: &'static str,
    pub path: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct CcVersionContract {
    pub id: CcContractId,
    pub min_version: (u16, u16, u16),
    pub max_version: (u16, u16, u16),
    pub evidence_level: CcEvidenceLevel,
    #[allow(dead_code)]
    pub upstream_source_ref: &'static str,
    pub capabilities: CcContractCapabilities,
    #[allow(dead_code)]
    pub codex_routes: &'static [CcHttpRouteRule],
    #[allow(dead_code)]
    pub claude_routes: &'static [CcHttpRouteRule],
}

const V4_0_18_CODEX_ROUTES: &[CcHttpRouteRule] = &[
    CcHttpRouteRule {
        method: "POST",
        path: "/v1/responses",
    },
    CcHttpRouteRule {
        method: "POST",
        path: "/responses",
    },
    CcHttpRouteRule {
        method: "GET",
        path: "/v1/models",
    },
    CcHttpRouteRule {
        method: "GET",
        path: "/models",
    },
];

const V4_0_51_CODEX_ROUTES: &[CcHttpRouteRule] = &[
    CcHttpRouteRule {
        method: "POST",
        path: "/v1/responses",
    },
    CcHttpRouteRule {
        method: "POST",
        path: "/responses",
    },
    CcHttpRouteRule {
        method: "POST",
        path: "/v1/responses/compact",
    },
    CcHttpRouteRule {
        method: "POST",
        path: "/responses/compact",
    },
    CcHttpRouteRule {
        method: "GET",
        path: "/v1/models",
    },
    CcHttpRouteRule {
        method: "GET",
        path: "/models",
    },
];

const SHARED_CLAUDE_ROUTES: &[CcHttpRouteRule] = &[
    CcHttpRouteRule {
        method: "POST",
        path: "/v1/messages",
    },
    CcHttpRouteRule {
        method: "POST",
        path: "/v1/messages/count_tokens",
    },
    CcHttpRouteRule {
        method: "GET",
        path: "/v1/models",
    },
    CcHttpRouteRule {
        method: "GET",
        path: "/models",
    },
];

/// Static auditable CC Switch version & API compatibility registry (D02).
/// Anchored to official tags `v4.0.18` and `v4.0.51` in `farion1231/cc-switch`.
/// Versions outside `[4.0.18, 4.0.51]` fail closed.
pub static CC_COMPATIBILITY_MATRIX: &[CcVersionContract] = &[
    CcVersionContract {
        id: CcContractId::V4_0_18,
        min_version: (4, 0, 18),
        max_version: (4, 0, 50),
        evidence_level: CcEvidenceLevel::SourceVerified,
        upstream_source_ref: "farion1231/cc-switch@v4.0.18:src-tauri/src/proxy/handlers.rs",
        capabilities: CcContractCapabilities {
            streaming_sse: true,
            http_chunked: true,
            websockets: false,
            model_list: true,
            responses_compact: false,
            claude_count_tokens: true,
        },
        codex_routes: V4_0_18_CODEX_ROUTES,
        claude_routes: SHARED_CLAUDE_ROUTES,
    },
    CcVersionContract {
        id: CcContractId::V4_0_51,
        min_version: (4, 0, 51),
        max_version: (4, 0, 51),
        evidence_level: CcEvidenceLevel::SourceVerified,
        upstream_source_ref: "farion1231/cc-switch@v4.0.51:src-tauri/src/proxy/server.rs",
        capabilities: CcContractCapabilities {
            streaming_sse: true,
            http_chunked: true,
            websockets: false,
            model_list: true,
            responses_compact: true,
            claude_count_tokens: true,
        },
        codex_routes: V4_0_51_CODEX_ROUTES,
        claude_routes: SHARED_CLAUDE_ROUTES,
    },
];

impl CcVersionContract {
    #[allow(dead_code)]
    pub fn allows_route(
        &self,
        tool: super::tool_adapter::RemoteToolId,
        method: &str,
        normalized_path_without_query: &str,
    ) -> bool {
        let rules = match tool {
            super::tool_adapter::RemoteToolId::Codex => self.codex_routes,
            super::tool_adapter::RemoteToolId::Claude => self.claude_routes,
        };
        rules
            .iter()
            .any(|rule| rule.method == method && rule.path == normalized_path_without_query)
    }
}

pub fn contract_by_id(id: CcContractId) -> &'static CcVersionContract {
    CC_COMPATIBILITY_MATRIX
        .iter()
        .find(|entry| entry.id == id)
        .expect("static contract id exists")
}

pub fn lookup_contract(version: &str) -> Result<&'static CcVersionContract, CcCompatibilityStatus> {
    let Some(parsed) = parse_semver_triplet(version) else {
        return Err(CcCompatibilityStatus::UnknownVersion);
    };
    if let Some(contract) = CC_COMPATIBILITY_MATRIX
        .iter()
        .find(|c| parsed >= c.min_version && parsed <= c.max_version)
    {
        return Ok(contract);
    }
    let lowest = CC_COMPATIBILITY_MATRIX
        .iter()
        .map(|c| c.min_version)
        .min()
        .unwrap_or((4, 0, 18));
    if parsed < lowest {
        Err(CcCompatibilityStatus::IncompatibleVersion)
    } else {
        // Newer minor/major or unverified future patch versions default to
        // UnknownVersion (fail-closed) rather than blindly assuming compatibility.
        Err(CcCompatibilityStatus::UnknownVersion)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CcHealthProbe {
    pub healthy: bool,
    pub mode: CcRouteMode,
    pub error_code: Option<&'static str>,
}

impl CcHealthProbe {
    pub fn healthy_routing() -> Self {
        Self {
            healthy: true,
            mode: CcRouteMode::Routing,
            error_code: None,
        }
    }

    pub fn failed(code: &'static str) -> Self {
        Self {
            healthy: false,
            mode: CcRouteMode::Unknown,
            error_code: Some(code),
        }
    }
}

fn parse_route_mode_label(raw: &str) -> CcRouteMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "routing" | "route" | "takeover" | "proxy" => CcRouteMode::Routing,
        "direct" | "passthrough" | "off" | "disabled" => CcRouteMode::Direct,
        "aggregation" | "aggregate" | "aggregator" => CcRouteMode::Aggregation,
        _ => CcRouteMode::Unknown,
    }
}

/// Executes a strictly local, bounded, no-proxy, no-redirect health probe
/// against `http://127.0.0.1:{local_port}/health` and extracts ONLY minimal
/// health + route mode evidence (never reading provider keys or upstream URLs).
pub fn probe_local_health(client: &reqwest::blocking::Client, local_port: u16) -> CcHealthProbe {
    let Ok(response) = client
        .get(format!("http://127.0.0.1:{local_port}/health"))
        .send()
    else {
        return CcHealthProbe::failed("ccHealthFailed");
    };
    if response.status() != reqwest::StatusCode::OK {
        return CcHealthProbe::failed("ccHealthFailed");
    }
    let mut bytes = Vec::new();
    if response
        .take(MAX_HEALTH_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_HEALTH_RESPONSE_BYTES
    {
        return CcHealthProbe::failed("ccHealthFailed");
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return CcHealthProbe::failed("ccHealthFailed");
    };
    if body.get("status").and_then(serde_json::Value::as_str) != Some("healthy") {
        return CcHealthProbe::failed("ccHealthFailed");
    }
    // Extract optional minimal mode indicator if exposed by /health (never fails
    // on v4.0.18's minimal `{"status":"healthy"}` schema).
    let mode = body
        .get("mode")
        .or_else(|| body.get("routeMode"))
        .or_else(|| body.get("proxyMode"))
        .and_then(serde_json::Value::as_str)
        .map(parse_route_mode_label)
        .unwrap_or_else(|| probe_local_status_mode_minimal(client, local_port));

    match mode {
        CcRouteMode::Direct => CcHealthProbe {
            healthy: true,
            mode: CcRouteMode::Direct,
            error_code: Some("ccDirectModeOnly"),
        },
        CcRouteMode::Aggregation => CcHealthProbe {
            healthy: true,
            mode: CcRouteMode::Aggregation,
            error_code: Some("ccAggregationUnsupported"),
        },
        CcRouteMode::Routing => CcHealthProbe::healthy_routing(),
        CcRouteMode::Unknown => CcHealthProbe {
            healthy: true,
            mode: CcRouteMode::Routing,
            error_code: None,
        },
    }
}

/// Optional local-only minimal mode probe against `/status` (NEVER forwarded to
/// remote host, NEVER stores provider names, keys, URLs, or full status JSON).
fn probe_local_status_mode_minimal(
    client: &reqwest::blocking::Client,
    local_port: u16,
) -> CcRouteMode {
    let Ok(response) = client
        .get(format!("http://127.0.0.1:{local_port}/status"))
        .send()
    else {
        return CcRouteMode::Unknown;
    };
    if response.status() != reqwest::StatusCode::OK {
        return CcRouteMode::Unknown;
    }
    let mut bytes = Vec::new();
    if response
        .take(MAX_HEALTH_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_HEALTH_RESPONSE_BYTES
    {
        return CcRouteMode::Unknown;
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return CcRouteMode::Unknown;
    };
    if let Some(mode) = body
        .get("mode")
        .or_else(|| body.get("proxy_mode"))
        .or_else(|| body.get("proxyMode"))
        .and_then(serde_json::Value::as_str)
    {
        return parse_route_mode_label(mode);
    }
    if body
        .get("aggregation_enabled")
        .or_else(|| body.get("aggregationEnabled"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return CcRouteMode::Aggregation;
    }
    if body.get("running").and_then(serde_json::Value::as_bool) == Some(false) {
        return CcRouteMode::Direct;
    }
    CcRouteMode::Routing
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CcCompatibilityVerdict {
    pub status: CcCompatibilityStatus,
    pub contract: Option<CcContractId>,
    pub evidence_level: CcEvidenceLevel,
    pub route_mode: CcRouteMode,
    pub error_code: Option<&'static str>,
}

pub fn evaluate_compatibility(
    host: HostPlatform,
    identity: &CcProcessIdentity,
    health: CcHealthProbe,
) -> CcCompatibilityVerdict {
    if !host.cc_discovery_supported() || identity.status == CcIdentityStatus::UnsupportedPlatform {
        return CcCompatibilityVerdict {
            status: CcCompatibilityStatus::UnsupportedPlatform,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: CcRouteMode::Unknown,
            error_code: Some("ccHostPlatformUnsupported"),
        };
    }
    if identity.status == CcIdentityStatus::UntrustedSource {
        return CcCompatibilityVerdict {
            status: CcCompatibilityStatus::UntrustedProcess,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: CcRouteMode::Unknown,
            error_code: Some("ccUntrustedProcess"),
        };
    }
    if !health.healthy {
        return CcCompatibilityVerdict {
            status: CcCompatibilityStatus::HealthFailed,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: health.mode,
            error_code: health.error_code.or(Some("ccHealthFailed")),
        };
    }
    if health.mode == CcRouteMode::Direct {
        return CcCompatibilityVerdict {
            status: CcCompatibilityStatus::DirectModeOnly,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: CcRouteMode::Direct,
            error_code: Some("ccDirectModeOnly"),
        };
    }
    if health.mode == CcRouteMode::Aggregation {
        return CcCompatibilityVerdict {
            status: CcCompatibilityStatus::AggregationUnsupported,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: CcRouteMode::Aggregation,
            error_code: Some("ccAggregationUnsupported"),
        };
    }
    let Some(version) = identity.version.as_deref() else {
        return CcCompatibilityVerdict {
            status: CcCompatibilityStatus::UnknownVersion,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: health.mode,
            error_code: Some("ccVersionUnknown"),
        };
    };
    match lookup_contract(version) {
        Ok(contract) => CcCompatibilityVerdict {
            status: CcCompatibilityStatus::Compatible,
            contract: Some(contract.id),
            evidence_level: contract.evidence_level,
            route_mode: CcRouteMode::Routing,
            error_code: None,
        },
        Err(CcCompatibilityStatus::IncompatibleVersion) => CcCompatibilityVerdict {
            status: CcCompatibilityStatus::IncompatibleVersion,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: health.mode,
            error_code: Some("ccVersionIncompatible"),
        },
        Err(_) => CcCompatibilityVerdict {
            status: CcCompatibilityStatus::UnknownVersion,
            contract: None,
            evidence_level: CcEvidenceLevel::Unverified,
            route_mode: health.mode,
            error_code: Some("ccVersionUnknown"),
        },
    }
}

pub fn build_local_probe_client() -> Result<reqwest::blocking::Client, &'static str> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(LOCAL_HEALTH_TIMEOUT)
        .build()
        .map_err(|_| "stateUnavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener},
        thread,
    };

    fn spawn_mock_cc(
        health_response: &'static [u8],
        status_response: Option<&'static [u8]>,
        delay: Duration,
    ) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = if status_response.is_some() { 2 } else { 1 };
        thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let payload = if head.starts_with("GET /status ") {
                    status_response
                        .unwrap_or(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                } else {
                    health_response
                };
                let _ = stream.write_all(payload);
                let _ = stream.flush();
            }
        });
        port
    }

    #[test]
    fn d_t05_matrix_distinguishes_v4_0_18_v4_0_51_and_rejects_unknown_future_versions() {
        let c18 = lookup_contract("4.0.18").unwrap();
        assert_eq!(c18.id, CcContractId::V4_0_18);
        assert_eq!(c18.id.as_str(), "cc-switch-4.0.18");
        assert!(c18.upstream_source_ref.contains("v4.0.18"));
        assert!(c18.capabilities.streaming_sse);
        assert!(!c18.capabilities.responses_compact);
        assert!(!c18.capabilities.websockets);
        assert!(contract_by_id(CcContractId::V4_0_18).allows_route(
            super::super::tool_adapter::RemoteToolId::Codex,
            "POST",
            "/v1/responses"
        ));
        assert!(!c18.allows_route(
            super::super::tool_adapter::RemoteToolId::Codex,
            "POST",
            "/v1/responses/compact"
        ));
        assert!(c18.allows_route(
            super::super::tool_adapter::RemoteToolId::Claude,
            "POST",
            "/v1/messages"
        ));
        assert!(!c18.allows_route(
            super::super::tool_adapter::RemoteToolId::Claude,
            "GET",
            "/status"
        ));
        assert!(!c18.allows_route(
            super::super::tool_adapter::RemoteToolId::Codex,
            "GET",
            "/health"
        ));

        let c51 = lookup_contract("4.0.51").unwrap();
        assert_eq!(c51.id, CcContractId::V4_0_51);
        assert_eq!(c51.id.as_str(), "cc-switch-4.0.51");
        assert!(c51.upstream_source_ref.contains("v4.0.51"));
        assert!(c51.capabilities.streaming_sse);
        assert!(c51.capabilities.responses_compact);
        assert!(!c51.capabilities.websockets);
        assert!(contract_by_id(CcContractId::V4_0_51).allows_route(
            super::super::tool_adapter::RemoteToolId::Codex,
            "POST",
            "/v1/responses/compact"
        ));
        assert!(!c51.allows_route(
            super::super::tool_adapter::RemoteToolId::Codex,
            "GET",
            "/status"
        ));

        assert_eq!(
            lookup_contract("4.0.17").unwrap_err(),
            CcCompatibilityStatus::IncompatibleVersion
        );
        assert_eq!(
            lookup_contract("3.9.9").unwrap_err(),
            CcCompatibilityStatus::IncompatibleVersion
        );
        // Future unverified versions must fail closed as UnknownVersion.
        assert_eq!(
            lookup_contract("4.0.52").unwrap_err(),
            CcCompatibilityStatus::UnknownVersion
        );
        assert_eq!(
            lookup_contract("4.1.0").unwrap_err(),
            CcCompatibilityStatus::UnknownVersion
        );
        assert_eq!(
            lookup_contract("5.0.0").unwrap_err(),
            CcCompatibilityStatus::UnknownVersion
        );
    }

    #[test]
    fn d_t05_and_d_t24_mock_fixtures_enforce_routing_direct_and_aggregation_modes() {
        let client = build_local_probe_client().unwrap();

        // v4.0.18 minimal /health + /status
        let port_v418 = spawn_mock_cc(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{\"status\":\"healthy\"}",
            Some(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n{\"running\":true}"),
            Duration::ZERO,
        );
        let probe_v418 = probe_local_health(&client, port_v418);
        assert!(probe_v418.healthy);
        assert_eq!(probe_v418.mode, CcRouteMode::Routing);

        // v4.0.51 routing mode
        let port_v451 = spawn_mock_cc(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 37\r\n\r\n{\"status\":\"healthy\",\"mode\":\"routing\"}",
            None,
            Duration::ZERO,
        );
        let probe_v451 = probe_local_health(&client, port_v451);
        assert!(probe_v451.healthy);
        assert_eq!(probe_v451.mode, CcRouteMode::Routing);

        // Direct mode rejected (not bridge upstream)
        let port_direct = spawn_mock_cc(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 36\r\n\r\n{\"status\":\"healthy\",\"mode\":\"direct\"}",
            None,
            Duration::ZERO,
        );
        let probe_direct = probe_local_health(&client, port_direct);
        assert_eq!(probe_direct.mode, CcRouteMode::Direct);
        assert_eq!(probe_direct.error_code, Some("ccDirectModeOnly"));

        // Aggregation mode rejected until audited
        let port_agg = spawn_mock_cc(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 41\r\n\r\n{\"status\":\"healthy\",\"mode\":\"aggregation\"}",
            None,
            Duration::ZERO,
        );
        let probe_agg = probe_local_health(&client, port_agg);
        assert_eq!(probe_agg.mode, CcRouteMode::Aggregation);
        assert_eq!(probe_agg.error_code, Some("ccAggregationUnsupported"));
    }

    #[test]
    fn d_t06_health_probe_rejects_timeout_malformed_redirect_and_oversized_body() {
        let client = build_local_probe_client().unwrap();

        // Redirect (302) must NOT be followed
        let port_redirect = spawn_mock_cc(
            b"HTTP/1.1 302 Found\r\nLocation: http://example.invalid/evil\r\nContent-Length: 0\r\n\r\n",
            None,
            Duration::ZERO,
        );
        assert!(!probe_local_health(&client, port_redirect).healthy);

        // Malformed JSON
        let port_malformed = spawn_mock_cc(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n{invalid!",
            None,
            Duration::ZERO,
        );
        assert!(!probe_local_health(&client, port_malformed).healthy);

        // Oversized (> 4096 bytes)
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port_huge = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 512];
                let _ = stream.read(&mut req);
                let pad = "a".repeat(5000);
                let body = format!("{{\"status\":\"healthy\",\"pad\":\"{pad}\"}}");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        assert!(!probe_local_health(&client, port_huge).healthy);

        // Timeout (> 350ms)
        let port_slow = spawn_mock_cc(
            b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"status\":\"healthy\"}",
            None,
            Duration::from_millis(600),
        );
        assert!(!probe_local_health(&client, port_slow).healthy);
    }
}
