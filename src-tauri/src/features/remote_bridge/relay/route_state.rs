//! Shared dynamic Relay route state, authoritative admission gate state machine,
//! protocol hot-migration compatibility rules, indivisible route bindings, and
//! drain reports (DR01–DR06, C-F07).

use super::ai_policy::AiRoutePolicy;
use crate::features::proxy::{ProxyEndpoint, ProxyProtocol};
use std::{
    sync::atomic::{AtomicU64, AtomicU8, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(in crate::features::remote_bridge) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) enum CutoffViolation {
    Revoked,
    Expired,
    ClockRollback,
}

const CUTOFF_ACTIVE: u8 = 0;
const CUTOFF_EXPIRED: u8 = 1;
const CUTOFF_CLOCK_ROLLBACK: u8 = 2;
const CUTOFF_REVOKED: u8 = 3;

/// Platform-agnostic, 100% lock-free authorization hard-deadline gate shared
/// between `AuthenticatedRelay` data plane and an independent deadline enforcer
/// thread (C-F08).
///
/// Guarantees:
/// - Zero mutex acquisitions on the data plane or deadline enforcer path.
/// - Enforces BOTH wall-clock UTC (`deadline_unix`) and monotonic (`deadline_mono`)
///   cutoffs plus wall-clock rollback detection.
/// - Atomically latches the first violation (`Expired`, `ClockRollback`, or
///   `Revoked`) so once ANY thread (data plane or enforcer) observes cutoff,
///   `advance_deadline()` ALWAYS returns `false` and NEVER revives the gate.
pub(in crate::features::remote_bridge) struct AuthorizationCutoff {
    epoch_base: Instant,
    state: AtomicU8,
    deadline_unix: AtomicU64,
    deadline_mono_nanos: AtomicU64,
    max_unix_cap: u64,
    max_mono_nanos_cap: u64,
    last_seen_unix: AtomicU64,
}

impl AuthorizationCutoff {
    pub(in crate::features::remote_bridge) fn new(
        initial_unix_now: u64,
        initial_mono_now: Instant,
        initial_deadline_unix: u64,
        initial_deadline_mono: Instant,
        max_unix_cap: u64,
        max_mono_cap: Instant,
    ) -> Self {
        let max_mono_nanos_cap = Self::nanos_since(initial_mono_now, max_mono_cap);
        let clamped_unix = initial_deadline_unix.min(max_unix_cap);
        let clamped_mono_nanos =
            Self::nanos_since(initial_mono_now, initial_deadline_mono).min(max_mono_nanos_cap);
        Self {
            epoch_base: initial_mono_now,
            state: AtomicU8::new(CUTOFF_ACTIVE),
            deadline_unix: AtomicU64::new(clamped_unix),
            deadline_mono_nanos: AtomicU64::new(clamped_mono_nanos),
            max_unix_cap,
            max_mono_nanos_cap,
            last_seen_unix: AtomicU64::new(initial_unix_now),
        }
    }

    fn nanos_since(base: Instant, point: Instant) -> u64 {
        point
            .saturating_duration_since(base)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }

    fn decode_state(state: u8) -> Result<(), CutoffViolation> {
        match state {
            CUTOFF_ACTIVE => Ok(()),
            CUTOFF_EXPIRED => Err(CutoffViolation::Expired),
            CUTOFF_CLOCK_ROLLBACK => Err(CutoffViolation::ClockRollback),
            _ => Err(CutoffViolation::Revoked),
        }
    }

    fn latch_violation(&self, next_state: u8) -> CutoffViolation {
        match self.state.compare_exchange(
            CUTOFF_ACTIVE,
            next_state,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Self::decode_state(next_state).unwrap_err(),
            Err(existing) => Self::decode_state(existing).unwrap_err(),
        }
    }

    pub(in crate::features::remote_bridge) fn check_now(
        &self,
        unix_now: u64,
        mono_now: Instant,
    ) -> Result<(), CutoffViolation> {
        Self::decode_state(self.state.load(Ordering::Acquire))?;
        // Detect wall-clock rollback lock-free via atomic CAS.
        loop {
            let prev = self.last_seen_unix.load(Ordering::Acquire);
            if unix_now < prev {
                return Err(self.latch_violation(CUTOFF_CLOCK_ROLLBACK));
            }
            if unix_now == prev
                || self
                    .last_seen_unix
                    .compare_exchange_weak(prev, unix_now, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                break;
            }
        }
        let d_unix = self.deadline_unix.load(Ordering::Acquire);
        let d_mono_nanos = self.deadline_mono_nanos.load(Ordering::Acquire);
        let elapsed_nanos = Self::nanos_since(self.epoch_base, mono_now);
        if unix_now >= d_unix || elapsed_nanos >= d_mono_nanos {
            return Err(self.latch_violation(CUTOFF_EXPIRED));
        }
        Ok(())
    }

    pub(in crate::features::remote_bridge) fn is_allowed_now(
        &self,
        unix_now: u64,
        mono_now: Instant,
    ) -> bool {
        self.check_now(unix_now, mono_now).is_ok()
    }

    /// Monotonically advances the active deadline within `[now, max_cap]` ONLY
    /// while the gate is still unrevoked and unexpired. A late refresh arriving
    /// after expiry or revocation ALWAYS fails and NEVER revives the session.
    pub(in crate::features::remote_bridge) fn advance_deadline(
        &self,
        new_unix: u64,
        new_mono: Instant,
        unix_now: u64,
        mono_now: Instant,
    ) -> bool {
        if self.check_now(unix_now, mono_now).is_err() {
            return false;
        }
        let elapsed_nanos = Self::nanos_since(self.epoch_base, mono_now);
        let clamped_unix = new_unix.min(self.max_unix_cap);
        let clamped_mono_nanos =
            Self::nanos_since(self.epoch_base, new_mono).min(self.max_mono_nanos_cap);
        if clamped_unix <= unix_now || clamped_mono_nanos <= elapsed_nanos {
            let _ = self.latch_violation(CUTOFF_EXPIRED);
            return false;
        }
        self.deadline_unix.fetch_max(clamped_unix, Ordering::AcqRel);
        self.deadline_mono_nanos
            .fetch_max(clamped_mono_nanos, Ordering::AcqRel);
        self.state.load(Ordering::Acquire) == CUTOFF_ACTIVE
    }

    pub(in crate::features::remote_bridge) fn revoke(&self) {
        let _ = self.latch_violation(CUTOFF_REVOKED);
    }

    pub(in crate::features::remote_bridge) fn is_revoked(&self) -> bool {
        self.state.load(Ordering::Acquire) != CUTOFF_ACTIVE
    }

    pub(in crate::features::remote_bridge) fn current_deadline_unix(&self) -> u64 {
        self.deadline_unix.load(Ordering::Acquire)
    }

    pub(in crate::features::remote_bridge) fn remaining_until_mono(
        &self,
        mono_now: Instant,
    ) -> Duration {
        if self.is_revoked() {
            return Duration::ZERO;
        }
        let d_mono_nanos = self.deadline_mono_nanos.load(Ordering::Acquire);
        let elapsed_nanos = Self::nanos_since(self.epoch_base, mono_now);
        Duration::from_nanos(d_mono_nanos.saturating_sub(elapsed_nanos))
    }
}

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

/// AI-route-specific binding metadata carried atomically inside `RouteBinding`
/// for `RelayMode::AiHttp` sessions (D04 + D05 + D06).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct AiRouteMetadata {
    pub instance_id: Option<String>,
    pub install_identity: Option<String>,
    pub cc_service_revision: u64,
    pub policy: AiRoutePolicy,
}

/// Indivisible, generation-bound upstream routing snapshot published atomically
/// by an authorized migration transaction (DR01 + DR02 + D04 + D05).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct RouteBinding {
    pub route_generation: u64,
    pub upstream: ProxyEndpoint,
    pub mode: RelayMode,
    pub proxy_identity: Option<String>,
    pub active_proxy_revision: u64,
    pub ai_binding: Option<AiRouteMetadata>,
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
