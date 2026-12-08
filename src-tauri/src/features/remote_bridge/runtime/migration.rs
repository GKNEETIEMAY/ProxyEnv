//! Controlled dynamic upstream migration orchestration for the active
//! general-proxy lane (DR01–DR10).
//!
//! Keeps the existing SSH transport, remote loopback port, local Relay ingress
//! port, managed terminals, and independent AI lane intact while draining
//! old-generation connections and atomically publishing the freshly verified
//! next upstream.

use super::{
    authenticated_relay, elapsed_ms, exposed_state_summary, is_stopping, refresh,
    runtime_expected_port, runtime_proxy_match, ssh, store, BridgeResult, Endpoint, ErrorCategory,
    EventAction, EventComponent, EventOutcome, NetworkMigrationCandidate, NetworkMigrationState,
    StateStore, Status, Summary,
};
use crate::features::proxy::{active, plan, ProxyCandidate, ProxyEndpoint, ProxyProtocol};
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
/// (DR01–DR10). Keeps the existing SSH transport, remote loopback port,
/// local Relay ingress port, managed terminals, and independent AI lane intact
/// while draining old-generation connections and atomically publishing the
/// freshly verified next upstream.
pub fn migrate_network_upstream(
    candidate_id: String,
    expected_revision: u64,
    confirmed: bool,
) -> BridgeResult<Summary> {
    migrate_network_upstream_with(
        store(),
        candidate_id,
        expected_revision,
        confirmed,
        authenticated_relay::SHUTDOWN_BUDGET,
        || active::refresh_and_verify_with_candidates().map_err(|_| "proxyUnavailable".to_owned()),
        |endpoint| {
            crate::features::proxy::inspect_endpoint(endpoint)
                .map_err(|_| "proxyUnavailable".to_owned())
        },
        |id, rev| {
            active::select_candidate_in_memory(id, rev).map_err(|error| match error {
                crate::error::ProxyEnvError::ActiveProxyChanged => "activeChanged".to_owned(),
                _ => "proxyUnavailable".to_owned(),
            })
        },
        ssh::fingerprint,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn migrate_network_upstream_with<FDiscover, FInspect, FSelect, FFingerprint>(
    state_store: &StateStore,
    candidate_id: String,
    expected_revision: u64,
    confirmed: bool,
    drain_budget: Duration,
    discover_fresh: FDiscover,
    inspect_probe: FInspect,
    select_in_memory: FSelect,
    check_fingerprint: FFingerprint,
) -> BridgeResult<Summary>
where
    FDiscover: FnOnce() -> BridgeResult<(active::ActiveProxyContext, Vec<ProxyCandidate>)>,
    FInspect:
        FnOnce(&ProxyEndpoint) -> BridgeResult<crate::features::proxy::ProxyEndpointInspection>,
    FSelect: FnOnce(&str, u64) -> BridgeResult<active::ActiveProxyContext>,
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
    ) = {
        let mut state = state_store.lock()?;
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
            (false, relay.migration_handle())
        };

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

    // Phase 2: Fresh discovery, candidate lookup, protocol compatibility & live probe
    // completely outside Store lock (DR02 + DR05 + DR07).
    let (ctx, candidates) = match discover_fresh() {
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

    // Phase 3: Close old generation entrance & drain old connections outside Store lock (DR06).
    let drain = match migration_handle.begin_route_migration(Instant::now() + drain_budget) {
        Ok(report) => report,
        Err(code) => {
            migration_handle.abort_route_migration_and_pause();
            if let Ok(mut state) = state_store.lock() {
                if state.connection_generation == generation
                    && state.migration_in_flight == Some(ticket)
                {
                    state.migration_in_flight = None;
                    state.network_migration_state = NetworkMigrationState::Paused;
                    state.summary.network_migration_state = Some(NetworkMigrationState::Paused);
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

    let selected_ctx = match select_in_memory(&candidate.id, expected_revision) {
        Ok(selected) => selected,
        Err(code) => {
            migration_handle.abort_route_migration_and_pause();
            if let Ok(mut state) = state_store.lock() {
                if state.connection_generation == generation
                    && state.migration_in_flight == Some(ticket)
                {
                    state.migration_in_flight = None;
                    state.network_migration_state = NetworkMigrationState::Paused;
                    state.summary.network_migration_state = Some(NetworkMigrationState::Paused);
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
    let committed_revision = selected_ctx.revision;
    let next_identity = candidate.client_identity.clone();

    // Phase 4: Final Store-locked linearization & atomic RouteBinding commit (DR02 + DR07 + DR08).
    // Note: `_operation` is held across all 4 phases, guaranteeing update exclusion without
    // self-blocking on `bridge_changes_busy()` (which counts active operations).
    let mut state = state_store.lock()?;
    if is_stopping()
        || state.connection_generation != generation
        || state.migration_in_flight != Some(ticket)
    {
        migration_handle.abort_route_migration_and_pause();
        if state.connection_generation == generation && state.migration_in_flight == Some(ticket) {
            state.migration_in_flight = None;
            state.network_migration_state = NetworkMigrationState::Paused;
            state.summary.network_migration_state = Some(NetworkMigrationState::Paused);
            state.proxy_status = Status::Unavailable;
            state.summary.proxy_status = Some(Status::Unavailable);
        }
        return Err("operationCancelled".into());
    }

    let commit_result: BridgeResult<authenticated_relay::RouteBinding> = if is_windows {
        #[cfg(windows)]
        {
            match state.windows_session.as_mut() {
                Some(session) => session.commit_relay_migration(
                    drain.staged_generation,
                    next_endpoint.clone(),
                    next_identity.clone(),
                    committed_revision,
                ),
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
        } else if let Some(relay) = state.proxy_relay.as_ref() {
            relay.commit_route_migration(
                drain.staged_generation,
                next_endpoint.clone(),
                next_identity.clone(),
                committed_revision,
            )
        } else {
            Err("relayUnavailable".into())
        }
    };

    state.migration_in_flight = None;
    match commit_result {
        Ok(binding) => {
            if let Some(proxy) = state.summary.proxy.as_mut() {
                proxy.local = next_endpoint.clone();
                debug_assert_eq!(proxy.remote_port, bound_remote_port);
            }
            state.bound_proxy_client_identity = next_identity;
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
                    runtime_expected_port(target, Some(next_endpoint.protocol));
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
        Err(code) => {
            migration_handle.abort_route_migration_and_pause();
            state.network_migration_state = NetworkMigrationState::Paused;
            state.summary.network_migration_state = Some(NetworkMigrationState::Paused);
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
        }
    }
}
