//! Shared dynamic Relay route state, authoritative admission gate state machine,
//! protocol hot-migration compatibility rules, indivisible route bindings, and
//! drain reports (DR01–DR06, C-F07).

use crate::features::proxy::{ProxyEndpoint, ProxyProtocol};

/// Single authoritative ingress gate state enforced inside `Session::connections`
/// for BOTH Linux and Windows relays (C-F07).
///
/// Invariants:
/// - `set_enabled(true)` ONLY transitions `Paused -> Active`. It can NEVER reopen
///   `VerificationPending`, `Migrating`, `CleanupIncomplete`, or `Revoked`.
/// - `Revoked` is permanently terminal.
/// - `CleanupIncomplete` stays closed until `entries.is_empty()` is verified and
///   an explicit `recheck_cleanup_drained()` transitions it to `Paused`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) enum RelayGateState {
    VerificationPending,
    Active,
    Migrating { staged_generation: u64 },
    Paused,
    CleanupIncomplete { staged_generation: u64 },
    Revoked,
}

impl RelayGateState {
    pub(in crate::features::remote_bridge) fn allows_traffic(self) -> bool {
        matches!(self, Self::Active)
    }

    pub(in crate::features::remote_bridge) fn is_cleanup_incomplete(self) -> bool {
        matches!(self, Self::CleanupIncomplete { .. })
    }

    #[cfg(test)]
    pub(in crate::features::remote_bridge) fn is_revoked(self) -> bool {
        matches!(self, Self::Revoked)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) enum RelayMode {
    General(ProxyProtocol),
    AiHttp,
    #[cfg(test)]
    FixtureHttp,
}

/// Checks whether migrating an active network lane from `active` protocol to
/// `candidate` protocol is safe without changing the remote endpoint or
/// rewriting running remote process environment variables (DR05).
pub(in crate::features::remote_bridge) fn protocols_compatible_for_hot_migration(
    active: ProxyProtocol,
    candidate: ProxyProtocol,
) -> bool {
    matches!(
        (active, candidate),
        (
            ProxyProtocol::Http,
            ProxyProtocol::Http | ProxyProtocol::Mixed
        ) | (
            ProxyProtocol::Socks5,
            ProxyProtocol::Socks5 | ProxyProtocol::Mixed
        ) | (ProxyProtocol::Mixed, ProxyProtocol::Mixed)
    )
}

/// Indivisible, generation-bound upstream routing snapshot published atomically
/// by an authorized migration transaction (DR01 + DR02).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct RouteBinding {
    pub route_generation: u64,
    pub upstream: ProxyEndpoint,
    pub mode: RelayMode,
    pub proxy_identity: Option<String>,
    pub active_proxy_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct RouteDrainReport {
    pub staged_generation: u64,
    pub closed_count: usize,
    pub pending_connections: usize,
    pub timed_out: bool,
}

impl RouteDrainReport {
    pub(in crate::features::remote_bridge) fn complete(self) -> bool {
        self.pending_connections == 0 && !self.timed_out
    }
}
