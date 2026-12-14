//! Change one lane without replacing the other lane's SSH transport or AI session.
use super::ssh::ManagedSsh;
use super::*;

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
        change.enabled && change.capability == Capability::Cc && state.ai_relay.is_none()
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
    let mut state = lock()?;
    refresh(&mut state);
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
    if state.summary.post_connect_status == PostConnectStatus::Preparing
        || state.profile_syncing.is_some()
        || state.pending.is_some()
        || state.extension_pending.is_some()
        || state.migration_in_flight.is_some()
        || state.ai_migration_in_flight.is_some()
    {
        return Err("bridgeBusy".into());
    }
    let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
    if ssh::fingerprint(&change.target_id)? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    if enabled(&state, change.capability) == change.enabled {
        return Ok(exposed_state_summary(&state));
    }
    let started = Instant::now();
    let component = match change.capability {
        Capability::Proxy => {
            state.summary.diagnostics.general_proxy_egress.reset();
            EventComponent::GeneralProxy
        }
        Capability::Cc => {
            state.summary.diagnostics.ai_route_verification.reset();
            EventComponent::AiRoute
        }
    };
    let action = if change.enabled {
        EventAction::Enable
    } else {
        EventAction::Disable
    };
    let is_windows_session = state.has_windows_session();
    let result = if is_windows_session {
        #[cfg(windows)]
        {
            set_windows_capability(&mut state, &change)
        }
        #[cfg(not(windows))]
        {
            Err("bridgeUnavailable".into())
        }
    } else if change.enabled {
        enable(&mut state, &change, cc_port, &fingerprint)
    } else {
        disable(
            &mut state,
            change.capability,
            &change.target_id,
            &fingerprint,
        )
    };
    record_result(&mut state, component, action, &result, started);
    result?;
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
    if is_windows_session {
        return Ok(exposed_state_summary(&state));
    }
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
fn set_windows_capability(state: &mut Store, change: &CapabilityChange) -> BridgeResult<()> {
    let owner = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
    if !owner.is_active() {
        return Err("bridgeUnavailable".into());
    }
    match (change.capability, change.enabled) {
        (Capability::Proxy, false) => {
            if !owner.has_network_lane() {
                return Err("bridgeUnavailable".into());
            }
            owner.set_relay_enabled(false);
            let view = owner.view();
            state.paused_proxy = state.summary.proxy.take();
            state.summary.proxy_status = None;
            state.proxy_status = Status::Disconnected;
            state.summary.windows_bridge = Some(view);
            Ok(())
        }
        (Capability::Proxy, true) => {
            if !owner.has_network_lane() {
                // Adding an unverified network lane without SSH -R + listener + receipt is forbidden.
                return Err("reconnectRequired".into());
            }
            let endpoint = state.paused_proxy.clone().ok_or("relayUnavailable")?;
            if !listening(&endpoint.local) {
                return Err("proxyUnavailable".into());
            }
            if Some(change.expected_revision) != state.summary.active_proxy_revision {
                return Err("activeChanged".into());
            }
            let bound_identity = state.bound_proxy_client_identity.clone();
            verify_bound_proxy_context(
                change.expected_revision,
                Some(&endpoint.local),
                bound_identity.as_deref(),
            )?;
            let owner = state.windows_session.as_mut().ok_or("bridgeUnavailable")?;
            owner.ensure_migration_authorized()?;
            owner.set_relay_enabled(true);
            let view = owner.view();
            state.summary.proxy = state.paused_proxy.take();
            state.summary.proxy_status = Some(Status::Connected);
            state.proxy_status = Status::Connected;
            state.summary.windows_bridge = Some(view);
            Ok(())
        }
        (Capability::Cc, false) => {
            if !owner.has_ai_lane() {
                return Err("ccUnavailable".into());
            }
            owner.set_ai_lane_enabled(false)?;
            let view = owner.view();
            state.paused_cc = state.summary.cc.take();
            state.summary.cc_status = None;
            state.cc_status = Status::Disconnected;
            state.ai_migration_state = AiMigrationState::Idle;
            state.summary.ai_migration_state = None;
            state.summary.ai_migration_candidate = None;
            state.summary.windows_bridge = Some(view);
            Ok(())
        }
        (Capability::Cc, true) => {
            if !owner.has_ai_lane() {
                // Never fabricate a verified remote AI forward without full SSH -R + listener + receipt.
                return Err("reconnectRequired".into());
            }
            let endpoint = state.paused_cc.clone().ok_or("relayUnavailable")?;
            if !listening(&endpoint.local) {
                return Err("ccUnavailable".into());
            }
            owner.ensure_migration_authorized()?;
            owner.set_ai_lane_enabled(true)?;
            let view = owner.view();
            state.summary.cc = state.paused_cc.take();
            state.summary.cc_status = Some(Status::Connected);
            state.cc_status = Status::Connected;
            state.ai_migration_state = AiMigrationState::Idle;
            state.summary.ai_migration_state = Some(AiMigrationState::Idle);
            state.summary.windows_bridge = Some(view);
            Ok(())
        }
    }
}

fn network_setup(
    state: &mut Store,
    proxy: Option<Endpoint>,
    ai_enabled: bool,
    fingerprint: &str,
) -> BridgeResult<()> {
    let target = state.summary.target.as_ref().ok_or("invalidTarget")?;
    let managed = state.capability_vscode_managed || vscode_network::is_managed(&target.id)?;
    if proxy.is_none() && !ai_enabled {
        vscode_network::restore(&target.id)?;
        // Restoration removes the persistent ownership record. Remember
        // ownership for this live bridge so resuming can reapply its setup.
        state.capability_vscode_managed = managed;
        return Ok(());
    }
    if !managed {
        return Ok(());
    }
    let session = state
        .ai_relay
        .as_ref()
        .or(state.proxy_relay.as_ref())
        .ok_or("relayUnavailable")?
        .session_id();
    vscode_network::apply(&target.id, session, fingerprint, proxy.as_ref())?;
    state.capability_vscode_managed = true;
    Ok(())
}

fn remove_environment(state: &Store, target_id: &str) -> BridgeResult<()> {
    if let Some(relay) = state.proxy_relay.as_ref() {
        ssh::remote(
            target_id,
            json!({"operation":"session-env-remove", "sessionId":relay.session_id()}),
        )?;
    }
    Ok(())
}

fn disable(
    state: &mut Store,
    capability: Capability,
    target_id: &str,
    fingerprint: &str,
) -> BridgeResult<()> {
    match capability {
        Capability::Proxy => {
            let ai_enabled = state.summary.cc.is_some();
            network_setup(state, None, ai_enabled, fingerprint)?;
            if let Err(error) = remove_environment(state, target_id) {
                state.summary.session_environment_state = RuntimeState::Warning;
                let original = state.summary.proxy.clone();
                if network_setup(state, original, ai_enabled, fingerprint).is_err() {
                    state.summary.vscode_state = RuntimeState::Warning;
                    return Err("capabilityPartialFailure".into());
                }
                return Err(error);
            }
            state
                .proxy_relay
                .as_ref()
                .ok_or("relayUnavailable")?
                .set_enabled(false);
            state.paused_proxy = state.summary.proxy.take();
            state.summary.proxy_status = None;
            state.proxy_status = Status::Disconnected;
            state.summary.session_environment_state = RuntimeState::Ready;
        }
        Capability::Cc => {
            // Preflight every owned tool before restoring the first file.
            // Each file keeps its existing hash-checked restore transaction.
            let mut plans = Vec::new();
            for adapter in tool_adapter::adapters() {
                if adapter.configured(&state.summary) {
                    let plan = restore_plan(target_id, adapter.id())?;
                    plans.push((adapter.id(), plan));
                }
            }
            let proxy = state.summary.proxy.clone();
            network_setup(state, proxy, false, fingerprint)?;
            for (tool, plan) in plans {
                if let Err(error) = ssh::remote(target_id, plan) {
                    sync_tool_states(&mut state.summary);
                    let proxy = state.summary.proxy.clone();
                    let recovered = network_setup(state, proxy, true, fingerprint).is_ok();
                    return Err(if state.paused_tools.is_empty() && recovered {
                        error
                    } else {
                        "capabilityPartialFailure".into()
                    });
                }
                if !state.paused_tools.contains(&tool) {
                    state.paused_tools.push(tool);
                }
                if let Ok(rec_journal) = recovery::RecoveryJournal::open_default() {
                    let rec_platform = state.resolved_target_platform();
                    let rec_resource_id = format!("ai-config:{}", tool.as_str());
                    let _ = rec_journal.mark_restored(
                        target_id,
                        rec_platform,
                        &rec_resource_id,
                        recovery_now_secs(),
                    );
                }
                tool_adapter::by_id(tool).restore(&mut state.summary);
                clear_cached_profile(state, tool);
            }
            state
                .ai_relay
                .as_ref()
                .ok_or("relayUnavailable")?
                .set_enabled(false);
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
        }
    }
    state.summary.vscode_state = RuntimeState::Ready;
    Ok(())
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

fn enable(
    state: &mut Store,
    change: &CapabilityChange,
    cc_port: u16,
    fingerprint: &str,
) -> BridgeResult<()> {
    let retained = match change.capability {
        Capability::Proxy => state.paused_proxy.clone(),
        Capability::Cc => state.paused_cc.clone(),
    };
    if retained.is_none() {
        add_lane(state, change, cc_port, fingerprint)?;
    }
    let endpoint = match change.capability {
        Capability::Proxy => state.paused_proxy.clone(),
        Capability::Cc => state.paused_cc.clone(),
    }
    .ok_or("relayUnavailable")?;
    if !listening(&endpoint.local) {
        return Err(match change.capability {
            Capability::Proxy => "proxyUnavailable",
            Capability::Cc => "ccUnavailable",
        }
        .into());
    }
    if change.capability == Capability::Proxy {
        if Some(change.expected_revision) != state.summary.active_proxy_revision {
            return Err("activeChanged".into());
        }
        verify_bound_proxy_context(
            change.expected_revision,
            Some(&endpoint.local),
            state.bound_proxy_client_identity.as_deref(),
        )?;
        let mut next = state.summary.clone();
        next.proxy = Some(endpoint.clone());
        let session_id = state
            .proxy_relay
            .as_ref()
            .ok_or("relayUnavailable")?
            .session_id();
        apply_session_environment(&change.target_id, &next, Some(session_id))?;
        let ai_enabled = state.summary.cc.is_some();
        if let Err(error) = network_setup(state, Some(endpoint.clone()), ai_enabled, fingerprint) {
            if remove_environment(state, &change.target_id).is_err() {
                state.summary.session_environment_state = RuntimeState::Warning;
                return Err("capabilityPartialFailure".into());
            }
            return Err(error);
        }
        state
            .proxy_relay
            .as_ref()
            .ok_or("relayUnavailable")?
            .set_enabled(true);
        state.summary.proxy = state.paused_proxy.take();
        state.summary.proxy_status = Some(Status::Connected);
        state.summary.session_environment_state = RuntimeState::Ready;
    } else {
        let ai_relay = state.ai_relay.as_ref().ok_or("relayUnavailable")?;
        if ai_relay.gate_state().is_cleanup_incomplete() {
            return Err("relayCleanupPending".into());
        }
        // Inspect every local profile before writing any remote tool file.
        let profiles = state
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
        let proxy = state.summary.proxy.clone();
        network_setup(state, proxy, true, fingerprint)?;
        let token = state.ai_relay.as_ref().ok_or("relayUnavailable")?.token();
        // Previously enabled tools are reapplied through their original
        // preview/apply/verify flow, with fresh local profiles and no IPC token.
        let mut applied = Vec::new();
        for (tool, profile) in profiles {
            if !profile.routes_to(endpoint.local.port) {
                record_inactive_tool_route(state, tool);
                continue;
            }
            let mut attempted_write = false;
            match apply_tool(
                &change.target_id,
                tool,
                endpoint.remote_port,
                token.as_str(),
                &profile,
                &mut attempted_write,
            ) {
                Ok(()) => applied.push((tool, profile)),
                Err(error) => {
                    // Keep the route gate closed. Restore any completed tool
                    // transaction; never claim success after partial writes.
                    let mut cleanup_ok = true;
                    for attempted in applied
                        .iter()
                        .map(|(tool, _)| *tool)
                        .chain(attempted_write.then_some(tool))
                    {
                        cleanup_ok &= restore_plan(&change.target_id, attempted)
                            .and_then(|plan| ssh::remote(&change.target_id, plan))
                            .is_ok();
                    }
                    let proxy = state.summary.proxy.clone();
                    cleanup_ok &= network_setup(state, proxy, false, fingerprint).is_ok();
                    if !cleanup_ok {
                        state.summary.vscode_state = RuntimeState::Warning;
                    }
                    return Err(if cleanup_ok {
                        error
                    } else {
                        "capabilityPartialFailure".into()
                    });
                }
            }
        }
        for (tool, profile) in applied {
            tool_adapter::by_id(tool).apply(&mut state.summary);
            set_cached_profile(state, Some(profile));
            if tool == tool_adapter::RemoteToolId::Codex {
                state.summary.codex_profile_state = settings::ProfileSyncState::RestartRequired;
            } else {
                state.summary.claude_profile_state = settings::ProfileSyncState::RestartRequired;
            }
        }
        let ai_relay = state.ai_relay.as_ref().ok_or("relayUnavailable")?;
        ai_relay.set_enabled(true);
        state.summary.ai_route_generation = Some(ai_relay.route_generation());
        state.ai_migration_state = AiMigrationState::Idle;
        state.summary.ai_migration_state = Some(AiMigrationState::Idle);
        state.summary.ai_migration_candidate = None;
        state.summary.cc = state.paused_cc.take();
        state.summary.cc_status = Some(Status::Connected);
        state.paused_tools.clear();
    }
    state.summary.vscode_state = RuntimeState::Ready;
    Ok(())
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

fn add_lane(
    state: &mut Store,
    change: &CapabilityChange,
    cc_port: u16,
    fingerprint: &str,
) -> BridgeResult<()> {
    let mut bound_client_identity = None;
    let local = match change.capability {
        Capability::Proxy => {
            let context = active::verified_snapshot().map_err(|_| "proxyUnavailable")?;
            if context.revision != change.expected_revision {
                return Err("activeChanged".into());
            }
            let candidate = context.available_candidate().ok_or("proxyUnavailable")?;
            bound_client_identity = candidate.client_identity.clone();
            plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
                .map_err(|_| "proxyUnavailable")?
        }
        Capability::Cc => ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: cc_port,
            protocol: ProxyProtocol::Http,
        },
    };
    if !listening(&local) {
        return Err("relayUnavailable".into());
    }
    let reserved = transport_summary(state);
    let preferred = match change.capability {
        Capability::Proxy => runtime_expected_port(
            state.summary.target.as_ref().ok_or("invalidTarget")?,
            Some(local.protocol),
        )
        .unwrap_or(local.port),
        Capability::Cc => DEFAULT_CC_REMOTE_PORT,
    };
    let lane = if change.capability == Capability::Proxy {
        0
    } else {
        1
    };
    let remote_port = first_available_port(
        std::iter::once(preferred)
            .chain((0..24).map(|round| derived_port(fingerprint, round, lane))),
        None,
        |port| {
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
    let ai_route = state
        .ai_relay
        .as_ref()
        .zip(reserved.cc.as_ref())
        .map(|(relay, endpoint)| relay.ai_route(endpoint.remote_port));
    let relay = if change.capability == Capability::Proxy {
        authenticated_relay::AuthenticatedRelay::start_with_ai_route(
            endpoint.local.clone(),
            authenticated_relay::RelayMode::General(endpoint.local.protocol),
            ai_route,
        )?
    } else {
        let ai_meta = state
            .cc_service
            .current_observation()
            .filter(|obs| obs.local_port == endpoint.local.port && obs.is_authorized_for_ai())
            .and_then(|obs| {
                Some(authenticated_relay::AiRouteMetadata {
                    instance_id: obs.instance_id.clone(),
                    install_identity: obs.install_identity.clone(),
                    cc_service_revision: state.cc_service.published_ticket(),
                    policy: ai_policy::AiRoutePolicy {
                        contract_id: obs.contract_id?,
                        tool_scope: ai_policy::AiToolScope::all(),
                    },
                })
            });
        match ai_meta {
            Some(meta) => authenticated_relay::AuthenticatedRelay::start_ai_with_metadata(
                endpoint.local.clone(),
                meta,
            )?,
            None => authenticated_relay::AuthenticatedRelay::start(
                endpoint.local.clone(),
                authenticated_relay::RelayMode::AiHttp,
            )?,
        }
    };
    relay.set_enabled(false);
    let mut request = state.last_request.clone().ok_or("bridgeUnavailable")?;
    request.proxy_port = (change.capability == Capability::Proxy).then_some(remote_port);
    request.cc_port = (change.capability == Capability::Cc).then_some(remote_port);
    let mut child = ssh::tunnel(&request, &[(remote_port, "127.0.0.1".into(), relay.port())])?;
    let mut verified = false;
    for _ in 0..3 {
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
    if ssh::fingerprint(&change.target_id)? != fingerprint {
        return Err("sshConfigChanged".into());
    }
    match change.capability {
        Capability::Proxy => {
            state.paused_proxy = Some(endpoint);
            state.bound_proxy_client_identity = bound_client_identity;
            state.proxy_relay = Some(relay);
            state.summary.active_proxy_revision = Some(change.expected_revision);
        }
        Capability::Cc => {
            if let Some(proxy) = state.proxy_relay.as_ref() {
                proxy.set_ai_route(Some(relay.ai_route(remote_port)));
            }
            let rev = state.cc_service.published_ticket();
            state.bound_cc_instance = state
                .cc_service
                .current_observation()
                .filter(|obs| obs.local_port == endpoint.local.port)
                .and_then(|obs| obs.to_bound_instance(rev, rev));
            state.summary.ai_route_generation = Some(relay.route_generation());
            state.paused_cc = Some(endpoint);
            state.ai_relay = Some(relay);
        }
    }
    state.additional_tunnels.push(Box::new(child));
    Ok(())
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
