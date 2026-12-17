//! Decoupled Windows authorization hard-deadline enforcer & status refresh
//! controller (C-F08).
//!
//! Architecture invariants:
//! - Traffic cutoff is enforced by TWO independent threads sharing a lock-free
//!   `AuthorizationCutoff` and lock-free `RelayRevoker`:
//!   1. `routespan-win-deadline-enforcer`: NEVER acquires `lifecycle` or `Store`
//!      locks, NEVER opens `PolicyStorage`, and NEVER performs network I/O.
//!      The instant UTC expiry, monotonic expiry, wall-clock rollback, or app
//!      shutdown hits, it revokes `AuthorizationCutoff` and calls
//!      `RelayRevoker::revoke()` to abort every active socket immediately.
//!   2. `routespan-win-status-refresh`: Runs `PolicyStorage::open`,
//!      `AuthorityClient::query`, and `OwnedPolicyLifecycle::refresh` completely
//!      decoupled from the enforcer. On valid fresh proof it calls
//!      `AuthorizationCutoff::advance_deadline()`, which refuses to revive an
//!      already expired or revoked gate; on any fault/revocation/expiry it
//!      immediately trips the shared cutoff + revoker.

use super::{
    authority::{unix_now, AuthorityClient},
    safety::{
        policy::{
            lifecycle::{Observation, OwnedPolicyLifecycle, OwnedRecord, State as PolicyState},
            ClockSample, LeaseScope,
        },
        policy_storage::PolicyStorage,
        runtime::local::{End, EXIT_FALLBACK_BUDGET},
    },
};
use crate::features::remote_bridge::{
    authenticated_relay::RelayRevoker,
    route_state::{AuthorizationCutoff, CutoffViolation},
    BridgeResult,
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const ENFORCER_TICK: Duration = Duration::from_millis(20);
const REFRESH_POLL_TICK: Duration = Duration::from_millis(100);
const REFRESH_MARGIN_SECS: u64 = 12;

fn encode_end(reason: End) -> u8 {
    match reason {
        End::Cancelled => 1,
        End::ApplicationExit => 2,
        End::Expired => 3,
        End::Revoked => 4,
        End::AuthorizationUnavailable => 5,
        End::HistoryUnavailable => 6,
        End::SetupFailed => 7,
        End::ProcessExited => 8,
    }
}

fn decode_end(raw: u8) -> Option<End> {
    match raw {
        1 => Some(End::Cancelled),
        2 => Some(End::ApplicationExit),
        3 => Some(End::Expired),
        4 => Some(End::Revoked),
        5 => Some(End::AuthorizationUnavailable),
        6 => Some(End::HistoryUnavailable),
        7 => Some(End::SetupFailed),
        8 => Some(End::ProcessExited),
        _ => None,
    }
}

pub(super) fn clock_now() -> ClockSample {
    ClockSample {
        unix_seconds: unix_now(),
        monotonic: Instant::now(),
    }
}

fn revoke_extra(extra_revokers: &Mutex<Vec<RelayRevoker>>) {
    if let Ok(list) = extra_revokers.lock() {
        for revoker in list.iter() {
            revoker.revoke();
        }
    }
}

fn trip_cutoff(
    cutoff: &AuthorizationCutoff,
    revoker: &RelayRevoker,
    extra_revokers: &Mutex<Vec<RelayRevoker>>,
    invalidated: &AtomicBool,
    invalidated_reason: &AtomicU8,
    reason: End,
) {
    // Lock-free write ordering: publish first reason BEFORE flipping cutoff/revoker/
    // invalidated so any observer seeing `is_invalidated() == true` is guaranteed by
    // Release-Acquire happens-before to read `invalidated_reason().is_some()`.
    let _ = invalidated_reason.compare_exchange(
        0,
        encode_end(reason),
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    cutoff.revoke();
    revoker.revoke();
    revoke_extra(extra_revokers);
    invalidated.store(true, Ordering::Release);
}

pub(super) struct WindowsDeadlineController {
    cutoff: Arc<AuthorizationCutoff>,
    revoker: RelayRevoker,
    extra_revokers: Arc<Mutex<Vec<RelayRevoker>>>,
    invalidated: Arc<AtomicBool>,
    invalidated_reason: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
    enforcer_thread: Option<JoinHandle<()>>,
    refresh_thread: Option<JoinHandle<()>>,
}

impl WindowsDeadlineController {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        cutoff: Arc<AuthorizationCutoff>,
        revoker: RelayRevoker,
        lifecycle: Arc<Mutex<OwnedPolicyLifecycle>>,
        lease: OwnedRecord,
        scope: LeaseScope,
        history_dir: PathBuf,
        status_endpoint: SocketAddr,
        issuer_key: [u8; 32],
    ) -> BridgeResult<Self> {
        let extra_revokers = Arc::new(Mutex::new(Vec::new()));
        let refresh_extra = Arc::clone(&extra_revokers);
        let refresh_runner = move |stop: Arc<AtomicBool>,
                                   cutoff: Arc<AuthorizationCutoff>,
                                   revoker: RelayRevoker,
                                   invalidated: Arc<AtomicBool>,
                                   invalidated_reason: Arc<AtomicU8>| {
            let mut authority = AuthorityClient::new(status_endpoint, issuer_key);
            while !stop.load(Ordering::Acquire) && !invalidated.load(Ordering::Acquire) {
                if crate::features::remote_bridge::is_stopping() {
                    trip_cutoff(
                        &cutoff,
                        &revoker,
                        &refresh_extra,
                        &invalidated,
                        &invalidated_reason,
                        End::ApplicationExit,
                    );
                    break;
                }
                let now = clock_now();
                if cutoff.check_now(now.unix_seconds, now.monotonic).is_err() {
                    break;
                }
                let exp_unix = cutoff.current_deadline_unix();
                if exp_unix.saturating_sub(now.unix_seconds) > REFRESH_MARGIN_SECS {
                    thread::sleep(REFRESH_POLL_TICK);
                    continue;
                }

                // Refresh status proof outside `remote_bridge::Store` lock and
                // completely decoupled from the independent deadline enforcer.
                let history = match PolicyStorage::open(&history_dir) {
                    Ok(h) => h,
                    Err(_) => {
                        if let Ok(mut lc) = lifecycle.lock() {
                            lc.stop();
                        }
                        trip_cutoff(
                            &cutoff,
                            &revoker,
                            &refresh_extra,
                            &invalidated,
                            &invalidated_reason,
                            End::HistoryUnavailable,
                        );
                        break;
                    }
                };
                let cut_reason = if let Ok(mut lc) = lifecycle.lock() {
                    if stop.load(Ordering::Acquire)
                        || invalidated.load(Ordering::Acquire)
                        || cutoff.is_revoked()
                    {
                        lc.stop();
                        break;
                    }
                    lc.refresh(lease.borrow(), &history, &mut authority, || Observation {
                        scope: &scope,
                        clock: clock_now(),
                    });
                    match lc.state() {
                        PolicyState::Active(_) => match lc.current_deadline() {
                            Some((next_unix, next_mono)) => {
                                let after = clock_now();
                                if cutoff.advance_deadline(
                                    next_unix,
                                    next_mono,
                                    after.unix_seconds,
                                    after.monotonic,
                                ) {
                                    None
                                } else {
                                    // Late refresh after expiry/revocation MUST NOT revive!
                                    lc.stop();
                                    Some(End::Expired)
                                }
                            }
                            None => {
                                lc.stop();
                                Some(End::AuthorizationUnavailable)
                            }
                        },
                        PolicyState::Revoked => Some(End::Revoked),
                        PolicyState::Expired => Some(End::Expired),
                        PolicyState::StorageFault => Some(End::HistoryUnavailable),
                        _ => Some(End::AuthorizationUnavailable),
                    }
                } else {
                    Some(End::AuthorizationUnavailable)
                };

                if let Some(reason) = cut_reason {
                    trip_cutoff(
                        &cutoff,
                        &revoker,
                        &refresh_extra,
                        &invalidated,
                        &invalidated_reason,
                        reason,
                    );
                    break;
                }
                thread::sleep(REFRESH_POLL_TICK);
            }
        };

        Self::start_inner(cutoff, revoker, extra_revokers, clock_now, refresh_runner)
    }

    #[cfg(test)]
    pub(super) fn start_for_test<FClock, FRefresh>(
        cutoff: Arc<AuthorizationCutoff>,
        revoker: RelayRevoker,
        clock: FClock,
        refresh: FRefresh,
    ) -> BridgeResult<Self>
    where
        FClock: Fn() -> ClockSample + Send + 'static,
        FRefresh: FnOnce(
                Arc<AtomicBool>,
                Arc<AuthorizationCutoff>,
                RelayRevoker,
                Arc<AtomicBool>,
                Arc<AtomicU8>,
            ) + Send
            + 'static,
    {
        Self::start_inner(
            cutoff,
            revoker,
            Arc::new(Mutex::new(Vec::new())),
            clock,
            refresh,
        )
    }

    fn start_inner<FClock, FRefresh>(
        cutoff: Arc<AuthorizationCutoff>,
        revoker: RelayRevoker,
        extra_revokers: Arc<Mutex<Vec<RelayRevoker>>>,
        clock: FClock,
        refresh: FRefresh,
    ) -> BridgeResult<Self>
    where
        FClock: Fn() -> ClockSample + Send + 'static,
        FRefresh: FnOnce(
                Arc<AtomicBool>,
                Arc<AuthorizationCutoff>,
                RelayRevoker,
                Arc<AtomicBool>,
                Arc<AtomicU8>,
            ) + Send
            + 'static,
    {
        let invalidated = Arc::new(AtomicBool::new(false));
        let invalidated_reason = Arc::new(AtomicU8::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        // Thread 1: Lock-free, I/O-free hard-deadline enforcer.
        let enf_stop = Arc::clone(&stop);
        let enf_cutoff = Arc::clone(&cutoff);
        let enf_revoker = revoker.clone();
        let enf_extra = Arc::clone(&extra_revokers);
        let enf_invalidated = Arc::clone(&invalidated);
        let enf_reason = Arc::clone(&invalidated_reason);
        let enforcer_thread = thread::Builder::new()
            .name("routespan-win-deadline-enforcer".into())
            .spawn(move || {
                while !enf_stop.load(Ordering::Acquire) {
                    if crate::features::remote_bridge::is_stopping() {
                        trip_cutoff(
                            &enf_cutoff,
                            &enf_revoker,
                            &enf_extra,
                            &enf_invalidated,
                            &enf_reason,
                            End::ApplicationExit,
                        );
                        break;
                    }
                    let now = clock();
                    match enf_cutoff.check_now(now.unix_seconds, now.monotonic) {
                        Ok(()) => {
                            let wait = enf_cutoff
                                .remaining_until_mono(now.monotonic)
                                .min(ENFORCER_TICK);
                            if !wait.is_zero() {
                                thread::sleep(wait);
                            }
                        }
                        Err(CutoffViolation::ClockRollback) => {
                            trip_cutoff(
                                &enf_cutoff,
                                &enf_revoker,
                                &enf_extra,
                                &enf_invalidated,
                                &enf_reason,
                                End::AuthorizationUnavailable,
                            );
                            break;
                        }
                        Err(CutoffViolation::Expired) => {
                            trip_cutoff(
                                &enf_cutoff,
                                &enf_revoker,
                                &enf_extra,
                                &enf_invalidated,
                                &enf_reason,
                                End::Expired,
                            );
                            break;
                        }
                        Err(CutoffViolation::Revoked) => {
                            trip_cutoff(
                                &enf_cutoff,
                                &enf_revoker,
                                &enf_extra,
                                &enf_invalidated,
                                &enf_reason,
                                End::Revoked,
                            );
                            break;
                        }
                    }
                }
            })
            .map_err(|_| "processFailed")?;

        // Thread 2: Independent status refresh worker (may block on I/O or
        // `lifecycle` mutex without ever delaying Thread 1!).
        let ref_stop = Arc::clone(&stop);
        let ref_cutoff = Arc::clone(&cutoff);
        let ref_revoker = revoker.clone();
        let ref_invalidated = Arc::clone(&invalidated);
        let ref_reason = Arc::clone(&invalidated_reason);
        let refresh_thread = match thread::Builder::new()
            .name("routespan-win-status-refresh".into())
            .spawn(move || {
                refresh(
                    ref_stop,
                    ref_cutoff,
                    ref_revoker,
                    ref_invalidated,
                    ref_reason,
                );
            }) {
            Ok(handle) => handle,
            Err(_) => {
                stop.store(true, Ordering::Release);
                cutoff.revoke();
                revoker.revoke();
                revoke_extra(&extra_revokers);
                let _ = enforcer_thread.join();
                return Err("processFailed".into());
            }
        };

        Ok(Self {
            cutoff,
            revoker,
            extra_revokers,
            invalidated,
            invalidated_reason,
            stop,
            enforcer_thread: Some(enforcer_thread),
            refresh_thread: Some(refresh_thread),
        })
    }

    /// Registers an additional lane `RelayRevoker` (e.g. a dynamically attached
    /// Network or AI lane) so any session expiry, revocation, or shutdown
    /// immediately aborts ALL active lanes fail-closed (DF-CLOSE-06 / R-11).
    pub(super) fn register_revoker(&self, revoker: RelayRevoker) {
        if self.invalidated.load(Ordering::Acquire) || self.cutoff.is_revoked() {
            revoker.revoke();
            return;
        }
        if let Ok(mut list) = self.extra_revokers.lock() {
            list.retain(|existing| !existing.is_revoked());
            list.push(revoker.clone());
        }
        if self.invalidated.load(Ordering::Acquire) || self.cutoff.is_revoked() {
            revoker.revoke();
        }
    }

    pub(super) fn is_allowed_now(&self) -> bool {
        self.check_allowed_now().is_ok()
    }

    /// Lock-free authorization & hard-deadline check used by `ensure_migration_authorized`
    /// without ever waiting on `lifecycle` mutex or network refresh I/O (C-R06).
    pub(super) fn check_allowed_now(&self) -> BridgeResult<()> {
        if self.invalidated.load(Ordering::Acquire) {
            return Err(match self.invalidated_reason() {
                Some(End::Revoked) => "windowsForwardPolicyRevoked",
                Some(End::Expired) => "windowsForwardPolicyExpired",
                Some(End::HistoryUnavailable) => "windowsHistoryUnavailable",
                _ => "windowsForwardPolicyDenied",
            }
            .into());
        }
        let now = clock_now();
        match self.cutoff.check_now(now.unix_seconds, now.monotonic) {
            Ok(()) => Ok(()),
            Err(CutoffViolation::Revoked) => Err("windowsForwardPolicyRevoked".into()),
            Err(CutoffViolation::Expired) => Err("windowsForwardPolicyExpired".into()),
            Err(CutoffViolation::ClockRollback) => Err("windowsForwardPolicyDenied".into()),
        }
    }

    #[cfg(test)]
    pub(super) fn force_cutoff_expired_for_test(&self) {
        let _ = self.invalidated_reason.compare_exchange(
            0,
            encode_end(End::Expired),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = self.cutoff.check_now(u64::MAX, Instant::now());
        self.revoker.revoke();
        revoke_extra(&self.extra_revokers);
        self.invalidated.store(true, Ordering::Release);
    }

    pub(super) fn is_invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
            || self.cutoff.is_revoked()
            || !self.is_allowed_now()
    }

    pub(super) fn invalidated_reason(&self) -> Option<End> {
        decode_end(self.invalidated_reason.load(Ordering::Acquire))
    }

    pub(super) fn has_live_threads(&self) -> bool {
        self.enforcer_thread.is_some() || self.refresh_thread.is_some()
    }

    /// Signals stop, revokes the lock-free cutoff & relay handle immediately,
    /// joins the fast enforcer thread, and waits within the shared shutdown
    /// budget (with `EXIT_FALLBACK_BUDGET` floor) for the refresh worker.
    pub(super) fn stop_and_join(&mut self, deadline: Instant) {
        self.stop.store(true, Ordering::Release);
        self.invalidated.store(true, Ordering::Release);
        self.cutoff.revoke();
        self.revoker.revoke();
        revoke_extra(&self.extra_revokers);

        let join_deadline = deadline.max(Instant::now() + EXIT_FALLBACK_BUDGET);
        if let Some(handle) = self.enforcer_thread.take() {
            while !handle.is_finished() && Instant::now() < join_deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        if let Some(handle) = self.refresh_thread.take() {
            while !handle.is_finished() && Instant::now() < join_deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}
