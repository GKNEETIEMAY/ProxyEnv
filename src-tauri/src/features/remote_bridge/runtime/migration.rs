//! Controlled dynamic upstream migration orchestration for the active
//! general-proxy lane (DR01–DR10, C-F06, C-F07, C-R06).
//!
//! Transaction & Lock-Order Invariants (C-F06 + C-R06):
//! - Strict global lock hierarchy across cross-Store commit:
//!   `remote_bridge::Store` -> `ActiveProxyStore` -> `Session::connections`.
//!   `ActiveProxyStore::refresh_store` only checks `has_active_proxy_bridge()`
//!   OUTSIDE its mutex (and uses `Store::try_lock`), so this ordering is
//!   strictly deadlock-free.
//! - Phases 2 & 3 (discovery, live endpoint probe, SSH fingerprint check, and
//!   old-generation socket drain) run completely outside `Store` lock.
//! - Phase 4 locks `remote_bridge::Store` FIRST, verifies session generation,
//!   single-flight ticket, transport liveness, and non-blocking Windows lease
//!   authorization, and then enters `ActiveProxyStore::commit_migration_selection_transaction`
//!   which holds `ActiveProxyStore` continuously across candidate CAS,
//!   `Session::connections` `RouteBinding` publication, and (on failure)
//!   immediate rollback — closing the inter-Store race window completely with
//!   zero I/O under any lock.
//! - Relay routing binds strictly to the finalized authoritative candidate
//!   returned by `ActiveProxyStore`, never to an early Phase-2 clone.

use super::{
    authenticated_relay, elapsed_ms, exposed_state_summary, is_stopping, refresh,
    runtime_expected_port, runtime_proxy_match,
    session_ops::{SessionOpKind, WritePermitBinding},
    ssh, store, BridgeResult, Endpoint, ErrorCategory, EventAction, EventComponent, EventOutcome,
    NetworkMigrationCandidate, NetworkMigrationState, StateStore, Status, Summary,
};
#[cfg(test)]
use crate::features::proxy::active::SelectionSource;
use crate::features::proxy::{
    active::{
        self, MigrationSelectionCommit, MigrationSelectionExpectation, MigrationTransactionError,
    },
    plan, ProxyCandidate, ProxyEndpoint, ProxyProtocol,
};
use std::time::{Duration, Instant};

pub(super) fn compute_migration_candidate(
    bound: &Endpoint,
    bound_identity: Option<&str>,
    ctx: &active::ActiveProxyContext,
) -> Option<NetworkMigrationCandidate> {
    let bound_identity = bound_identity.filter(|id| !id.is_empty());
    // Prefer the explicitly selected live candidate if it differs from the bound
    // upstream (e.g. user switched Clash Verge -> v2rayN), otherwise surface a
    // unique recovery candidate (e.g. same client changed listening port).
    let candidate = ctx
        .available_candidate()
        .filter(|c| c.protocol != ProxyProtocol::Unknown)
        .or_else(|| {
            ctx.recovery_candidate
                .as_ref()
                .filter(|c| c.listening && c.protocol != ProxyProtocol::Unknown)
        })?;
    let endpoint = active::endpoint(candidate);
    let candidate_identity = candidate
        .client_identity
        .as_deref()
        .filter(|id| !id.is_empty());
    let same_endpoint = endpoint == bound.local;
    let same_client_identity = bound_identity.is_some() && candidate_identity == bound_identity;
    if same_endpoint && same_client_identity {
        return None;
    }
    Some(NetworkMigrationCandidate {
        candidate_id: candidate.id.clone(),
        client_name: candidate
            .client_name
            .clone()
            .unwrap_or_else(|| "Local proxy".into()),
        host: candidate.host.clone(),
        port: candidate.port,
        protocol: candidate.protocol,
        protocol_compatible: authenticated_relay::protocols_compatible_for_hot_migration(
            bound.local.protocol,
            candidate.protocol,
        ),
        same_client_identity,
        revision: ctx.revision,
    })
}

/// Controlled dynamic upstream migration for the active general-proxy lane
/// (DR01–DR10, C-F06, C-F07, C-R06).
pub fn migrate_network_upstream(
    candidate_id: String,
    expected_revision: u64,
    confirmed: bool,
) -> BridgeResult<Summary> {
    migrate_network_upstream_with_tx(
        store(),
        candidate_id,
        expected_revision,
        confirmed,
        authenticated_relay::SHUTDOWN_BUDGET,
        || {
            active::refresh_and_verify_with_candidates_and_seq()
                .map_err(|_| "proxyUnavailable".to_owned())
        },
        |endpoint| {
            crate::features::proxy::inspect_endpoint(endpoint)
                .map_err(|_| "proxyUnavailable".to_owned())
        },
        |expectation, publish| {
            active::commit_migration_selection_transaction(expectation, publish).map_err(|err| {
                match err {
                    MigrationTransactionError::Selection(
                        crate::error::ProxyEnvError::ActiveProxyChanged,
                    ) => "activeChanged".to_owned(),
                    MigrationTransactionError::Selection(_) => "proxyUnavailable".to_owned(),
                    MigrationTransactionError::Publish(code) => code,
                }
            })
        },
        ssh::fingerprint,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn migrate_network_upstream_with<
    FDiscover,
    FInspect,
    FCommitSelection,
    FRollbackSelection,
    FFingerprint,
>(
    state_store: &StateStore,
    candidate_id: String,
    expected_revision: u64,
    confirmed: bool,
    drain_budget: Duration,
    discover_fresh: FDiscover,
    inspect_probe: FInspect,
    commit_selection: FCommitSelection,
    rollback_selection: FRollbackSelection,
    check_fingerprint: FFingerprint,
) -> BridgeResult<Summary>
where
    FDiscover: FnOnce() -> BridgeResult<(active::ActiveProxyContext, Vec<ProxyCandidate>, u64)>,
    FInspect:
        FnOnce(&ProxyEndpoint) -> BridgeResult<crate::features::proxy::ProxyEndpointInspection>,
    FCommitSelection:
        FnOnce(&MigrationSelectionExpectation) -> BridgeResult<MigrationSelectionCommit>,
    FRollbackSelection: FnOnce(u64, Option<ProxyCandidate>, SelectionSource),
    FFingerprint: FnOnce(&str) -> BridgeResult<String>,
{
    migrate_network_upstream_with_tx(
        state_store,
        candidate_id,
        expected_revision,
        confirmed,
        drain_budget,
        discover_fresh,
        inspect_probe,
        |expectation, publish| {
            let selection_commit = commit_selection(expectation)?;
            match publish(&selection_commit) {
                Ok(published) => Ok((selection_commit, published)),
                Err(code) => {
                    if selection_commit.mutated {
                        rollback_selection(
                            selection_commit.context.revision,
                            selection_commit.previous_candidate,
                            selection_commit.previous_source,
                        );
                    }
                    Err(code)
                }
            }
        },
        check_fingerprint,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn migrate_network_upstream_with_tx<FDiscover, FInspect, FCommitTx, FFingerprint>(
    state_store: &StateStore,
    candidate_id: String,
    expected_revision: u64,
    confirmed: bool,
    drain_budget: Duration,
    discover_fresh: FDiscover,
    inspect_probe: FInspect,
    commit_transaction: FCommitTx,
    check_fingerprint: FFingerprint,
) -> BridgeResult<Summary>
where
    FDiscover: FnOnce() -> BridgeResult<(active::ActiveProxyContext, Vec<ProxyCandidate>, u64)>,
    FInspect:
        FnOnce(&ProxyEndpoint) -> BridgeResult<crate::features::proxy::ProxyEndpointInspection>,
    FCommitTx: FnOnce(
        &MigrationSelectionExpectation,
        &mut dyn FnMut(
            &MigrationSelectionCommit,
        ) -> BridgeResult<(ProxyEndpoint, authenticated_relay::RouteBinding)>,
    ) -> BridgeResult<(
        MigrationSelectionCommit,
        (ProxyEndpoint, authenticated_relay::RouteBinding),
    )>,
    FFingerprint: FnOnce(&str) -> BridgeResult<String>,
{
    if !confirmed {
        return Err("confirmationRequired".into());
    }
    if is_stopping() {
        return Err("bridgeUnavailable".into());
    }
    let _operation = crate::desktop::updates::bridge_operation()?;
    let started = Instant::now();

    // Phase 1: Short Store lock to validate active session & claim single-flight slot.
    let (
        generation,
        ticket,
        bound_endpoint,
        bound_remote_port,
        target_id,
        target_fingerprint,
        is_windows,
        migration_handle,
        _write_permit,
    ) = {
        let mut state = state_store.lock()?;
        if state.recovery_in_flight {
            return Err("restoreInProgress".into());
        }
        if state.migration_in_flight.is_some() {
            return Err("migrationInProgress".into());
        }
        if state.reconnect.is_some() {
            return Err("reconnectInProgress".into());
        }
        if state.connect_cancel.is_some() || state.interactive_connect.is_some() {
            return Err("bridgeUnavailable".into());
        }
        let bound = state.summary.proxy.clone().ok_or("bridgeUnavailable")?;
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone())
            .ok_or("bridgeUnavailable")?;
        let target_fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;

        #[cfg(windows)]
        let (is_windows, handle) = if let Some(session) = state.windows_session.as_ref() {
            let gate = session.relay_gate_state();
            if gate.is_cleanup_incomplete() && !session.recheck_relay_cleanup_drained() {
                return Err("relayCleanupPending".into());
            }
            (true, session.migration_handle()?)
        } else {
            let ssh_running = state
                .child
                .as_mut()
                .is_some_and(|child| matches!(child.is_running(), Ok(true)));
            if !ssh_running {
                return Err("bridgeUnavailable".into());
            }
            let relay = state
                .proxy_relay
                .as_ref()
                .filter(|relay| relay.is_running())
                .ok_or("relayUnavailable")?;
            if relay.gate_state().is_cleanup_incomplete() && !relay.recheck_cleanup_drained() {
                return Err("relayCleanupPending".into());
            }
            (false, relay.migration_handle())
        };
        #[cfg(not(windows))]
        let (is_windows, handle) = {
            let ssh_running = state
                .child
                .as_mut()
                .is_some_and(|child| matches!(child.is_running(), Ok(true)));
            if !ssh_running {
                return Err("bridgeUnavailable".into());
            }
            let relay = state
                .proxy_relay
                .as_ref()
                .filter(|relay| relay.is_running())
                .ok_or("relayUnavailable")?;
            if relay.gate_state().is_cleanup_incomplete() && !relay.recheck_cleanup_drained() {
                return Err("relayCleanupPending".into());
            }
            (false, relay.migration_handle())
        };

        let account = state
            .summary
            .target
            .as_ref()
            .and_then(|target| target.user.clone())
            .unwrap_or_default();
        let write_permit = state_store
            .ops
            .try_acquire_write_permit(WritePermitBinding {
                device_id: target_id.clone(),
                account,
                host_fingerprint: target_fingerprint.clone(),
                generation: state.connection_generation,
                kind: SessionOpKind::NetworkMigration,
            })?;

        state.next_migration_ticket = state.next_migration_ticket.wrapping_add(1);
        let ticket = state.next_migration_ticket;
        state.migration_in_flight = Some(ticket);
        state.network_migration_state = NetworkMigrationState::Switching;
        state.summary.network_migration_state = Some(NetworkMigrationState::Switching);
        state.events.push(
            EventComponent::GeneralProxy,
            EventAction::Migrate,
            EventOutcome::Started,
            None,
            None,
        );
        (
            state.connection_generation,
            ticket,
            bound.local,
            bound.remote_port,
            target_id,
            target_fingerprint,
            is_windows,
            handle,
            write_permit,
        )
    };

    let finish_pre_drain_failure = |code: String| -> BridgeResult<Summary> {
        if let Ok(mut state) = state_store.lock() {
            if state.connection_generation == generation
                && state.migration_in_flight == Some(ticket)
            {
                state.migration_in_flight = None;
                state.network_migration_state = NetworkMigrationState::Idle;
                refresh(&mut state);
                state.events.push(
                    EventComponent::GeneralProxy,
                    EventAction::Migrate,
                    EventOutcome::Failed,
                    Some(ErrorCategory::from_code(&code)),
                    Some(elapsed_ms(started)),
                );
            }
        }
        Err(code)
    };

    // Phase 2: Fresh discovery (with applied_scan_seq), candidate lookup,
    // protocol compatibility & live probe completely outside Store lock (DR02 + DR05 + DR07).
    let (ctx, candidates, discovered_scan_seq) = match discover_fresh() {
        Ok(result) => result,
        Err(code) => return finish_pre_drain_failure(code),
    };
    if ctx.revision != expected_revision {
        return finish_pre_drain_failure("activeChanged".into());
    }
    let candidate = match candidates
        .iter()
        .find(|c| c.id == candidate_id && c.listening && c.protocol != ProxyProtocol::Unknown)
        .or_else(|| {
            ctx.available_candidate()
                .filter(|c| c.id == candidate_id && c.protocol != ProxyProtocol::Unknown)
        })
        .or_else(|| {
            ctx.recovery_candidate.as_ref().filter(|c| {
                c.id == candidate_id && c.listening && c.protocol != ProxyProtocol::Unknown
            })
        })
        .cloned()
    {
        Some(candidate) => candidate,
        None => return finish_pre_drain_failure("proxyUnavailable".into()),
    };
    let next_endpoint = match plan::validate_and_normalize_endpoint(&active::endpoint(&candidate)) {
        Ok(endpoint) => endpoint,
        Err(_) => return finish_pre_drain_failure("proxyUnavailable".into()),
    };
    if !authenticated_relay::protocols_compatible_for_hot_migration(
        bound_endpoint.protocol,
        next_endpoint.protocol,
    ) {
        return finish_pre_drain_failure("proxyProtocolIncompatible".into());
    }
    let inspection = match inspect_probe(&next_endpoint) {
        Ok(inspection) => inspection,
        Err(code) => return finish_pre_drain_failure(code),
    };
    if !inspection.listening {
        return finish_pre_drain_failure("proxyUnavailable".into());
    }
    if !inspection.protocol_matches
        || !authenticated_relay::protocols_compatible_for_hot_migration(
            bound_endpoint.protocol,
            inspection.detected_protocol,
        )
    {
        return finish_pre_drain_failure("proxyProtocolIncompatible".into());
    }
    if !is_windows {
        match check_fingerprint(&target_id) {
            Ok(fp) if fp == target_fingerprint => {}
            Ok(_) => return finish_pre_drain_failure("sshConfigChanged".into()),
            Err(code) => return finish_pre_drain_failure(code),
        }
    }

    let selection_expectation = MigrationSelectionExpectation {
        candidate_id: candidate.id.clone(),
        expected_revision,
        expected_scan_seq: discovered_scan_seq,
        expected_endpoint: next_endpoint.clone(),
        expected_client_identity: candidate.client_identity.clone(),
        expected_instance_id: candidate.instance_id.clone(),
    };

    // Phase 3: Close old generation entrance & drain old connections outside Store lock (DR06).
    // ZERO ActiveProxyStore mutation happens before Phase 4's authoritative Store lock!
    let drain = match migration_handle.begin_route_migration(Instant::now() + drain_budget) {
        Ok(report) => report,
        Err(code) => {
            migration_handle.abort_route_migration_and_pause();
            let mig_state = if migration_handle.gate_state().is_cleanup_incomplete() {
                NetworkMigrationState::CleanupIncomplete
            } else {
                NetworkMigrationState::Paused
            };
            if let Ok(mut state) = state_store.lock() {
                if state.connection_generation == generation
                    && state.migration_in_flight == Some(ticket)
                {
                    state.migration_in_flight = None;
                    state.network_migration_state = mig_state;
                    state.summary.network_migration_state = Some(mig_state);
                    state.proxy_status = Status::Unavailable;
                    state.summary.proxy_status = Some(Status::Unavailable);
                    state.summary.error = Some(code.clone());
                    state.events.push(
                        EventComponent::GeneralProxy,
                        EventAction::Migrate,
                        EventOutcome::Failed,
                        Some(ErrorCategory::from_code(&code)),
                        Some(elapsed_ms(started)),
                    );
                }
            }
            return Err(code);
        }
    };
    if !drain.complete() {
        // begin_route_migration has already placed Session into RelayGateState::CleanupIncomplete;
        // abort_route_migration_and_pause preserves CleanupIncomplete while pending sockets exist.
        migration_handle.abort_route_migration_and_pause();
        if let Ok(mut state) = state_store.lock() {
            if state.connection_generation == generation
                && state.migration_in_flight == Some(ticket)
            {
                state.migration_in_flight = None;
                state.network_migration_state = NetworkMigrationState::CleanupIncomplete;
                state.summary.network_migration_state =
                    Some(NetworkMigrationState::CleanupIncomplete);
                state.proxy_status = Status::Unavailable;
                state.summary.proxy_status = Some(Status::Unavailable);
                state.summary.error = Some("relayCleanupPending".into());
                state.events.push(
                    EventComponent::GeneralProxy,
                    EventAction::Migrate,
                    EventOutcome::Failed,
                    Some(ErrorCategory::Unavailable),
                    Some(elapsed_ms(started)),
                );
            }
        }
        return Err("relayCleanupPending".into());
    }

    // Phase 4: Strict cross-Store linearization point (C-F06).
    // Lock order: `remote_bridge::Store` -> `ActiveProxyStore` -> `Session::connections`.
    // 1) Lock `remote_bridge::Store` FIRST and verify generation, ticket, transport,
    //    and Windows lease authorization BEFORE mutating `ActiveProxyStore`!
    let mut state = state_store.lock()?;
    if is_stopping()
        || state.connection_generation != generation
        || state.migration_in_flight != Some(ticket)
    {
        migration_handle.abort_route_migration_and_pause();
        if state.connection_generation == generation && state.migration_in_flight == Some(ticket) {
            let mig_state = if migration_handle.gate_state().is_cleanup_incomplete() {
                NetworkMigrationState::CleanupIncomplete
            } else {
                NetworkMigrationState::Paused
            };
            state.migration_in_flight = None;
            state.network_migration_state = mig_state;
            state.summary.network_migration_state = Some(mig_state);
            state.proxy_status = Status::Unavailable;
            state.summary.proxy_status = Some(Status::Unavailable);
        }
        return Err("operationCancelled".into());
    }

    let fail_phase4_locked = |state: &mut super::Store, code: String| -> BridgeResult<Summary> {
        migration_handle.abort_route_migration_and_pause();
        let mig_state = if migration_handle.gate_state().is_cleanup_incomplete() {
            NetworkMigrationState::CleanupIncomplete
        } else {
            NetworkMigrationState::Paused
        };
        state.migration_in_flight = None;
        state.network_migration_state = mig_state;
        state.summary.network_migration_state = Some(mig_state);
        state.proxy_status = Status::Unavailable;
        state.summary.proxy_status = Some(Status::Unavailable);
        state.summary.error = Some(code.clone());
        state.events.push(
            EventComponent::GeneralProxy,
            EventAction::Migrate,
            EventOutcome::Failed,
            Some(ErrorCategory::from_code(&code)),
            Some(elapsed_ms(started)),
        );
        Err(code)
    };

    // Pre-check transport & authorization BEFORE mutating ActiveProxyStore so
    // revoked/expired/disconnected sessions leave ActiveProxyStore untouched!
    let transport_ready: BridgeResult<()> = if is_windows {
        #[cfg(windows)]
        {
            match state.windows_session.as_ref() {
                Some(session) => session.ensure_migration_authorized(),
                None => Err("bridgeUnavailable".into()),
            }
        }
        #[cfg(not(windows))]
        {
            Err("targetUnsupported".into())
        }
    } else {
        let ssh_running = state
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.is_running(), Ok(true)));
        if !ssh_running {
            Err("bridgeUnavailable".into())
        } else if state
            .proxy_relay
            .as_ref()
            .is_some_and(authenticated_relay::AuthenticatedRelay::is_running)
        {
            Ok(())
        } else {
            Err("relayUnavailable".into())
        }
    };
    if let Err(code) = transport_ready {
        return fail_phase4_locked(&mut state, code);
    }

    // 2) Single atomic cross-Store transaction (C-R06):
    //    Holds `ActiveProxyStore` lock continuously across candidate CAS,
    //    authoritative endpoint validation, `Session::connections` RouteBinding
    //    publication, and (on failure) immediate rollback — zero I/O under lock
    //    and zero interleave window between ActiveProxyStore and Relay!
    let mut publish_relay = |selection_commit: &MigrationSelectionCommit| -> BridgeResult<(
        ProxyEndpoint,
        authenticated_relay::RouteBinding,
    )> {
        let authoritative_endpoint = match plan::validate_and_normalize_endpoint(&active::endpoint(
            &selection_commit.candidate,
        )) {
            Ok(endpoint)
                if endpoint == next_endpoint
                    && selection_commit.candidate.client_identity == candidate.client_identity
                    && selection_commit.candidate.instance_id == candidate.instance_id =>
            {
                endpoint
            }
            _ => return Err("activeChanged".into()),
        };
        let committed_revision = selection_commit.context.revision;
        let authoritative_identity = selection_commit.candidate.client_identity.clone();
        let binding = if is_windows {
            #[cfg(windows)]
            {
                match state.windows_session.as_mut() {
                    Some(session) => session.commit_relay_migration(
                        drain.staged_generation,
                        authoritative_endpoint.clone(),
                        authoritative_identity,
                        committed_revision,
                    )?,
                    None => return Err("bridgeUnavailable".into()),
                }
            }
            #[cfg(not(windows))]
            {
                return Err("targetUnsupported".into());
            }
        } else if let Some(relay) = state.proxy_relay.as_ref() {
            relay.commit_route_migration(
                drain.staged_generation,
                authoritative_endpoint.clone(),
                authoritative_identity,
                committed_revision,
            )?
        } else {
            return Err("relayUnavailable".into());
        };
        Ok((authoritative_endpoint, binding))
    };

    match commit_transaction(&selection_expectation, &mut publish_relay) {
        Ok((selection_commit, (authoritative_endpoint, binding))) => {
            let committed_revision = selection_commit.context.revision;
            let authoritative_identity = selection_commit.candidate.client_identity.clone();
            state.migration_in_flight = None;
            if let Some(proxy) = state.summary.proxy.as_mut() {
                proxy.local = authoritative_endpoint.clone();
                debug_assert_eq!(proxy.remote_port, bound_remote_port);
            }
            state.bound_proxy_client_identity = authoritative_identity;
            state.paused_proxy = None;
            state.summary.active_proxy_revision = Some(committed_revision);
            state.summary.route_generation = Some(binding.route_generation);
            state.network_migration_state = NetworkMigrationState::Idle;
            state.summary.network_migration_state = Some(NetworkMigrationState::Idle);
            state.summary.network_migration_candidate = None;
            state.proxy_status = Status::Connected;
            state.summary.proxy_status = Some(Status::Connected);
            state.summary.status =
                if state.summary.cc.is_some() && state.cc_status != Status::Connected {
                    state.cc_status
                } else {
                    Status::Connected
                };
            state.summary.error = None;
            state.summary.diagnostics.general_proxy_egress.reset();
            if let Some(request) = state.last_request.as_mut() {
                request.expected_revision = committed_revision;
            }
            if let Some(target) = state.summary.target.as_ref() {
                state.summary.runtime_expected_proxy_port =
                    runtime_expected_port(target, Some(authoritative_endpoint.protocol));
                state.summary.runtime_proxy_match = runtime_proxy_match(
                    state.summary.runtime_expected_proxy_port,
                    Some(bound_remote_port),
                );
            }
            #[cfg(windows)]
            if let Some(session) = state.windows_session.as_ref() {
                state.summary.windows_bridge = Some(session.view());
            }
            state.events.push(
                EventComponent::GeneralProxy,
                EventAction::Migrate,
                EventOutcome::Success,
                None,
                Some(elapsed_ms(started)),
            );
            Ok(exposed_state_summary(&state))
        }
        Err(code) => fail_phase4_locked(&mut state, code),
    }
}
