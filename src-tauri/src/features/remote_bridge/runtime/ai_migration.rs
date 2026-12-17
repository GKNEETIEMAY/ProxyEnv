//! Controlled dynamic CC Switch upstream migration orchestration for the active
//! AI lane (D04 + D05).
//!
//! Transaction & Lock-Order Invariants:
//! - Strict global lock hierarchy for AI migration:
//!   `remote_bridge::Store` -> `AI Session::connections`.
//! - NEVER locks `ActiveProxyStore` and NEVER modifies the general network proxy
//!   lane (`proxy_relay`, `summary.proxy`, `proxy_status`).
//! - Phases 2 & 3 (dead-old-port immediate pause, fresh CC discovery, identity/
//!   version/routing-mode verification, SSH fingerprint check, and old-generation
//!   socket/SSE drain) run completely OUTSIDE `remote_bridge::Store` lock.
//! - Phase 4 locks `remote_bridge::Store` once, verifies generation, single-flight
//!   ticket, transport liveness, unrevoked AI relay, and `CcServiceTracker`
//!   `scan_seq` CAS, then commits `ai_relay.commit_ai_route_migration(...)` under
//!   the same critical section — atomically updating BOTH direct AI ingress AND
//!   General-worker `AiRoute` (which share the exact same `Arc<Session>`).

use super::{
    ai_policy::{AiRoutePolicy, AiToolScope},
    authenticated_relay::{self, AiRouteMetadata},
    cc_compatibility::CcCompatibilityStatus,
    cc_service::{self, CcBoundInstance, CcDetection, CcDetectionState, CcServiceObservation},
    elapsed_ms, exposed_state_summary, is_stopping, listening,
    session_ops::{SessionOpKind, WritePermitBinding},
    ssh, store, AiMigrationCandidate, AiMigrationState, BridgeResult, Endpoint, ErrorCategory,
    EventAction, EventComponent, EventOutcome, StateStore, Status, Summary,
};
use crate::features::proxy::{ProxyEndpoint, ProxyProtocol};
use std::time::{Duration, Instant};

pub(super) fn compute_ai_migration_candidate(
    bound: &Endpoint,
    bound_cc: Option<&CcBoundInstance>,
    observation: Option<&CcServiceObservation>,
    service_revision: u64,
    scan_seq: u64,
) -> Option<AiMigrationCandidate> {
    let obs = observation?;
    let bound_install = bound_cc.map(|b| b.install_identity.as_str());
    let bound_instance = bound_cc.map(|b| b.instance_id.as_str());

    // Look for a verified candidate matching the same install first, otherwise
    // surface the single verified compatible candidate so UI can request explicit
    // user confirmation to switch CC Switch installations.
    let candidate = obs
        .candidates
        .iter()
        .find(|c| {
            c.healthy
                && c.compatibility == CcCompatibilityStatus::Compatible
                && bound_install.is_some_and(|id| c.install_identity == id)
        })
        .or_else(|| {
            let compatible: Vec<_> = obs
                .candidates
                .iter()
                .filter(|c| c.healthy && c.compatibility == CcCompatibilityStatus::Compatible)
                .collect();
            if compatible.len() == 1 {
                Some(compatible[0])
            } else {
                None
            }
        })?;

    let same_port = candidate.local_port == bound.local.port;
    let same_instance = bound_instance.is_some_and(|id| id == candidate.instance_id);
    if same_port && same_instance {
        return None;
    }

    Some(AiMigrationCandidate {
        instance_id: candidate.instance_id.clone(),
        install_identity: candidate.install_identity.clone(),
        local_port: candidate.local_port,
        version: candidate.version.clone(),
        contract_id: candidate.contract_id,
        same_install_identity: bound_install.is_some_and(|id| id == candidate.install_identity),
        compatible: candidate.compatibility == CcCompatibilityStatus::Compatible,
        service_revision,
        scan_seq,
        error_code: candidate.error_code.clone(),
    })
}

/// Production entry point for controlled dynamic CC Switch upstream migration (D04).
pub fn migrate_ai_upstream(
    candidate_instance_id: Option<String>,
    target_port: Option<u16>,
    expected_revision: u64,
    confirmed: bool,
    allow_instance_switch: bool,
) -> BridgeResult<Summary> {
    let preferred_install = store().lock().ok().and_then(|s| {
        s.bound_cc_instance
            .as_ref()
            .map(|b| b.install_identity.clone())
    });
    let fallback_port = target_port.unwrap_or(super::DEFAULT_CC_REMOTE_PORT);
    migrate_ai_upstream_with(
        store(),
        candidate_instance_id.clone(),
        target_port,
        expected_revision,
        confirmed,
        allow_instance_switch,
        authenticated_relay::SHUTDOWN_BUDGET,
        listening,
        || {
            cc_service::discover_cc_for_migration(
                fallback_port,
                preferred_install.as_deref(),
                candidate_instance_id.as_deref(),
            )
        },
        ssh::fingerprint,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn migrate_ai_upstream_with<FOldAlive, FDiscover, FFingerprint>(
    state_store: &StateStore,
    candidate_instance_id: Option<String>,
    target_port: Option<u16>,
    expected_revision: u64,
    confirmed: bool,
    allow_instance_switch: bool,
    drain_budget: Duration,
    old_upstream_alive: FOldAlive,
    discover_fresh: FDiscover,
    check_fingerprint: FFingerprint,
) -> BridgeResult<Summary>
where
    FOldAlive: FnOnce(&ProxyEndpoint) -> bool,
    FDiscover: FnOnce() -> BridgeResult<(CcDetection, CcServiceObservation, u64)>,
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

    // Phase 1: Short Store lock to validate active AI session & claim single-flight slot.
    let (
        generation,
        ticket,
        bound_endpoint,
        bound_cc_instance,
        bound_remote_port,
        target_id,
        target_fingerprint,
        ai_migration_handle,
        prior_tool_scope,
        _write_permit,
    ) = {
        let mut state = state_store.lock()?;
        if state.recovery_in_flight {
            return Err("restoreInProgress".into());
        }
        if state.ai_migration_in_flight.is_some() {
            return Err("aiMigrationInProgress".into());
        }
        if state.reconnect.is_some() {
            return Err("reconnectInProgress".into());
        }
        if state.connect_cancel.is_some() || state.interactive_connect.is_some() {
            return Err("bridgeUnavailable".into());
        }
        let bound = state
            .summary
            .cc
            .clone()
            .or_else(|| state.paused_cc.clone())
            .ok_or("bridgeUnavailable")?;
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone())
            .ok_or("bridgeUnavailable")?;
        let target_fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        let (handle, prior_tool_scope) = if state.ai_relay.as_ref().is_some_and(|r| r.is_running())
        {
            let ssh_running = state
                .child
                .as_mut()
                .is_some_and(|child| matches!(child.is_running(), Ok(true)));
            if !ssh_running {
                return Err("bridgeUnavailable".into());
            }
            let relay = state.ai_relay.as_ref().ok_or("relayUnavailable")?;
            if relay.gate_state().is_cleanup_incomplete() && !relay.recheck_cleanup_drained() {
                return Err("relayCleanupPending".into());
            }
            let scope = relay
                .current_binding()
                .ok()
                .and_then(|binding| binding.ai_binding.map(|meta| meta.policy.tool_scope))
                .unwrap_or_else(AiToolScope::all);
            (relay.migration_handle(), scope)
        } else {
            #[cfg(windows)]
            {
                let owner = state.windows_session.as_ref().ok_or("bridgeUnavailable")?;
                let handle = owner.ai_migration_handle()?;
                if handle.gate_state().is_cleanup_incomplete() {
                    return Err("relayCleanupPending".into());
                }
                (handle, AiToolScope::all())
            }
            #[cfg(not(windows))]
            {
                return Err("bridgeUnavailable".into());
            }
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
                kind: SessionOpKind::AiMigration,
            })?;

        state.next_ai_migration_ticket = state.next_ai_migration_ticket.wrapping_add(1);
        let ticket = state.next_ai_migration_ticket;
        state.ai_migration_in_flight = Some(ticket);
        state.ai_migration_state = AiMigrationState::Switching;
        state.summary.ai_migration_state = Some(AiMigrationState::Switching);
        state.events.push(
            EventComponent::AiRoute,
            EventAction::Migrate,
            EventOutcome::Started,
            None,
            None,
        );
        (
            state.connection_generation,
            ticket,
            bound.local,
            state.bound_cc_instance.clone(),
            bound.remote_port,
            target_id,
            target_fingerprint,
            handle,
            prior_tool_scope,
            write_permit,
        )
    };

    let finish_paused_failure = |code: String, pause_relay: bool| -> BridgeResult<Summary> {
        if pause_relay {
            ai_migration_handle.abort_route_migration_and_pause();
        }
        if let Ok(mut state) = state_store.lock() {
            if state.connection_generation == generation
                && state.ai_migration_in_flight == Some(ticket)
            {
                let mig_state = if ai_migration_handle.gate_state().is_cleanup_incomplete() {
                    AiMigrationState::CleanupIncomplete
                } else {
                    AiMigrationState::Paused
                };
                state.ai_migration_in_flight = None;
                state.ai_migration_state = mig_state;
                state.summary.ai_migration_state = Some(mig_state);
                state.cc_status = Status::Unavailable;
                state.summary.cc_status = state.summary.cc.as_ref().map(|_| Status::Unavailable);
                state.summary.error = Some(code.clone());
                // NEVER touch proxy_relay or proxy_status (D04 / D14 isolation).
                state.events.push(
                    EventComponent::AiRoute,
                    EventAction::Migrate,
                    EventOutcome::Failed,
                    Some(ErrorCategory::from_code(&code)),
                    Some(elapsed_ms(started)),
                );
            }
        }
        Err(code)
    };

    // Phase 2: Immediately close old entrance if old CC port is already dead/gone
    // (D04: never wait on new candidate probing while old port is dead/replaced).
    if !old_upstream_alive(&bound_endpoint) {
        ai_migration_handle.pause_immediately();
    }

    // Fresh CC Switch discovery, identity verification, compatibility check, and
    // SSH fingerprint verification completely OUTSIDE Store lock.
    let (detection, observed, discovered_scan_seq) = match discover_fresh() {
        Ok(res) => res,
        Err(code) => return finish_paused_failure(code, true),
    };
    if expected_revision > 0 && detection.revision != expected_revision {
        return finish_paused_failure("activeChanged".into(), true);
    }
    if detection.state != CcDetectionState::Confirmed || !observed.is_authorized_for_ai() {
        let code = observed
            .error_code
            .or(detection.error_code)
            .unwrap_or_else(|| "ccUnavailable".into());
        return finish_paused_failure(code, true);
    }
    let Some(next_bound) = observed.to_bound_instance(detection.revision, discovered_scan_seq)
    else {
        return finish_paused_failure("ccUnavailable".into(), true);
    };
    if let Some(requested_instance) = candidate_instance_id.as_deref().filter(|s| !s.is_empty()) {
        if next_bound.instance_id != requested_instance {
            return finish_paused_failure("activeChanged".into(), true);
        }
    }
    if let Some(requested_port) = target_port {
        if next_bound.local_port != requested_port {
            return finish_paused_failure("activeChanged".into(), true);
        }
    }

    // Controlled instance policy (D04):
    // Same verified CC Switch installation restarting / moving port is permitted;
    // switching to a different installation requires explicit `allow_instance_switch`.
    let same_install = bound_cc_instance
        .as_ref()
        .is_some_and(|prior| prior.install_identity == next_bound.install_identity);
    if bound_cc_instance.is_some() && !same_install && !allow_instance_switch {
        return finish_paused_failure("confirmationRequired".into(), true);
    }

    match check_fingerprint(&target_id) {
        Ok(fp) if fp == target_fingerprint => {}
        Ok(_) => return finish_paused_failure("sshConfigChanged".into(), true),
        Err(code) => return finish_paused_failure(code, true),
    }

    let next_endpoint = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: next_bound.local_port,
        protocol: ProxyProtocol::Http,
    };

    // Phase 3: Close old AI route generation entrance & drain/abort old connections
    // and SSE streams outside Store lock (D04 + D05).
    let drain = match ai_migration_handle.begin_route_migration(Instant::now() + drain_budget) {
        Ok(report) => report,
        Err(code) => return finish_paused_failure(code, true),
    };
    if !drain.complete() {
        return finish_paused_failure("relayCleanupPending".into(), true);
    }

    // Phase 4: Strict linearization point (Store -> AI Session::connections).
    // ZERO ActiveProxyStore lock, ZERO I/O under lock.
    let mut state = state_store.lock()?;
    if is_stopping()
        || state.connection_generation != generation
        || state.ai_migration_in_flight != Some(ticket)
    {
        ai_migration_handle.abort_route_migration_and_pause();
        if state.connection_generation == generation && state.ai_migration_in_flight == Some(ticket)
        {
            let mig_state = if ai_migration_handle.gate_state().is_cleanup_incomplete() {
                AiMigrationState::CleanupIncomplete
            } else {
                AiMigrationState::Paused
            };
            state.ai_migration_in_flight = None;
            state.ai_migration_state = mig_state;
            state.summary.ai_migration_state = Some(mig_state);
            state.cc_status = Status::Unavailable;
            state.summary.cc_status = state.summary.cc.as_ref().map(|_| Status::Unavailable);
        }
        return Err("operationCancelled".into());
    }

    let fail_phase4_locked = |state: &mut super::Store, code: String| -> BridgeResult<Summary> {
        ai_migration_handle.abort_route_migration_and_pause();
        let mig_state = if ai_migration_handle.gate_state().is_cleanup_incomplete() {
            AiMigrationState::CleanupIncomplete
        } else {
            AiMigrationState::Paused
        };
        state.ai_migration_in_flight = None;
        state.ai_migration_state = mig_state;
        state.summary.ai_migration_state = Some(mig_state);
        state.cc_status = Status::Unavailable;
        state.summary.cc_status = state.summary.cc.as_ref().map(|_| Status::Unavailable);
        state.summary.error = Some(code.clone());
        state.events.push(
            EventComponent::AiRoute,
            EventAction::Migrate,
            EventOutcome::Failed,
            Some(ErrorCategory::from_code(&code)),
            Some(elapsed_ms(started)),
        );
        Err(code)
    };

    // CAS against CcServiceTracker scan_seq so a newer scan arriving during drain
    // can NEVER be overwritten by a stale candidate (D-T20).
    if state.cc_service.published_ticket() != discovered_scan_seq {
        return fail_phase4_locked(&mut state, "activeChanged".into());
    }

    let metadata = AiRouteMetadata {
        instance_id: Some(next_bound.instance_id.clone()),
        install_identity: Some(next_bound.install_identity.clone()),
        cc_service_revision: next_bound.service_revision,
        policy: AiRoutePolicy {
            contract_id: next_bound.contract_id,
            tool_scope: prior_tool_scope,
        },
    };
    let binding = if state.has_windows_session() {
        #[cfg(windows)]
        {
            let Some(owner) = state.windows_session.as_mut() else {
                return fail_phase4_locked(&mut state, "bridgeUnavailable".into());
            };
            match owner.commit_ai_relay_migration(
                drain.staged_generation,
                next_endpoint.clone(),
                metadata,
            ) {
                Ok(binding) => {
                    let view = owner.view();
                    state.summary.windows_bridge = Some(view);
                    binding
                }
                Err(code) => return fail_phase4_locked(&mut state, code),
            }
        }
        #[cfg(not(windows))]
        {
            return fail_phase4_locked(&mut state, "bridgeUnavailable".into());
        }
    } else {
        let ssh_running = state
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.is_running(), Ok(true)));
        if !ssh_running {
            return fail_phase4_locked(&mut state, "bridgeUnavailable".into());
        }
        let Some(ai_relay) = state.ai_relay.as_ref().filter(|relay| relay.is_running()) else {
            return fail_phase4_locked(&mut state, "relayUnavailable".into());
        };
        match ai_relay.commit_ai_route_migration(
            drain.staged_generation,
            next_endpoint.clone(),
            metadata,
        ) {
            Ok(binding) => binding,
            Err(code) => return fail_phase4_locked(&mut state, code),
        }
    };

    state.ai_migration_in_flight = None;
    if let Some(cc) = state.summary.cc.as_mut() {
        cc.local = next_endpoint.clone();
        debug_assert_eq!(cc.remote_port, bound_remote_port);
    } else if let Some(mut paused) = state.paused_cc.take() {
        paused.local = next_endpoint.clone();
        debug_assert_eq!(paused.remote_port, bound_remote_port);
        state.summary.cc = Some(paused);
    }
    state.bound_cc_instance = Some(next_bound);
    state.summary.ai_route_generation = Some(binding.route_generation);
    state.ai_migration_state = AiMigrationState::Idle;
    state.summary.ai_migration_state = Some(AiMigrationState::Idle);
    state.summary.ai_migration_candidate = None;
    state.cc_status = Status::Connected;
    state.summary.cc_status = Some(Status::Connected);
    state.summary.status =
        if state.summary.proxy.is_some() && state.proxy_status != Status::Connected {
            state.proxy_status
        } else {
            Status::Connected
        };
    state.summary.error = None;
    state.summary.diagnostics.ai_route_verification.reset();
    if let Some(request) = state.last_request.as_mut() {
        request.cc_local_port = next_endpoint.port;
    }
    state.events.push(
        EventComponent::AiRoute,
        EventAction::Migrate,
        EventOutcome::Success,
        None,
        Some(elapsed_ms(started)),
    );
    Ok(exposed_state_summary(&state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_bridge::{
        authenticated_relay::{AuthenticatedRelay, RelayMode},
        cc_compatibility::{CcContractId, CcRouteMode},
        cc_identity::{CcInstallKind, CcVersionSource, HostPlatform},
        cc_service::{CcInstanceCandidate, CcObservationFreshness, CcServiceState},
        ssh::ManagedSsh,
        RemoteTarget, RemoteTargetCompatibility, RemoteTargetSource, SshAuthMethod,
    };
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Barrier,
        },
        thread,
    };

    struct LiveSsh;
    impl ManagedSsh for LiveSsh {
        fn is_running(&mut self) -> BridgeResult<bool> {
            Ok(true)
        }
    }

    fn spawn_tagged_ai_upstream(tag: &'static str) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let body = format!("{{\"upstream\":\"{tag}\"}}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, hits)
    }

    fn send_ai_request(port: u16, request: &str) -> String {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    fn make_verified_cc_obs(
        port: u16,
        pid: u32,
        start_time: u64,
        install_id: &str,
        version: &str,
        contract: CcContractId,
    ) -> CcServiceObservation {
        let instance_id = format!("ccrun:{install_id}:{pid}:{start_time}");
        let cand = CcInstanceCandidate {
            local_port: port,
            instance_id: instance_id.clone(),
            install_identity: install_id.into(),
            install_kind: CcInstallKind::Installed,
            version: Some(version.into()),
            version_source: CcVersionSource::BinaryMetadata,
            compatibility: CcCompatibilityStatus::Compatible,
            contract_id: Some(contract),
            route_mode: CcRouteMode::Routing,
            healthy: true,
            error_code: None,
        };
        CcServiceObservation {
            service: CcServiceState::Recognized,
            local_port: port,
            owner_pid: Some(pid),
            owner_start_time: Some(start_time),
            observed_listener: true,
            host_platform: HostPlatform::Windows,
            installed: true,
            version: Some(version.into()),
            version_source: CcVersionSource::BinaryMetadata,
            compatibility: Some(CcCompatibilityStatus::Compatible),
            contract_id: Some(contract),
            route_mode: CcRouteMode::Routing,
            instance_id: Some(instance_id),
            install_identity: Some(install_id.into()),
            install_kind: CcInstallKind::Installed,
            candidates: vec![cand],
            error_code: None,
            freshness: CcObservationFreshness::Fresh,
        }
    }

    fn make_store_with_dual_lanes(
        proxy_port: u16,
        ai_port: u16,
    ) -> (Arc<StateStore>, u16, u16, String) {
        let ai_relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: ai_port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let ai_ingress = ai_relay.port();
        let ai_token = ai_relay.token().to_string();
        let ai_route = ai_relay.ai_route(15721);
        let proxy_relay = AuthenticatedRelay::start_with_ai_route(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: proxy_port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::General(ProxyProtocol::Http),
            Some(ai_route),
        )
        .unwrap();
        let proxy_ingress = proxy_relay.port();

        let state_store = Arc::new(StateStore::default());
        {
            let mut s = state_store.lock().unwrap();
            s.connection_generation = 7;
            s.child = Some(Box::new(LiveSsh));
            s.target_fingerprint = Some("fp-linux-d04".into());
            s.proxy_status = Status::Connected;
            s.cc_status = Status::Connected;
            s.summary.status = Status::Connected;
            s.summary.proxy_status = Some(Status::Connected);
            s.summary.cc_status = Some(Status::Connected);
            s.summary.target = Some(RemoteTarget {
                id: "manual|linux-d04".into(),
                display_name: "Linux D04".into(),
                source: RemoteTargetSource::Manual,
                source_label: "Manual".into(),
                config_path: String::new(),
                ssh_alias: None,
                host: Some("10.0.0.10".into()),
                user: Some("dev".into()),
                port: Some(22),
                identity_file: None,
                authentication_method: SshAuthMethod::IdentityFile,
                available: true,
                compatibility: RemoteTargetCompatibility::Compatible,
                unavailable_reason: None,
                can_open_vscode: false,
                can_open_mobaxterm: false,
            });
            s.summary.proxy = Some(Endpoint {
                local: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: proxy_port,
                    protocol: ProxyProtocol::Http,
                },
                remote_port: 17897,
            });
            s.summary.cc = Some(Endpoint {
                local: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: ai_port,
                    protocol: ProxyProtocol::Http,
                },
                remote_port: 15721,
            });
            let init_obs = make_verified_cc_obs(
                ai_port,
                1001,
                5000,
                "ccinst:primary",
                "4.0.51",
                CcContractId::V4_0_51,
            );
            let t = s.cc_service.begin();
            let det = s.cc_service.publish(t, init_obs.clone());
            s.bound_cc_instance =
                init_obs.to_bound_instance(det.revision, s.cc_service.published_ticket());
            s.proxy_relay = Some(proxy_relay);
            s.ai_relay = Some(ai_relay);
        }
        (state_store, ai_ingress, proxy_ingress, ai_token)
    }

    #[test]
    fn d_t09_t10_t11_t12_t13_cc_port_restart_migration_and_isolation() {
        let (proxy_port, proxy_hits) = spawn_tagged_ai_upstream("NET");
        let (cc_a, hits_a) = spawn_tagged_ai_upstream("CC-A");
        let (cc_b, hits_b) = spawn_tagged_ai_upstream("CC-B");
        let (cc_c, hits_c) = spawn_tagged_ai_upstream("CC-C");
        let (state_store, ai_ingress, proxy_ingress, ai_token) =
            make_store_with_dual_lanes(proxy_port, cc_a);

        // Baseline: direct AI ingress AND General-worker AI special route hit CC-A.
        let direct_req = format!(
            "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {ai_token}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        let general_ai_req = format!(
            "POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {ai_token}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        assert!(send_ai_request(ai_ingress, &direct_req).contains("CC-A"));
        assert!(send_ai_request(proxy_ingress, &general_ai_req).contains("CC-A"));
        assert_eq!(hits_a.load(Ordering::SeqCst), 2);
        assert_eq!(hits_b.load(Ordering::SeqCst), 0);

        // D-T09 + D-T10 + D-T13: Same CC installation restarts with new PID/start_time on port B.
        // Ingress port, remote port (15721), and AI session token stay unchanged;
        // BOTH direct AI ingress AND General-worker AI route atomically switch to CC-B!
        let obs_b = make_verified_cc_obs(
            cc_b,
            2002,
            9000,
            "ccinst:primary",
            "4.0.51",
            CcContractId::V4_0_51,
        );
        let summary_b = migrate_ai_upstream_with(
            &state_store,
            obs_b.instance_id.clone(),
            Some(cc_b),
            0,
            true,
            false,
            Duration::from_secs(2),
            |_| true,
            || {
                let mut s = state_store.lock().unwrap();
                let t = s.cc_service.begin();
                let det = s.cc_service.publish(t, obs_b.clone());
                let seq = s.cc_service.published_ticket();
                Ok((det, obs_b.clone(), seq))
            },
            |_| Ok("fp-linux-d04".into()),
        )
        .unwrap();
        assert_eq!(summary_b.cc.as_ref().unwrap().remote_port, 15721);
        assert_eq!(summary_b.cc.as_ref().unwrap().local.port, cc_b);
        assert!(summary_b.ai_route_generation.unwrap() > 1);
        assert!(send_ai_request(ai_ingress, &direct_req).contains("CC-B"));
        assert!(send_ai_request(proxy_ingress, &general_ai_req).contains("CC-B"));
        assert_eq!(hits_a.load(Ordering::SeqCst), 2);
        assert_eq!(hits_b.load(Ordering::SeqCst), 2);

        // Switching to a DIFFERENT installation without allow_instance_switch MUST fail closed!
        let foreign_obs = make_verified_cc_obs(
            cc_c,
            3003,
            12000,
            "ccinst:different-portable",
            "4.0.51",
            CcContractId::V4_0_51,
        );
        let err = migrate_ai_upstream_with(
            &state_store,
            foreign_obs.instance_id.clone(),
            Some(cc_c),
            0,
            true,
            false,
            Duration::from_secs(2),
            |_| false, // D-T11: old port already dead -> immediately pauses AI
            || {
                let mut s = state_store.lock().unwrap();
                let t = s.cc_service.begin();
                let det = s.cc_service.publish(t, foreign_obs.clone());
                let seq = s.cc_service.published_ticket();
                Ok((det, foreign_obs.clone(), seq))
            },
            |_| Ok("fp-linux-d04".into()),
        )
        .unwrap_err();
        assert_eq!(err, "confirmationRequired");
        // D-T11 / D-T12: AI lane is paused (zero traffic to CC-B or CC-C), while network lane works!
        assert!(send_ai_request(ai_ingress, &direct_req).is_empty());
        assert_eq!(hits_c.load(Ordering::SeqCst), 0);
        let net_resp = send_ai_request(
            proxy_ingress,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
        );
        assert!(net_resp.contains("NET"));
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        // D-T12: Incompatible/failed probe keeps AI paused and leaves network lane untouched.
        let bad_err = migrate_ai_upstream_with(
            &state_store,
            None,
            None,
            0,
            true,
            false,
            Duration::from_secs(2),
            |_| false,
            || {
                let mut s = state_store.lock().unwrap();
                let t = s.cc_service.begin();
                let obs = CcServiceObservation::failed_tombstone(
                    cc_c,
                    HostPlatform::Windows,
                    "ccVersionUnknown",
                );
                let det = s.cc_service.publish(t, obs.clone());
                let seq = s.cc_service.published_ticket();
                Ok((det, obs, seq))
            },
            |_| Ok("fp-linux-d04".into()),
        )
        .unwrap_err();
        assert_eq!(bad_err, "ccVersionUnknown");
        assert!(send_ai_request(
            proxy_ingress,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
        )
        .contains("NET"));

        // Explicit allow_instance_switch=true migrates cleanly to CC-C.
        let summary_c = migrate_ai_upstream_with(
            &state_store,
            foreign_obs.instance_id.clone(),
            Some(cc_c),
            0,
            true,
            true,
            Duration::from_secs(2),
            |_| false,
            || {
                let mut s = state_store.lock().unwrap();
                let t = s.cc_service.begin();
                let det = s.cc_service.publish(t, foreign_obs.clone());
                let seq = s.cc_service.published_ticket();
                Ok((det, foreign_obs.clone(), seq))
            },
            |_| Ok("fp-linux-d04".into()),
        )
        .unwrap();
        assert_eq!(summary_c.cc.as_ref().unwrap().local.port, cc_c);
        assert!(send_ai_request(ai_ingress, &direct_req).contains("CC-C"));
        assert_eq!(hits_c.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn d_t19_t20_t21_t22_deterministic_barrier_races_for_ai_migration() {
        let (proxy_port, _) = spawn_tagged_ai_upstream("NET");
        let (cc_a, _) = spawn_tagged_ai_upstream("CC-A");
        let (cc_b, hits_b) = spawn_tagged_ai_upstream("CC-B");

        // D-T19 + D-T20: Single-flight rejects concurrent click AND newer CC scan
        // arriving before Phase-4 CAS aborts migration so stale candidate B never commits.
        {
            let (state_store, ai_ingress, _, ai_token) =
                make_store_with_dual_lanes(proxy_port, cc_a);
            let entered_discover = Arc::new(Barrier::new(2));
            let release_discover = Arc::new(Barrier::new(2));
            let s1 = Arc::clone(&state_store);
            let b_in = Arc::clone(&entered_discover);
            let b_go = Arc::clone(&release_discover);
            let obs_b = make_verified_cc_obs(
                cc_b,
                2100,
                7000,
                "ccinst:primary",
                "4.0.51",
                CcContractId::V4_0_51,
            );
            let obs_b_bg = obs_b.clone();

            let worker = thread::spawn(move || {
                migrate_ai_upstream_with(
                    &s1,
                    obs_b_bg.instance_id.clone(),
                    Some(cc_b),
                    0,
                    true,
                    false,
                    Duration::from_secs(2),
                    |_| true,
                    || {
                        let (det, obs, seq) = {
                            let mut s = s1.lock().unwrap();
                            let t = s.cc_service.begin();
                            let det = s.cc_service.publish(t, obs_b_bg.clone());
                            let seq = s.cc_service.published_ticket();
                            (det, obs_b_bg.clone(), seq)
                        };
                        b_in.wait();
                        b_go.wait();
                        Ok((det, obs, seq))
                    },
                    |_| Ok("fp-linux-d04".into()),
                )
            });

            entered_discover.wait();
            // D-T19: Duplicate concurrent migration click rejected immediately!
            let dup = migrate_ai_upstream_with(
                &state_store,
                None,
                None,
                0,
                true,
                false,
                Duration::from_secs(1),
                |_| true,
                || unreachable!("single-flight rejects before discovery"),
                |_| unreachable!(),
            );
            assert_eq!(dup.unwrap_err(), "aiMigrationInProgress");

            // D-T20: Publish a newer CC scan tombstone BEFORE worker reaches Phase 4 CAS!
            {
                let mut s = state_store.lock().unwrap();
                let t_newer = s.cc_service.begin();
                s.cc_service.publish(
                    t_newer,
                    CcServiceObservation::failed_tombstone(
                        cc_b,
                        HostPlatform::Windows,
                        "ccHealthFailed",
                    ),
                );
            }
            release_discover.wait();
            assert_eq!(worker.join().unwrap().unwrap_err(), "activeChanged");
            assert_eq!(hits_b.load(Ordering::SeqCst), 0);
            let req = format!(
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {ai_token}\r\nContent-Length: 2\r\n\r\n{{}}"
            );
            assert!(send_ai_request(ai_ingress, &req).is_empty());
        }

        // D-T21: Disconnect / generation bump during migration -> old task returns
        // operationCancelled and NEVER touches new generation resources.
        {
            let (state_store, _, _, _) = make_store_with_dual_lanes(proxy_port, cc_a);
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let s1 = Arc::clone(&state_store);
            let b_in = Arc::clone(&entered);
            let b_go = Arc::clone(&release);
            let obs_b = make_verified_cc_obs(
                cc_b,
                2200,
                8000,
                "ccinst:primary",
                "4.0.51",
                CcContractId::V4_0_51,
            );
            let worker = thread::spawn(move || {
                migrate_ai_upstream_with(
                    &s1,
                    obs_b.instance_id.clone(),
                    Some(cc_b),
                    0,
                    true,
                    false,
                    Duration::from_secs(2),
                    |_| true,
                    || {
                        let (det, obs, seq) = {
                            let mut s = s1.lock().unwrap();
                            let t = s.cc_service.begin();
                            let det = s.cc_service.publish(t, obs_b.clone());
                            let seq = s.cc_service.published_ticket();
                            (det, obs_b.clone(), seq)
                        };
                        b_in.wait();
                        b_go.wait();
                        Ok((det, obs, seq))
                    },
                    |_| Ok("fp-linux-d04".into()),
                )
            });
            entered.wait();
            {
                let mut s = state_store.lock().unwrap();
                s.connection_generation = s.connection_generation.wrapping_add(1);
                s.ai_migration_in_flight = None;
                s.cc_status = Status::Connected;
            }
            release.wait();
            assert_eq!(worker.join().unwrap().unwrap_err(), "operationCancelled");
            assert_eq!(state_store.lock().unwrap().cc_status, Status::Connected);
        }

        // D-T22: Revocation during migration -> Phase 4 MUST fail closed and NEVER
        // revive the revoked AI relay.
        {
            let (state_store, ai_ingress, _, ai_token) =
                make_store_with_dual_lanes(proxy_port, cc_a);
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let s1 = Arc::clone(&state_store);
            let b_in = Arc::clone(&entered);
            let b_go = Arc::clone(&release);
            let obs_b = make_verified_cc_obs(
                cc_b,
                2300,
                9000,
                "ccinst:primary",
                "4.0.51",
                CcContractId::V4_0_51,
            );
            let worker = thread::spawn(move || {
                migrate_ai_upstream_with(
                    &s1,
                    obs_b.instance_id.clone(),
                    Some(cc_b),
                    0,
                    true,
                    false,
                    Duration::from_secs(2),
                    |_| true,
                    || {
                        let (det, obs, seq) = {
                            let mut s = s1.lock().unwrap();
                            let t = s.cc_service.begin();
                            let det = s.cc_service.publish(t, obs_b.clone());
                            let seq = s.cc_service.published_ticket();
                            (det, obs_b.clone(), seq)
                        };
                        b_in.wait();
                        b_go.wait();
                        Ok((det, obs, seq))
                    },
                    |_| Ok("fp-linux-d04".into()),
                )
            });
            entered.wait();
            {
                let s = state_store.lock().unwrap();
                s.ai_relay.as_ref().unwrap().revoke();
            }
            release.wait();
            assert_eq!(worker.join().unwrap().unwrap_err(), "relayUnavailable");
            assert!(state_store
                .lock()
                .unwrap()
                .ai_relay
                .as_ref()
                .unwrap()
                .gate_state()
                .is_revoked());
            let _ = (ai_ingress, ai_token);
        }
    }
}
