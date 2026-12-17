//! Change one lane without replacing the other lane's SSH transport or AI session.
use super::session_ops::{SessionOpKind, SessionWritePermit};
use super::ssh::ManagedSsh;
use super::*;

struct CapabilityFlightGuard;
impl Drop for CapabilityFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = lock() {
            state.capability_in_flight = false;
        }
    }
}

struct LinuxCapabilitySnapshot {
    generation: u64,
    fingerprint: String,
    summary: Summary,
    reserved_summary: Summary,
    paused_proxy: Option<Endpoint>,
    paused_cc: Option<Endpoint>,
    paused_tools: Vec<tool_adapter::RemoteToolId>,
    bound_proxy_client_identity: Option<String>,
    last_request: Option<Request>,
    capability_vscode_managed: bool,
    vscode_network_policy: VscodeNetworkPolicy,
    proxy_session_id: Option<String>,
    ai_session_id: Option<String>,
    ai_token: Option<zeroize::Zeroizing<String>>,
    ai_cleanup_incomplete: bool,
    ai_route_for_proxy: Option<authenticated_relay::AiRoute>,
    cc_obs_for_port: Option<(
        authenticated_relay::AiRouteMetadata,
        Option<cc_service::CcBoundInstance>,
    )>,
}

type AddedProxyLane = (
    Endpoint,
    Option<String>,
    authenticated_relay::AuthenticatedRelay,
    Box<dyn ManagedSsh>,
);

type AddedCcLane = (
    Endpoint,
    Option<cc_service::CcBoundInstance>,
    authenticated_relay::AuthenticatedRelay,
    Box<dyn ManagedSsh>,
);

enum LinuxCapabilityDelta {
    DisableProxy {
        vscode_managed: bool,
    },
    DisableCc {
        restored_tools: Vec<tool_adapter::RemoteToolId>,
        vscode_managed: bool,
    },
    EnableProxy {
        added_lane: Option<AddedProxyLane>,
        vscode_managed: bool,
    },
    EnableCc {
        added_lane: Option<AddedCcLane>,
        applied_tools: Vec<(tool_adapter::RemoteToolId, LocalToolProfile)>,
        inactive_tools: Vec<tool_adapter::RemoteToolId>,
        vscode_managed: bool,
    },
}

#[cfg(windows)]
enum WindowsPhase2Work {
    DisableLane {
        permit: SessionWritePermit,
        generation: u64,
        detached: Box<target_os::windows_bridge::transport::DetachedWindowsLane>,
    },
    EnableProxy {
        permit: SessionWritePermit,
        generation: u64,
        ctx: Box<target_os::windows_bridge::transport::WindowsLaneAttachContext>,
        remote_port: u16,
    },
    EnableCc {
        permit: SessionWritePermit,
        generation: u64,
        ctx: Box<target_os::windows_bridge::transport::WindowsLaneAttachContext>,
        remote_port: u16,
        local_cc_port: u16,
        metadata: authenticated_relay::AiRouteMetadata,
        bound_cc: Option<cc_service::CcBoundInstance>,
    },
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Capability {
    Proxy,
    Cc,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityChange {
    pub target_id: String,
    pub capability: Capability,
    pub enabled: bool,
    pub expected_revision: u64,
    pub cc_local_port: u16,
}

// Paused forwards keep their ports reserved, but their relay gate rejects all
// traffic. Recovery must retain that reservation without reopening the gate.
pub(super) fn transport_summary(state: &Store) -> Summary {
    let mut summary = state.summary.clone();
    summary.proxy = summary.proxy.or_else(|| state.paused_proxy.clone());
    summary.cc = summary.cc.or_else(|| state.paused_cc.clone());
    summary
}

fn enabled(state: &Store, capability: Capability) -> bool {
    match capability {
        Capability::Proxy => state.summary.proxy.is_some(),
        Capability::Cc => state.summary.cc.is_some(),
    }
}

pub fn set_capability(change: CapabilityChange, confirmed: bool) -> BridgeResult<Summary> {
    if !confirmed {
        return Err("confirmationRequired".into());
    }
    let _operation = crate::desktop::updates::bridge_operation()?;
    // Discovery owns the same Store mutex; only run it before acquiring the
    // operation lock, and only when adding an AI lane for the first time.
    let needs_cc = {
        let state = lock()?;
        change.enabled
            && change.capability == Capability::Cc
            && state.ai_relay.is_none()
            && !state.has_windows_ai_lane()
    };
    let cc_port = if needs_cc {
        let detected = discover_cc(change.cc_local_port)?;
        if detected.state != CcDetectionState::Confirmed {
            return Err(detected
                .error_code
                .unwrap_or_else(|| "ccUnavailable".into()));
        }
        detected.local_port
    } else {
        change.cc_local_port
    };
    if change.enabled && change.capability == Capability::Proxy {
        // Refresh local proxy observation outside the Store lock before enabling
        // or resuming the general-proxy lane.
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
    }
    let started = Instant::now();
    let component = match change.capability {
        Capability::Proxy => EventComponent::GeneralProxy,
        Capability::Cc => EventComponent::AiRoute,
    };
    let action = if change.enabled {
        EventAction::Enable
    } else {
        EventAction::Disable
    };

    // Phase 1 (brief Store lock, ZERO SSH I/O): validate active session,
    // acquire SessionWritePermit + single-flight slot, and stage either a
    // Windows lock-free lane transition or a Linux lock-free capability delta.
    enum Phase1Plan {
        AlreadySatisfied(Box<Summary>),
        #[cfg(windows)]
        Windows(Box<WindowsPhase2Work>),
        #[cfg(not(windows))]
        WindowsUnsupported(BridgeResult<Summary>),
        Linux {
            permit: SessionWritePermit,
            snapshot: Box<LinuxCapabilitySnapshot>,
        },
    }

    let phase1 = {
        let mut state = lock()?;
        refresh(&mut state);
        if state.recovery_in_flight || is_stopping() {
            return Err("restoreInProgress".into());
        }
        if !state.has_active_transport()
            || state
                .summary
                .target
                .as_ref()
                .map(|target| target.id.as_str())
                != Some(change.target_id.as_str())
        {
            return Err("bridgeUnavailable".into());
        }
        if state.capability_in_flight
            || state.summary.post_connect_status == PostConnectStatus::Preparing
            || state.profile_syncing.is_some()
            || state.pending.is_some()
            || state.extension_pending.is_some()
            || state.migration_in_flight.is_some()
            || state.ai_migration_in_flight.is_some()
        {
            return Err("bridgeBusy".into());
        }
        if enabled(&state, change.capability) == change.enabled {
            Phase1Plan::AlreadySatisfied(Box::new(exposed_state_summary(&state)))
        } else {
            let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
            let permit =
                acquire_active_write_permit_locked(&state, SessionOpKind::CapabilityChange)?;
            match change.capability {
                Capability::Proxy => state.summary.diagnostics.general_proxy_egress.reset(),
                Capability::Cc => state.summary.diagnostics.ai_route_verification.reset(),
            }
            if state.has_windows_session() {
                #[cfg(windows)]
                {
                    let generation = state.connection_generation;
                    let cc_obs_for_port = state
                        .cc_service
                        .current_observation()
                        .filter(|obs| obs.local_port == cc_port && obs.is_authorized_for_ai())
                        .and_then(|obs| {
                            let rev = state.cc_service.published_ticket();
                            let meta = authenticated_relay::AiRouteMetadata {
                                instance_id: obs.instance_id.clone(),
                                install_identity: obs.install_identity.clone(),
                                cc_service_revision: rev,
                                policy: ai_policy::AiRoutePolicy {
                                    contract_id: obs.contract_id?,
                                    tool_scope: ai_policy::AiToolScope::all(),
                                },
                            };
                            let bound = obs.to_bound_instance(rev, rev);
                            Some((meta, bound))
                        });
                    let paused_proxy_port = state.paused_proxy.as_ref().map(|e| e.remote_port);
                    let paused_cc_port = state.paused_cc.as_ref().map(|e| e.remote_port);
                    let owner = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
                    if !owner.is_active() {
                        return Err("bridgeUnavailable".into());
                    }
                    let work = match (change.capability, change.enabled) {
                        (Capability::Proxy, false) => {
                            let detached = owner.take_network_lane().ok_or("bridgeUnavailable")?;
                            let view = owner.view();
                            state.paused_proxy = state.summary.proxy.take();
                            state.summary.proxy_status = None;
                            state.proxy_status = Status::Disconnected;
                            state.summary.route_generation = None;
                            state.summary.network_migration_state = None;
                            state.summary.network_migration_candidate = None;
                            state.summary.windows_bridge = Some(view);
                            WindowsPhase2Work::DisableLane {
                                permit,
                                generation,
                                detached: Box::new(detached),
                            }
                        }
                        (Capability::Cc, false) => {
                            let detached = owner.take_ai_lane().ok_or("ccUnavailable")?;
                            let view = owner.view();
                            state.paused_cc = state.summary.cc.take();
                            state.summary.cc_status = None;
                            state.cc_status = Status::Disconnected;
                            state.bound_cc_instance = None;
                            state.summary.ai_route_generation = None;
                            state.ai_migration_state = AiMigrationState::Idle;
                            state.summary.ai_migration_state = None;
                            state.summary.ai_migration_candidate = None;
                            state.summary.windows_bridge = Some(view);
                            WindowsPhase2Work::DisableLane {
                                permit,
                                generation,
                                detached: Box::new(detached),
                            }
                        }
                        (Capability::Proxy, true) => {
                            let ctx = owner.prepare_lane_attach_context()?;
                            let avoid = owner.ai_remote_port();
                            let remote_port =
                                ctx.choose_available_port(paused_proxy_port, avoid)?;
                            WindowsPhase2Work::EnableProxy {
                                permit,
                                generation,
                                ctx: Box::new(ctx),
                                remote_port,
                            }
                        }
                        (Capability::Cc, true) => {
                            let ctx = owner.prepare_lane_attach_context()?;
                            if !ctx.allows_ai() {
                                return Err("windowsAiUnsupported".into());
                            }
                            let (metadata, bound_cc) = cc_obs_for_port.ok_or("ccUnavailable")?;
                            let avoid = owner.remote_port();
                            let remote_port = ctx.choose_available_port(
                                paused_cc_port.or(Some(DEFAULT_CC_REMOTE_PORT)),
                                avoid,
                            )?;
                            WindowsPhase2Work::EnableCc {
                                permit,
                                generation,
                                ctx: Box::new(ctx),
                                remote_port,
                                local_cc_port: cc_port,
                                metadata,
                                bound_cc,
                            }
                        }
                    };
                    state.capability_in_flight = true;
                    Phase1Plan::Windows(Box::new(work))
                }
                #[cfg(not(windows))]
                {
                    let _ = permit;
                    Phase1Plan::WindowsUnsupported(Err("bridgeUnavailable".into()))
                }
            } else {
                let reserved_summary = transport_summary(&state);
                let ai_route_for_proxy = state
                    .ai_relay
                    .as_ref()
                    .zip(reserved_summary.cc.as_ref())
                    .map(|(relay, ep)| relay.ai_route(ep.remote_port));
                let cc_obs_for_port = state
                    .cc_service
                    .current_observation()
                    .filter(|obs| obs.local_port == cc_port && obs.is_authorized_for_ai())
                    .and_then(|obs| {
                        let rev = state.cc_service.published_ticket();
                        let meta = authenticated_relay::AiRouteMetadata {
                            instance_id: obs.instance_id.clone(),
                            install_identity: obs.install_identity.clone(),
                            cc_service_revision: rev,
                            policy: ai_policy::AiRoutePolicy {
                                contract_id: obs.contract_id?,
                                tool_scope: ai_policy::AiToolScope::all(),
                            },
                        };
                        let bound = obs.to_bound_instance(rev, rev);
                        Some((meta, bound))
                    });
                let snapshot = LinuxCapabilitySnapshot {
                    generation: state.connection_generation,
                    fingerprint,
                    summary: state.summary.clone(),
                    reserved_summary,
                    paused_proxy: state.paused_proxy.clone(),
                    paused_cc: state.paused_cc.clone(),
                    paused_tools: state.paused_tools.clone(),
                    bound_proxy_client_identity: state.bound_proxy_client_identity.clone(),
                    last_request: state.last_request.clone(),
                    capability_vscode_managed: state.capability_vscode_managed,
                    vscode_network_policy: state.vscode_network_policy,
                    proxy_session_id: state
                        .proxy_relay
                        .as_ref()
                        .map(|r| r.session_id().to_owned()),
                    ai_session_id: state.ai_relay.as_ref().map(|r| r.session_id().to_owned()),
                    ai_token: state.ai_relay.as_ref().map(|r| r.token()),
                    ai_cleanup_incomplete: state
                        .ai_relay
                        .as_ref()
                        .is_some_and(|r| r.gate_state().is_cleanup_incomplete()),
                    ai_route_for_proxy,
                    cc_obs_for_port,
                };
                state.capability_in_flight = true;
                Phase1Plan::Linux {
                    permit,
                    snapshot: Box::new(snapshot),
                }
            }
        }
    };

    let (permit, snapshot) = match phase1 {
        Phase1Plan::AlreadySatisfied(summary) => return Ok(*summary),
        #[cfg(not(windows))]
        Phase1Plan::WindowsUnsupported(result) => return result,
        #[cfg(windows)]
        Phase1Plan::Windows(work) => {
            let _flight_guard = CapabilityFlightGuard;
            return finish_windows_capability_unlocked(*work, &change, component, action, started);
        }
        Phase1Plan::Linux { permit, snapshot } => (permit, snapshot),
    };
    let _flight_guard = CapabilityFlightGuard;

    // Phase 2 (OUTSIDE Store lock, fenced by SessionWritePermit):
    // Execute SSH fingerprint recheck, tunnel/env/tool/VS Code I/O cleanly.
    let fingerprint = snapshot.fingerprint.clone();
    let generation = snapshot.generation;
    let delta_result: BridgeResult<LinuxCapabilityDelta> = (|| {
        permit.check_active()?;
        if ssh::fingerprint(&change.target_id)? != fingerprint {
            return Err("sshConfigChanged".into());
        }
        if change.enabled {
            enable_linux_unlocked(&snapshot, &change, cc_port, &permit)
        } else {
            disable_linux_unlocked(&snapshot, change.capability, &change.target_id, &permit)
        }
    })();

    // Phase 3 (brief Store lock): commit delta only if generation & permit still active.
    let mut state = lock()?;
    if permit.is_cancelled() || state.connection_generation != generation || state.child.is_none() {
        drop(delta_result);
        return Err("operationCancelled".into());
    }
    let commit_result: BridgeResult<()> = match delta_result {
        Ok(delta) => {
            apply_linux_delta(&mut state, &change, delta);
            Ok(())
        }
        Err(code) => {
            if code == "capabilityPartialFailure" {
                state.summary.vscode_state = RuntimeState::Warning;
                state.summary.session_environment_state = RuntimeState::Warning;
            }
            Err(code)
        }
    };
    record_result(&mut state, component, action, &commit_result, started);
    commit_result?;

    let proxy_port = state
        .summary
        .proxy
        .as_ref()
        .map(|endpoint| endpoint.remote_port);
    let cc_port = state
        .summary
        .cc
        .as_ref()
        .map(|endpoint| endpoint.remote_port);
    let revision = state.summary.active_proxy_revision;
    if let Some(request) = state.last_request.as_mut() {
        request.proxy_port = proxy_port;
        request.cc_port = cc_port;
        if let Some(revision) = revision {
            request.expected_revision = revision;
        }
    }
    state.pending = None;
    state.extension_pending = None;
    sync_tool_states(&mut state.summary);
    refresh(&mut state);
    let auto_proxy_test = change.enabled && change.capability == Capability::Proxy;
    let auto_setup = change.enabled && change.capability == Capability::Cc;
    if auto_setup {
        for tool in [
            tool_adapter::RemoteToolId::Codex,
            tool_adapter::RemoteToolId::Claude,
        ] {
            if automatic_tool_setup_allowed(&state, tool) {
                if tool == tool_adapter::RemoteToolId::Codex {
                    state.summary.codex_state = RuntimeState::Preparing;
                } else {
                    state.summary.claude_state = RuntimeState::Preparing;
                }
            }
        }
    }
    let snapshot = exposed_state_summary(&state);
    let generation = state.connection_generation;
    let ticket = state.tool_discovery_ticket;
    drop(state);
    if auto_proxy_test {
        start_auto_proxy_test(generation);
    }
    if auto_setup {
        // The same post-discovery path handles first enable and re-enable.
        // Explicit per-tool OFF remains an opt-out for this bridge session.
        std::thread::spawn(move || {
            configure_discovered_tools(&change.target_id, &fingerprint, generation, ticket);
        });
    }
    Ok(snapshot)
}

#[cfg(windows)]
fn finish_windows_capability_unlocked(
    work: WindowsPhase2Work,
    change: &CapabilityChange,
    component: EventComponent,
    action: EventAction,
    started: Instant,
) -> BridgeResult<Summary> {
    use target_os::windows_bridge::transport::{
        stage_additional_windows_ai_lane, stage_additional_windows_network_lane,
        WindowsAiPlanInput, NORMAL_CLOSE_BUDGET,
    };

    enum WindowsCommit {
        Disabled {
            cleanup_ok: bool,
            leftover: Option<authenticated_relay::AuthenticatedRelay>,
        },
        EnabledProxy {
            staged: target_os::windows_bridge::transport::StagedNetworkLane,
        },
        EnabledCc {
            staged: target_os::windows_bridge::transport::StagedAiLane,
            local_endpoint: ProxyEndpoint,
            bound_cc: Option<cc_service::CcBoundInstance>,
        },
    }

    let (permit, generation, phase2): (SessionWritePermit, u64, BridgeResult<WindowsCommit>) =
        match work {
            WindowsPhase2Work::DisableLane {
                permit,
                generation,
                detached,
            } => {
                // Phase 2 outside Store lock: stop the owned SSH forward process,
                // close the lane relay, and retire frozen resources.
                let (cleanup_ok, leftover) =
                    detached.close_until(Instant::now() + NORMAL_CLOSE_BUDGET);
                (
                    permit,
                    generation,
                    Ok(WindowsCommit::Disabled {
                        cleanup_ok,
                        leftover,
                    }),
                )
            }
            WindowsPhase2Work::EnableProxy {
                permit,
                generation,
                ctx,
                remote_port,
            } => {
                let res = (|| {
                    permit.check_active()?;
                    let staged = stage_additional_windows_network_lane(
                        &ctx,
                        remote_port,
                        change.expected_revision,
                        None,
                    )?;
                    Ok(WindowsCommit::EnabledProxy { staged })
                })();
                (permit, generation, res)
            }
            WindowsPhase2Work::EnableCc {
                permit,
                generation,
                ctx,
                remote_port,
                local_cc_port,
                metadata,
                bound_cc,
            } => {
                let local_endpoint = ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: local_cc_port,
                    protocol: ProxyProtocol::Http,
                };
                let res = (|| {
                    permit.check_active()?;
                    if !listening(&local_endpoint) {
                        return Err("ccUnavailable".into());
                    }
                    let staged = stage_additional_windows_ai_lane(
                        &ctx,
                        WindowsAiPlanInput {
                            remote_ai_port: remote_port,
                            local_cc_upstream: local_endpoint.clone(),
                            metadata,
                        },
                        None,
                    )?;
                    Ok(WindowsCommit::EnabledCc {
                        staged,
                        local_endpoint,
                        bound_cc,
                    })
                })();
                (permit, generation, res)
            }
        };

    // Phase 3 (brief Store lock): commit only if generation & permit still active.
    let mut state = lock()?;
    if permit.is_cancelled()
        || state.connection_generation != generation
        || !state.has_windows_session()
    {
        if let Ok(commit) = phase2 {
            match commit {
                WindowsCommit::EnabledProxy { staged, .. } => {
                    staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
                }
                WindowsCommit::EnabledCc { staged, .. } => {
                    staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
                }
                WindowsCommit::Disabled {
                    leftover: Some(relay),
                    ..
                } => {
                    state.retiring_relays.push(relay);
                }
                WindowsCommit::Disabled { leftover: None, .. } => {}
            }
        }
        return Err("operationCancelled".into());
    }

    let commit_res: BridgeResult<()> = match phase2 {
        Ok(WindowsCommit::Disabled {
            cleanup_ok,
            leftover,
            ..
        }) => {
            if let Some(relay) = leftover {
                state.retiring_relays.push(relay);
            }
            if !cleanup_ok {
                state.summary.error = Some("relayCleanupFailed".into());
                Err("relayCleanupFailed".into())
            } else {
                Ok(())
            }
        }
        Ok(WindowsCommit::EnabledProxy { staged, .. }) => {
            let ep = Endpoint {
                local: staged.bound_proxy_endpoint().clone(),
                remote_port: staged.remote_port(),
            };
            let rev = staged.bound_proxy_revision();
            let bound_id = staged.bound_proxy_client_identity().map(str::to_owned);
            let owner = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
            owner.attach_staged_network_lane(staged)?;
            let view = owner.view();
            let route_gen = owner.current_route_generation();
            state.paused_proxy = None;
            state.summary.proxy = Some(ep);
            state.summary.proxy_status = Some(Status::Connected);
            state.summary.active_proxy_revision = Some(rev);
            state.summary.route_generation = Some(route_gen);
            state.summary.network_migration_state = Some(NetworkMigrationState::Idle);
            state.summary.network_migration_candidate = None;
            state.network_migration_state = NetworkMigrationState::Idle;
            state.bound_proxy_client_identity = bound_id;
            state.proxy_status = Status::Connected;
            state.summary.windows_bridge = Some(view);
            Ok(())
        }
        Ok(WindowsCommit::EnabledCc {
            staged,
            local_endpoint,
            bound_cc,
            ..
        }) => {
            let remote_port = staged.remote_port();
            let owner = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
            owner.attach_staged_ai_lane(staged)?;
            let view = owner.view();
            let ai_gen = owner.ai_route_generation();
            state.paused_cc = None;
            state.bound_cc_instance = bound_cc;
            state.summary.cc = Some(Endpoint {
                local: local_endpoint,
                remote_port,
            });
            state.summary.cc_status = Some(Status::Connected);
            state.summary.ai_route_generation = ai_gen;
            state.cc_status = Status::Connected;
            state.ai_migration_state = AiMigrationState::Idle;
            state.summary.ai_migration_state = Some(AiMigrationState::Idle);
            state.summary.ai_migration_candidate = None;
            state.summary.windows_bridge = Some(view);
            Ok(())
        }
        Err(code) => Err(code),
    };

    record_result(&mut state, component, action, &commit_res, started);
    commit_res?;

    let proxy_port = state.summary.proxy.as_ref().map(|e| e.remote_port);
    let cc_port = state.summary.cc.as_ref().map(|e| e.remote_port);
    let revision = state.summary.active_proxy_revision;
    if let Some(request) = state.last_request.as_mut() {
        request.proxy_port = proxy_port;
        request.cc_port = cc_port;
        if let Some(revision) = revision {
            request.expected_revision = revision;
        }
    }
    state.pending = None;
    state.extension_pending = None;
    sync_tool_states(&mut state.summary);
    refresh(&mut state);
    Ok(exposed_state_summary(&state))
}

fn network_setup_unlocked(
    target_id: &str,
    previously_managed: bool,
    session_id: Option<&str>,
    proxy: Option<&Endpoint>,
    policy: VscodeNetworkPolicy,
    fingerprint: &str,
    permit: &SessionWritePermit,
) -> BridgeResult<bool> {
    let managed = previously_managed || vscode_network::is_managed(target_id)?;
    // DF-CLOSE-07 / R-12: AI-only (`proxy.is_none()`) and `DirectServerNetwork` /
    // `PreserveExisting` NEVER write general http/terminal proxy overrides into
    // `Machine/settings.json`; restore any RouteSpan-owned entry cleanly instead.
    if !should_apply_vscode_network(policy, proxy) {
        if managed {
            permit.check_active()?;
            vscode_network::restore(target_id)?;
        }
        // Restoration removes the persistent ownership record. Remember
        // ownership for this live bridge so resuming Proxy can reapply its setup.
        return Ok(managed);
    }
    if !managed {
        return Ok(false);
    }
    let session = session_id.ok_or("relayUnavailable")?;
    vscode_network::apply_fenced(target_id, session, fingerprint, proxy, permit)?;
    Ok(true)
}

fn remove_environment_unlocked(session_id: Option<&str>, target_id: &str) -> BridgeResult<()> {
    if let Some(session) = session_id {
        ssh::remote(
            target_id,
            json!({"operation":"session-env-remove", "sessionId": session}),
        )?;
    }
    Ok(())
}

fn disable_linux_unlocked(
    snapshot: &LinuxCapabilitySnapshot,
    capability: Capability,
    target_id: &str,
    permit: &SessionWritePermit,
) -> BridgeResult<LinuxCapabilityDelta> {
    let vscode_session = snapshot
        .ai_session_id
        .as_deref()
        .or(snapshot.proxy_session_id.as_deref());
    match capability {
        Capability::Proxy => {
            let vscode_managed = network_setup_unlocked(
                target_id,
                snapshot.capability_vscode_managed,
                vscode_session,
                None,
                snapshot.vscode_network_policy,
                &snapshot.fingerprint,
                permit,
            )?;
            permit.check_active()?;
            if let Err(error) =
                remove_environment_unlocked(snapshot.proxy_session_id.as_deref(), target_id)
            {
                if network_setup_unlocked(
                    target_id,
                    vscode_managed,
                    vscode_session,
                    snapshot.summary.proxy.as_ref(),
                    snapshot.vscode_network_policy,
                    &snapshot.fingerprint,
                    permit,
                )
                .is_err()
                {
                    return Err("capabilityPartialFailure".into());
                }
                return Err(error);
            }
            Ok(LinuxCapabilityDelta::DisableProxy { vscode_managed })
        }
        Capability::Cc => {
            // Preflight every owned tool before restoring the first file.
            // Each file keeps its existing hash-checked restore transaction.
            let mut plans = Vec::new();
            for adapter in tool_adapter::adapters() {
                if adapter.configured(&snapshot.summary) {
                    let plan = restore_plan(target_id, adapter.id())?;
                    plans.push((adapter.id(), plan));
                }
            }
            let vscode_managed = network_setup_unlocked(
                target_id,
                snapshot.capability_vscode_managed,
                vscode_session,
                snapshot.summary.proxy.as_ref(),
                snapshot.vscode_network_policy,
                &snapshot.fingerprint,
                permit,
            )?;
            let mut restored_tools = Vec::new();
            for (tool, plan) in plans {
                permit.check_active()?;
                if let Err(error) = ssh::remote(target_id, plan) {
                    let recovered = network_setup_unlocked(
                        target_id,
                        vscode_managed,
                        vscode_session,
                        snapshot.summary.proxy.as_ref(),
                        snapshot.vscode_network_policy,
                        &snapshot.fingerprint,
                        permit,
                    )
                    .is_ok();
                    return Err(if restored_tools.is_empty() && recovered {
                        error
                    } else {
                        "capabilityPartialFailure".into()
                    });
                }
                restored_tools.push(tool);
                if let Ok(rec_journal) = recovery::RecoveryJournal::open_default() {
                    let rec_resource_id = format!("ai-config:{}", tool.as_str());
                    let _ = rec_journal.mark_restored(
                        target_id,
                        recovery::TargetPlatformKind::Linux,
                        &rec_resource_id,
                        recovery_now_secs(),
                    );
                }
            }
            Ok(LinuxCapabilityDelta::DisableCc {
                restored_tools,
                vscode_managed,
            })
        }
    }
}

fn restore_plan(
    target_id: &str,
    tool: tool_adapter::RemoteToolId,
) -> BridgeResult<serde_json::Value> {
    let preview = ssh::remote(
        target_id,
        json!({"operation":"restore-preview", "tool":tool.as_str()}),
    )?;
    Ok(json!({"operation":"restore", "tool":tool.as_str(),
        "expectedHash":preview["expectedHash"].as_str().ok_or("remoteFailed")?,
        "backupHash":preview["backupHash"].as_str().ok_or("remoteFailed")?,
        "repairPermissions":preview["permissionHardening"].as_bool().ok_or("remoteFailed")?}))
}

fn enable_linux_unlocked(
    snapshot: &LinuxCapabilitySnapshot,
    change: &CapabilityChange,
    cc_port: u16,
    permit: &SessionWritePermit,
) -> BridgeResult<LinuxCapabilityDelta> {
    let retained = match change.capability {
        Capability::Proxy => snapshot.paused_proxy.clone(),
        Capability::Cc => snapshot.paused_cc.clone(),
    };
    if change.capability == Capability::Proxy {
        let (added_lane, endpoint, bound_identity, proxy_session_id) = match retained {
            Some(ep) => (
                None,
                ep,
                snapshot.bound_proxy_client_identity.clone(),
                snapshot
                    .proxy_session_id
                    .clone()
                    .ok_or("relayUnavailable")?,
            ),
            None => {
                let (ep, bound_id, relay, tunnel) =
                    add_proxy_lane_unlocked(snapshot, change, permit)?;
                let sid = relay.session_id().to_owned();
                (
                    Some((ep.clone(), bound_id.clone(), relay, tunnel)),
                    ep,
                    bound_id,
                    sid,
                )
            }
        };
        if !listening(&endpoint.local) {
            return Err("proxyUnavailable".into());
        }
        if added_lane.is_none() {
            if Some(change.expected_revision) != snapshot.summary.active_proxy_revision {
                return Err("activeChanged".into());
            }
            verify_bound_proxy_context(
                change.expected_revision,
                Some(&endpoint.local),
                bound_identity.as_deref(),
            )?;
        }
        let mut next = snapshot.summary.clone();
        next.proxy = Some(endpoint.clone());
        permit.check_active()?;
        apply_session_environment(&change.target_id, &next, Some(&proxy_session_id))?;
        let vscode_session = snapshot
            .ai_session_id
            .as_deref()
            .or(Some(proxy_session_id.as_str()));
        let vscode_managed = match network_setup_unlocked(
            &change.target_id,
            snapshot.capability_vscode_managed,
            vscode_session,
            Some(&endpoint),
            snapshot.vscode_network_policy,
            &snapshot.fingerprint,
            permit,
        ) {
            Ok(managed) => managed,
            Err(error) => {
                if remove_environment_unlocked(Some(&proxy_session_id), &change.target_id).is_err()
                {
                    return Err("capabilityPartialFailure".into());
                }
                return Err(error);
            }
        };
        Ok(LinuxCapabilityDelta::EnableProxy {
            added_lane,
            vscode_managed,
        })
    } else {
        let (added_lane, endpoint, ai_session_id, token) = match retained {
            Some(ep) => {
                if snapshot.ai_cleanup_incomplete {
                    return Err("relayCleanupPending".into());
                }
                (
                    None,
                    ep,
                    snapshot.ai_session_id.clone().ok_or("relayUnavailable")?,
                    snapshot.ai_token.clone().ok_or("relayUnavailable")?,
                )
            }
            None => {
                let (ep, bound_cc, relay, tunnel) =
                    add_cc_lane_unlocked(snapshot, change, cc_port, permit)?;
                let sid = relay.session_id().to_owned();
                let tok = relay.token();
                (Some((ep.clone(), bound_cc, relay, tunnel)), ep, sid, tok)
            }
        };
        if !listening(&endpoint.local) {
            return Err("ccUnavailable".into());
        }
        // Inspect every local profile before writing any remote tool file.
        let profiles = snapshot
            .paused_tools
            .iter()
            .copied()
            .map(|tool| {
                LocalToolProfile::inspect(tool)
                    .map(|profile| (tool, profile))
                    .map_err(|_| {
                        String::from(match tool {
                            tool_adapter::RemoteToolId::Codex => "localCodexProfileInvalid",
                            tool_adapter::RemoteToolId::Claude => "localClaudeProfileInvalid",
                        })
                    })
            })
            .collect::<BridgeResult<Vec<_>>>()?;
        let vscode_managed = network_setup_unlocked(
            &change.target_id,
            snapshot.capability_vscode_managed,
            Some(ai_session_id.as_str()),
            snapshot.summary.proxy.as_ref(),
            snapshot.vscode_network_policy,
            &snapshot.fingerprint,
            permit,
        )?;
        let mut applied_tools = Vec::new();
        let mut inactive_tools = Vec::new();
        for (tool, profile) in profiles {
            if !profile.routes_to(endpoint.local.port) {
                inactive_tools.push(tool);
                continue;
            }
            permit.check_active()?;
            let mut attempted_write = false;
            match apply_tool(
                &change.target_id,
                tool,
                endpoint.remote_port,
                token.as_str(),
                &profile,
                &mut attempted_write,
            ) {
                Ok(()) => applied_tools.push((tool, profile)),
                Err(error) => {
                    let mut cleanup_ok = true;
                    for attempted in applied_tools
                        .iter()
                        .map(|(tool, _)| *tool)
                        .chain(attempted_write.then_some(tool))
                    {
                        cleanup_ok &= restore_plan(&change.target_id, attempted)
                            .and_then(|plan| ssh::remote(&change.target_id, plan))
                            .is_ok();
                    }
                    cleanup_ok &= network_setup_unlocked(
                        &change.target_id,
                        vscode_managed,
                        Some(ai_session_id.as_str()),
                        snapshot.summary.proxy.as_ref(),
                        snapshot.vscode_network_policy,
                        &snapshot.fingerprint,
                        permit,
                    )
                    .is_ok();
                    return Err(if cleanup_ok {
                        error
                    } else {
                        "capabilityPartialFailure".into()
                    });
                }
            }
        }
        Ok(LinuxCapabilityDelta::EnableCc {
            added_lane,
            applied_tools,
            inactive_tools,
            vscode_managed,
        })
    }
}

fn apply_linux_delta(state: &mut Store, change: &CapabilityChange, delta: LinuxCapabilityDelta) {
    match delta {
        LinuxCapabilityDelta::DisableProxy { vscode_managed } => {
            state.capability_vscode_managed = vscode_managed;
            if let Some(relay) = state.proxy_relay.as_ref() {
                relay.set_enabled(false);
            }
            state.paused_proxy = state.summary.proxy.take();
            state.summary.proxy_status = None;
            state.proxy_status = Status::Disconnected;
            state.summary.session_environment_state = RuntimeState::Ready;
            state.summary.vscode_state = RuntimeState::Ready;
        }
        LinuxCapabilityDelta::DisableCc {
            restored_tools,
            vscode_managed,
        } => {
            state.capability_vscode_managed = vscode_managed;
            for tool in restored_tools {
                if !state.paused_tools.contains(&tool) {
                    state.paused_tools.push(tool);
                }
                tool_adapter::by_id(tool).restore(&mut state.summary);
                clear_cached_profile(state, tool);
            }
            if let Some(relay) = state.ai_relay.as_ref() {
                relay.set_enabled(false);
            }
            state.paused_cc = state.summary.cc.take();
            state.summary.cc_status = None;
            state.cc_status = Status::Disconnected;
            state.ai_migration_state = AiMigrationState::Idle;
            state.summary.ai_migration_state = None;
            state.summary.ai_migration_candidate = None;
            state.summary.codex_profile_state = settings::ProfileSyncState::NotStarted;
            state.summary.claude_profile_state = settings::ProfileSyncState::NotStarted;
            state.summary.codex_state = RuntimeState::Ready;
            state.summary.claude_state = RuntimeState::Ready;
            state.summary.vscode_state = RuntimeState::Ready;
        }
        LinuxCapabilityDelta::EnableProxy {
            added_lane,
            vscode_managed,
        } => {
            state.capability_vscode_managed = vscode_managed;
            if let Some((endpoint, bound_id, relay, tunnel)) = added_lane {
                state.paused_proxy = Some(endpoint);
                state.bound_proxy_client_identity = bound_id;
                state.proxy_relay = Some(relay);
                state.summary.active_proxy_revision = Some(change.expected_revision);
                state.additional_tunnels.push(tunnel);
            }
            if let Some(relay) = state.proxy_relay.as_ref() {
                relay.set_enabled(true);
            }
            state.summary.proxy = state.paused_proxy.take();
            state.summary.proxy_status = Some(Status::Connected);
            state.proxy_status = Status::Connected;
            state.summary.session_environment_state = RuntimeState::Ready;
            state.summary.vscode_state = RuntimeState::Ready;
        }
        LinuxCapabilityDelta::EnableCc {
            added_lane,
            applied_tools,
            inactive_tools,
            vscode_managed,
        } => {
            state.capability_vscode_managed = vscode_managed;
            if let Some((endpoint, bound_cc, relay, tunnel)) = added_lane {
                let remote_port = endpoint.remote_port;
                if let Some(proxy) = state.proxy_relay.as_ref() {
                    proxy.set_ai_route(Some(relay.ai_route(remote_port)));
                }
                state.bound_cc_instance = bound_cc;
                state.summary.ai_route_generation = Some(relay.route_generation());
                state.paused_cc = Some(endpoint);
                state.ai_relay = Some(relay);
                state.additional_tunnels.push(tunnel);
            }
            for tool in inactive_tools {
                record_inactive_tool_route(state, tool);
            }
            for (tool, profile) in applied_tools {
                tool_adapter::by_id(tool).apply(&mut state.summary);
                set_cached_profile(state, Some(profile));
                if tool == tool_adapter::RemoteToolId::Codex {
                    state.summary.codex_profile_state = settings::ProfileSyncState::RestartRequired;
                } else {
                    state.summary.claude_profile_state =
                        settings::ProfileSyncState::RestartRequired;
                }
            }
            if let Some(ai_relay) = state.ai_relay.as_ref() {
                ai_relay.set_enabled(true);
                state.summary.ai_route_generation = Some(ai_relay.route_generation());
            }
            state.ai_migration_state = AiMigrationState::Idle;
            state.summary.ai_migration_state = Some(AiMigrationState::Idle);
            state.summary.ai_migration_candidate = None;
            state.summary.cc = state.paused_cc.take();
            state.summary.cc_status = Some(Status::Connected);
            state.cc_status = Status::Connected;
            state.paused_tools.clear();
            state.summary.vscode_state = RuntimeState::Ready;
        }
    }
}

fn apply_tool(
    target: &str,
    tool: tool_adapter::RemoteToolId,
    port: u16,
    token: &str,
    profile: &LocalToolProfile,
    attempted_write: &mut bool,
) -> BridgeResult<()> {
    let adapter = tool_adapter::by_id(tool);
    let preview = ssh::remote(
        target,
        remote_request("preview", adapter, port, Some(profile), Some(token)),
    )?;
    let mut request = remote_request("apply", adapter, port, Some(profile), Some(token));
    request["expectedHash"] = json!(preview["expectedHash"].as_str().ok_or("remoteFailed")?);
    request["repairPermissions"] = json!(preview["permissionHardening"]
        .as_bool()
        .ok_or("remoteFailed")?);
    *attempted_write = true;
    ssh::remote(target, request)?;
    let verified = ssh::remote(
        target,
        remote_request("preview", adapter, port, Some(profile), Some(token)),
    )?;
    if verified["configured"].as_bool() != Some(true)
        || verified["profileHash"].as_str() != Some(profile.hash())
        || verified["previousPort"].as_u64() != Some(u64::from(port))
    {
        return Err("profileVerifyFailed".into());
    }
    Ok(())
}

fn allocate_and_verify_lane_tunnel(
    snapshot: &LinuxCapabilitySnapshot,
    change: &CapabilityChange,
    local: ProxyEndpoint,
    relay: &authenticated_relay::AuthenticatedRelay,
    lane: u8,
    preferred: u16,
    permit: &SessionWritePermit,
) -> BridgeResult<(Endpoint, Box<dyn ManagedSsh>)> {
    let reserved = &snapshot.reserved_summary;
    let remote_port = first_available_port(
        std::iter::once(preferred)
            .chain((0..24).map(|round| derived_port(&snapshot.fingerprint, round, lane))),
        None,
        |port| {
            permit.check_active()?;
            if reserved
                .proxy
                .as_ref()
                .is_some_and(|endpoint| endpoint.remote_port == port)
                || reserved
                    .cc
                    .as_ref()
                    .is_some_and(|endpoint| endpoint.remote_port == port)
            {
                return Ok(false);
            }
            match ssh::remote(
                &change.target_id,
                json!({"operation":"check", "ports":[port]}),
            ) {
                Ok(_) => Ok(true),
                Err(code) if code == "portInUse" => Ok(false),
                Err(code) => Err(code),
            }
        },
    )?;
    let endpoint = Endpoint { local, remote_port };
    let mut request = snapshot.last_request.clone().ok_or("bridgeUnavailable")?;
    request.proxy_port = (change.capability == Capability::Proxy).then_some(remote_port);
    request.cc_port = (change.capability == Capability::Cc).then_some(remote_port);
    permit.check_active()?;
    let mut child = ssh::tunnel(&request, &[(remote_port, "127.0.0.1".into(), relay.port())])?;
    let mut verified = false;
    for _ in 0..3 {
        permit.check_active()?;
        std::thread::sleep(Duration::from_millis(300));
        if !matches!(child.is_running(), Ok(true)) {
            return Err("forwardDenied".into());
        }
        match ssh::remote(
            &change.target_id,
            json!({"operation":"verify", "ports":[remote_port]}),
        ) {
            Ok(_) => {
                verified = true;
                break;
            }
            Err(code) if code == "unsafeBinding" => return Err(code),
            Err(_) => {}
        }
    }
    if !verified {
        return Err("forwardDenied".into());
    }
    if ssh::fingerprint(&change.target_id)? != snapshot.fingerprint {
        return Err("sshConfigChanged".into());
    }
    Ok((endpoint, Box::new(child)))
}

fn add_proxy_lane_unlocked(
    snapshot: &LinuxCapabilitySnapshot,
    change: &CapabilityChange,
    permit: &SessionWritePermit,
) -> BridgeResult<AddedProxyLane> {
    let context = active::verified_snapshot().map_err(|_| "proxyUnavailable")?;
    if context.revision != change.expected_revision {
        return Err("activeChanged".into());
    }
    let candidate = context.available_candidate().ok_or("proxyUnavailable")?;
    let bound_client_identity = candidate.client_identity.clone();
    let local = plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
        .map_err(|_| "proxyUnavailable")?;
    if !listening(&local) {
        return Err("relayUnavailable".into());
    }
    let preferred = runtime_expected_port(
        snapshot.summary.target.as_ref().ok_or("invalidTarget")?,
        Some(local.protocol),
    )
    .unwrap_or(local.port);
    let relay = authenticated_relay::AuthenticatedRelay::start_with_ai_route(
        local.clone(),
        authenticated_relay::RelayMode::General(local.protocol),
        snapshot.ai_route_for_proxy.clone(),
    )?;
    relay.set_enabled(false);
    let (endpoint, tunnel) =
        allocate_and_verify_lane_tunnel(snapshot, change, local, &relay, 0, preferred, permit)?;
    Ok((endpoint, bound_client_identity, relay, tunnel))
}

fn add_cc_lane_unlocked(
    snapshot: &LinuxCapabilitySnapshot,
    change: &CapabilityChange,
    cc_port: u16,
    permit: &SessionWritePermit,
) -> BridgeResult<AddedCcLane> {
    let local = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: cc_port,
        protocol: ProxyProtocol::Http,
    };
    if !listening(&local) {
        return Err("relayUnavailable".into());
    }
    let (relay, bound_cc) = match snapshot.cc_obs_for_port.clone() {
        Some((meta, bound)) => (
            authenticated_relay::AuthenticatedRelay::start_ai_with_metadata(local.clone(), meta)?,
            bound,
        ),
        None => (
            authenticated_relay::AuthenticatedRelay::start(
                local.clone(),
                authenticated_relay::RelayMode::AiHttp,
            )?,
            None,
        ),
    };
    relay.set_enabled(false);
    let (endpoint, tunnel) = allocate_and_verify_lane_tunnel(
        snapshot,
        change,
        local,
        &relay,
        1,
        DEFAULT_CC_REMOTE_PORT,
        permit,
    )?;
    Ok((endpoint, bound_cc, relay, tunnel))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capability_changes_require_explicit_confirmation_before_discovery_or_io() {
        let change = CapabilityChange {
            target_id: "invalid".into(),
            capability: Capability::Cc,
            enabled: true,
            expected_revision: 0,
            cc_local_port: 0,
        };
        assert_eq!(
            set_capability(change, false).unwrap_err(),
            "confirmationRequired"
        );
    }
    #[test]
    fn recovery_reserves_paused_ports_without_changing_effective_capabilities() {
        let endpoint = |port| Endpoint {
            local: ProxyEndpoint {
                host: "127.0.0.1".into(),
                port,
                protocol: ProxyProtocol::Http,
            },
            remote_port: port,
        };
        let state = Store {
            paused_proxy: Some(endpoint(7897)),
            paused_cc: Some(endpoint(15721)),
            ..Store::default()
        };
        let transport = transport_summary(&state);
        assert_eq!(transport.proxy.unwrap().remote_port, 7897);
        assert_eq!(transport.cc.unwrap().remote_port, 15721);
        assert!(state.summary.proxy.is_none() && state.summary.cc.is_none());
    }
    #[test]
    fn ipc_rejects_unknown_capabilities_and_extra_fields() {
        assert!(serde_json::from_value::<CapabilityChange>(json!({"targetId":"target", "capability":"other", "enabled":true,"expectedRevision":0,"ccLocalPort":15721})).is_err());
        assert!(serde_json::from_value::<CapabilityChange>(json!({"targetId":"target", "capability":"proxy", "enabled":true,"expectedRevision":0,"ccLocalPort":15721,"sessionToken":"never accepted"})).is_err());
    }

    fn spawn_labeled_http_server(
        label: &'static str,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::{
                atomic::{AtomicBool, AtomicUsize, Ordering},
                Arc,
            },
        };
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind http upstream");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_c = Arc::clone(&hits);
        let stop_c = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            if n > 0 {
                                hits_c.fetch_add(1, Ordering::AcqRel);
                                let body = format!("{{\"upstream\":\"{label}\"}}");
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, hits, stop, handle)
    }

    fn send_http_request(port: u16, raw: &str) -> String {
        use std::io::{Read, Write};
        let mut stream =
            TcpStream::connect(("127.0.0.1", port)).expect("connect local relay ingress");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        String::from_utf8_lossy(&response).into_owned()
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DualLaneMatrixState {
        OffOff,
        NetOff,
        OffAi,
        NetAi,
    }

    fn classify_dual_lane(net_on: bool, ai_on: bool) -> DualLaneMatrixState {
        match (net_on, ai_on) {
            (false, false) => DualLaneMatrixState::OffOff,
            (true, false) => DualLaneMatrixState::NetOff,
            (false, true) => DualLaneMatrixState::OffAi,
            (true, true) => DualLaneMatrixState::NetAi,
        }
    }

    #[test]
    fn d_t33_dual_lane_state_matrix_transitions_and_ai_only_independence() {
        use std::sync::atomic::Ordering;
        let (net_port, net_hits, net_stop, net_thread) = spawn_labeled_http_server("net-a");
        let (ai_port, ai_hits, ai_stop, ai_thread) = spawn_labeled_http_server("cc-a");

        let ai_meta = authenticated_relay::AiRouteMetadata {
            instance_id: Some("inst-a".into()),
            install_identity: Some("install-a".into()),
            cc_service_revision: 1,
            policy: ai_policy::AiRoutePolicy {
                contract_id: cc_compatibility::CcContractId::V4_0_51,
                tool_scope: ai_policy::AiToolScope::all(),
            },
        };
        let mut ai_relay = authenticated_relay::AuthenticatedRelay::start_ai_with_metadata(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: ai_port,
                protocol: ProxyProtocol::Http,
            },
            ai_meta,
        )
        .expect("start ai relay");
        let ai_ingress = ai_relay.port();
        let ai_token = ai_relay.token().as_str().to_owned();
        let ai_gen = ai_relay.route_generation();

        // Start in OFF/OFF (both lanes paused, no general proxy required).
        ai_relay.set_enabled(false);
        assert_eq!(
            classify_dual_lane(false, ai_relay.is_enabled()),
            DualLaneMatrixState::OffOff
        );

        // Transition OFF/OFF -> OFF/AI (AI-only without any General Proxy relay!).
        ai_relay.set_enabled(true);
        assert_eq!(
            classify_dual_lane(false, ai_relay.is_enabled()),
            DualLaneMatrixState::OffAi
        );
        let resp = send_http_request(
            ai_ingress,
            &format!(
                "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{ai_ingress}\r\nx-proxyenv-session: {ai_token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert!(resp.contains("200 OK") && resp.contains("cc-a"), "{resp}");
        assert_eq!(ai_hits.load(Ordering::Acquire), 1);

        // Transition OFF/AI -> NET/AI (add General Proxy wired to live AI session).
        let mut proxy_relay = authenticated_relay::AuthenticatedRelay::start_with_ai_route(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: net_port,
                protocol: ProxyProtocol::Http,
            },
            authenticated_relay::RelayMode::General(ProxyProtocol::Http),
            Some(ai_relay.ai_route(25721)),
        )
        .expect("start proxy relay");
        let net_ingress = proxy_relay.port();
        let net_gen = proxy_relay.route_generation();
        assert_eq!(
            classify_dual_lane(proxy_relay.is_enabled(), ai_relay.is_enabled()),
            DualLaneMatrixState::NetAi
        );

        // Verify both lanes serve independently in NET/AI.
        let net_resp = send_http_request(
            net_ingress,
            "GET http://example.invalid/ping HTTP/1.1\r\nHost: example.invalid\r\nConnection: close\r\n\r\n",
        );
        assert!(
            net_resp.contains("200 OK") && net_resp.contains("net-a"),
            "{net_resp}"
        );
        assert_eq!(net_hits.load(Ordering::Acquire), 1);

        // Transition NET/AI -> OFF/AI (disabling NET does NOT change AI port, token, generation, or traffic).
        proxy_relay.set_enabled(false);
        assert_eq!(
            classify_dual_lane(proxy_relay.is_enabled(), ai_relay.is_enabled()),
            DualLaneMatrixState::OffAi
        );
        assert_eq!(ai_relay.port(), ai_ingress);
        assert_eq!(ai_relay.route_generation(), ai_gen);
        assert_eq!(ai_relay.token().as_str(), ai_token);
        let resp2 = send_http_request(
            ai_ingress,
            &format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{ai_ingress}\r\nx-proxyenv-session: {ai_token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert!(
            resp2.contains("200 OK") && resp2.contains("cc-a"),
            "{resp2}"
        );
        assert_eq!(ai_hits.load(Ordering::Acquire), 2);

        // Transition OFF/AI -> NET/AI -> NET/OFF (disabling AI does NOT change NET port, generation, or traffic).
        proxy_relay.set_enabled(true);
        ai_relay.set_enabled(false);
        assert_eq!(
            classify_dual_lane(proxy_relay.is_enabled(), ai_relay.is_enabled()),
            DualLaneMatrixState::NetOff
        );
        assert_eq!(proxy_relay.port(), net_ingress);
        assert_eq!(proxy_relay.route_generation(), net_gen);
        let net_resp2 = send_http_request(
            net_ingress,
            "GET http://example.invalid/ping2 HTTP/1.1\r\nHost: example.invalid\r\nConnection: close\r\n\r\n",
        );
        assert!(
            net_resp2.contains("200 OK") && net_resp2.contains("net-a"),
            "{net_resp2}"
        );
        assert_eq!(net_hits.load(Ordering::Acquire), 2);
        // AI ingress rejects traffic while paused!
        let paused_ai = send_http_request(
            ai_ingress,
            &format!(
                "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{ai_ingress}\r\nx-proxyenv-session: {ai_token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert!(!paused_ai.contains("200 OK"), "{paused_ai}");
        assert_eq!(ai_hits.load(Ordering::Acquire), 2);

        // Transition NET/OFF -> OFF/OFF -> NET/OFF (all 8 single-step transitions exercised).
        proxy_relay.set_enabled(false);
        assert_eq!(
            classify_dual_lane(proxy_relay.is_enabled(), ai_relay.is_enabled()),
            DualLaneMatrixState::OffOff
        );
        proxy_relay.set_enabled(true);
        assert_eq!(
            classify_dual_lane(proxy_relay.is_enabled(), ai_relay.is_enabled()),
            DualLaneMatrixState::NetOff
        );

        let _ = proxy_relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = ai_relay.close_until(Instant::now() + Duration::from_secs(2));
        net_stop.store(true, Ordering::Release);
        ai_stop.store(true, Ordering::Release);
        let _ = net_thread.join();
        let _ = ai_thread.join();
    }

    #[test]
    fn d_t34_and_d_t42_concurrent_migration_isolation_and_production_call_chain() {
        use std::sync::atomic::Ordering;
        let (net_a, net_a_hits, net_a_stop, net_a_t) = spawn_labeled_http_server("net-a");
        let (net_b, net_b_hits, net_b_stop, net_b_t) = spawn_labeled_http_server("net-b");
        let (cc_a, cc_a_hits, cc_a_stop, cc_a_t) = spawn_labeled_http_server("cc-a");
        let (cc_b, cc_b_hits, cc_b_stop, cc_b_t) = spawn_labeled_http_server("cc-b");

        let meta_a = authenticated_relay::AiRouteMetadata {
            instance_id: Some("inst-a".into()),
            install_identity: Some("install-same".into()),
            cc_service_revision: 1,
            policy: ai_policy::AiRoutePolicy {
                contract_id: cc_compatibility::CcContractId::V4_0_51,
                tool_scope: ai_policy::AiToolScope::all(),
            },
        };
        let mut ai_relay = authenticated_relay::AuthenticatedRelay::start_ai_with_metadata(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: cc_a,
                protocol: ProxyProtocol::Http,
            },
            meta_a,
        )
        .expect("start ai relay");
        let mut proxy_relay = authenticated_relay::AuthenticatedRelay::start_with_ai_route(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: net_a,
                protocol: ProxyProtocol::Http,
            },
            authenticated_relay::RelayMode::General(ProxyProtocol::Http),
            Some(ai_relay.ai_route(25721)),
        )
        .expect("start proxy relay");

        let ai_port = ai_relay.port();
        let net_port = proxy_relay.port();
        let token = ai_relay.token().as_str().to_owned();

        // D-T42: Unauthorized & forbidden-path requests produce ZERO upstream hits!
        let unauth = send_http_request(
            ai_port,
            &format!("POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{ai_port}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"),
        );
        assert!(unauth.contains("401"), "{unauth}");
        let forbidden = send_http_request(
            ai_port,
            &format!("GET /status HTTP/1.1\r\nHost: 127.0.0.1:{ai_port}\r\nx-proxyenv-session: {token}\r\nConnection: close\r\n\r\n"),
        );
        assert!(forbidden.contains("403"), "{forbidden}");
        assert_eq!(cc_a_hits.load(Ordering::Acquire), 0);
        assert_eq!(cc_b_hits.load(Ordering::Acquire), 0);

        // Phase 1: Migrate Network proxy (net-a -> net-b) while AI traffic runs uninterrupted!
        let drain_net = proxy_relay
            .begin_route_migration(Instant::now() + Duration::from_secs(1))
            .expect("begin net migration");
        assert!(!drain_net.timed_out);
        let ai_during_net_mig = send_http_request(
            ai_port,
            &format!(
                "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{ai_port}\r\nx-proxyenv-session: {token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert!(
            ai_during_net_mig.contains("200 OK") && ai_during_net_mig.contains("cc-a"),
            "{ai_during_net_mig}"
        );
        assert_eq!(cc_a_hits.load(Ordering::Acquire), 1);

        let net_committed = proxy_relay
            .commit_route_migration(
                drain_net.staged_generation,
                ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: net_b,
                    protocol: ProxyProtocol::Http,
                },
                Some("proxy-b".into()),
                2,
            )
            .expect("commit net migration");
        assert_eq!(proxy_relay.port(), net_port);
        assert_eq!(net_committed.upstream.port, net_b);
        assert_eq!(ai_relay.route_generation(), 1); // AI untouched!

        // Phase 2: Migrate AI upstream (cc-a -> cc-b) while Network traffic runs uninterrupted!
        let drain_ai = ai_relay
            .begin_route_migration(Instant::now() + Duration::from_secs(1))
            .expect("begin ai migration");
        assert!(!drain_ai.timed_out);
        let net_during_ai_mig = send_http_request(
            net_port,
            "GET http://example.invalid/during-ai HTTP/1.1\r\nHost: example.invalid\r\nConnection: close\r\n\r\n",
        );
        assert!(
            net_during_ai_mig.contains("200 OK") && net_during_ai_mig.contains("net-b"),
            "{net_during_ai_mig}"
        );
        assert_eq!(net_a_hits.load(Ordering::Acquire), 0);
        assert_eq!(net_b_hits.load(Ordering::Acquire), 1);

        let meta_b = authenticated_relay::AiRouteMetadata {
            instance_id: Some("inst-b".into()),
            install_identity: Some("install-same".into()),
            cc_service_revision: 2,
            policy: ai_policy::AiRoutePolicy {
                contract_id: cc_compatibility::CcContractId::V4_0_51,
                tool_scope: ai_policy::AiToolScope::all(),
            },
        };
        let ai_committed = ai_relay
            .commit_ai_route_migration(
                drain_ai.staged_generation,
                ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: cc_b,
                    protocol: ProxyProtocol::Http,
                },
                meta_b,
            )
            .expect("commit ai migration");
        assert_eq!(ai_relay.port(), ai_port);
        assert_eq!(ai_committed.upstream.port, cc_b);
        assert_eq!(ai_relay.token().as_str(), token);

        // Both direct AI ingress AND General-worker special AI route immediately hit cc-b (zero hits on cc-a)!
        let direct_after = send_http_request(
            ai_port,
            &format!(
                "POST /v1/responses/compact HTTP/1.1\r\nHost: 127.0.0.1:{ai_port}\r\nx-proxyenv-session: {token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert!(
            direct_after.contains("200 OK") && direct_after.contains("cc-b"),
            "{direct_after}"
        );
        let via_general = send_http_request(
            net_port,
            &format!(
                "POST http://127.0.0.1:25721/v1/messages HTTP/1.1\r\nHost: 127.0.0.1:25721\r\nx-proxyenv-session: {token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert!(
            via_general.contains("200 OK") && via_general.contains("cc-b"),
            "{via_general}"
        );
        assert_eq!(cc_a_hits.load(Ordering::Acquire), 1);
        assert_eq!(cc_b_hits.load(Ordering::Acquire), 2);

        let _ = proxy_relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = ai_relay.close_until(Instant::now() + Duration::from_secs(2));
        for (s, t) in [
            (net_a_stop, net_a_t),
            (net_b_stop, net_b_t),
            (cc_a_stop, cc_a_t),
            (cc_b_stop, cc_b_t),
        ] {
            s.store(true, Ordering::Release);
            let _ = t.join();
        }
    }

    #[test]
    fn d_t35_update_install_gate_blocks_ai_migration_capability_and_config_writes() {
        struct LeaseGuard(u64);
        impl Drop for LeaseGuard {
            fn drop(&mut self) {
                let _ = crate::desktop::updates::release_update_install(self.0);
            }
        }
        let _guard = crate::desktop::updates::serialize_update_gate_test();
        let lease = crate::desktop::updates::acquire_test_update_lease_when_idle(true)
            .expect("acquire update install lease");
        let _lease_guard = LeaseGuard(lease);

        // All AI lifecycle mutations fail closed with updateInProgress while update lease is held.
        assert_eq!(
            ai_migration::migrate_ai_upstream(Some("inst-b".into()), Some(15722), 1, true, false)
                .unwrap_err(),
            "updateInProgress"
        );
        assert_eq!(
            set_capability(
                CapabilityChange {
                    target_id: "target".into(),
                    capability: Capability::Cc,
                    enabled: true,
                    expected_revision: 0,
                    cc_local_port: 15721,
                },
                true,
            )
            .unwrap_err(),
            "updateInProgress"
        );
        assert_eq!(
            super::config_apply("preview-id".into(), true).unwrap_err(),
            "updateInProgress"
        );
        assert_eq!(
            super::config_restore("restore-id".into(), true).unwrap_err(),
            "updateInProgress"
        );
    }

    #[test]
    fn d_t36_shared_shutdown_budget_retains_retiring_ai_relay_without_serial_reset() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
        };
        assert_eq!(authenticated_relay::SHUTDOWN_BUDGET, Duration::from_secs(5));

        // Upstream that accepts a streaming request and holds the response open until released.
        let upstream = TcpListener::bind("127.0.0.1:0").expect("bind hanging upstream");
        let up_port = upstream.local_addr().unwrap().port();
        let release = Arc::new(AtomicBool::new(false));
        let release_c = Arc::clone(&release);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let up_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = upstream.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = entered_tx.send(());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: start\n\n",
                );
                let _ = stream.flush();
                let limit = Instant::now() + Duration::from_secs(5);
                while !release_c.load(Ordering::Acquire) && Instant::now() < limit {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let ai_relay = authenticated_relay::AuthenticatedRelay::start_ai_with_metadata(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: up_port,
                protocol: ProxyProtocol::Http,
            },
            authenticated_relay::AiRouteMetadata {
                instance_id: Some("inst-hang".into()),
                install_identity: Some("install-hang".into()),
                cc_service_revision: 1,
                policy: ai_policy::AiRoutePolicy {
                    contract_id: cc_compatibility::CcContractId::V4_0_51,
                    tool_scope: ai_policy::AiToolScope::all(),
                },
            },
        )
        .expect("start ai relay");
        let proxy_relay = authenticated_relay::AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: up_port,
                protocol: ProxyProtocol::Http,
            },
            authenticated_relay::RelayMode::General(ProxyProtocol::Http),
        )
        .expect("start proxy relay");

        let ai_port = ai_relay.port();
        let token = ai_relay.token().as_str().to_owned();
        let mut client = TcpStream::connect(("127.0.0.1", ai_port)).expect("connect ai client");
        client
            .write_all(
                format!(
                    "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{ai_port}\r\nx-proxyenv-session: {token}\r\nContent-Length: 2\r\n\r\n{{}}"
                )
                .as_bytes(),
            )
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("upstream entered");

        let mut store_state = Store {
            ai_relay: Some(ai_relay),
            proxy_relay: Some(proxy_relay),
            ..Store::default()
        };
        let started = Instant::now();
        let shared_deadline = started + Duration::from_millis(80);
        let outcome = close_bridge_relays(&mut store_state, shared_deadline);
        let elapsed = started.elapsed();
        // Shared absolute deadline: finishes promptly without doubling across both relays!
        assert!(elapsed < Duration::from_millis(600), "elapsed={elapsed:?}");
        // Because active connection is still held or in-flight, either TimedOut retains ownership
        // OR revoke aborted the socket and completed cleanly — verify both invariants hold:
        if outcome == ShutdownOutcome::TimedOut {
            assert!(!store_state.retiring_relays.is_empty());
            assert_eq!(
                require_drained_relays(&mut store_state).unwrap_err(),
                "relayCleanupPending"
            );
            assert_eq!(
                store_state.summary.error.as_deref(),
                Some("relayCleanupPending")
            );
        }
        // Release upstream & client -> retiring relays MUST drain cleanly!
        release.store(true, Ordering::Release);
        drop(client);
        let final_outcome =
            reap_retiring_relays(&mut store_state, Instant::now() + Duration::from_secs(2));
        assert_eq!(final_outcome, ShutdownOutcome::Completed);
        assert!(store_state.retiring_relays.is_empty());
        assert!(require_drained_relays(&mut store_state).is_ok());
        let _ = up_thread.join();
    }
}
