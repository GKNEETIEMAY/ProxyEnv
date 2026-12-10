struct DiscoveryTransport;
impl super::ssh::ManagedSsh for DiscoveryTransport {
    fn is_running(&mut self) -> super::BridgeResult<bool> {
        Ok(true)
    }
}

#[test]
fn profile_sync_current_receipts_update_only_the_owning_tool_once() {
    use super::settings::ProfileSyncState::{Conflict, NotStarted, Synced};
    use super::tool_adapter::RemoteToolId::{Claude, Codex};
    use super::{ProfileSyncTask, Store};

    let mut state = Store::default();
    let codex = ProfileSyncTask::claim(&mut state, Codex).unwrap();
    assert!(ProfileSyncTask::claim(&mut state, Claude).is_none());
    assert!(codex.finish(&mut state, Some(Synced)));
    assert_eq!(state.summary.codex_profile_state, Synced);
    assert_eq!(state.summary.claude_profile_state, NotStarted);
    assert!(!codex.finish(&mut state, Some(Conflict)));
    let claude = ProfileSyncTask::claim(&mut state, Claude).unwrap();
    assert!(!codex.finish(&mut state, Some(Conflict)));
    assert_eq!(state.profile_syncing, Some(claude));
    assert!(claude.finish(&mut state, Some(Conflict)));
    assert!(state.profile_syncing.is_none());
    assert_eq!(state.summary.codex_profile_state, Synced);
    assert_eq!(state.summary.claude_profile_state, Conflict);
}

#[test]
fn profile_sync_disable_and_reenable_invalidates_only_the_selected_tool() {
    use super::settings::ProfileSyncState::{Disabled, InvalidLocalProfile, NotStarted};
    use super::tool_adapter::RemoteToolId::{Claude, Codex};
    use super::{set_follow_local_codex_profile, ProfileSyncTask, Store};

    let mut state = Store::default();
    let codex = ProfileSyncTask::claim(&mut state, Codex).unwrap();
    set_follow_local_codex_profile(&mut state, false);
    assert_eq!(state.summary.codex_profile_state, Disabled);
    assert!(state.profile_syncing.is_none());
    assert!(!codex.finish(&mut state, Some(InvalidLocalProfile)));
    assert_eq!(state.summary.codex_profile_state, Disabled);
    let claude = ProfileSyncTask::claim(&mut state, Claude).unwrap();
    set_follow_local_codex_profile(&mut state, false);
    assert_eq!(state.profile_syncing, Some(claude));
    assert!(claude.finish(&mut state, None));

    set_follow_local_codex_profile(&mut state, true);
    let next_codex = ProfileSyncTask::claim(&mut state, Codex).unwrap();
    assert_eq!(next_codex.generation, codex.generation);
    assert_ne!(next_codex.ticket, codex.ticket);
    assert!(!codex.finish(&mut state, Some(InvalidLocalProfile)));
    assert_eq!(state.profile_syncing, Some(next_codex));
    assert_eq!(state.summary.codex_profile_state, NotStarted);
    assert_eq!(state.summary.claude_profile_state, NotStarted);
}

#[test]
fn profile_sync_transport_loss_invalidates_claim_before_recovery() {
    use super::settings::ProfileSyncState::{InvalidLocalProfile, NotStarted, Synced};
    use super::tool_adapter::RemoteToolId::Codex;
    use super::{reconnect, refresh, ssh, BridgeResult, ProfileSyncTask, Store};

    struct LostTransport;
    impl ssh::ManagedSsh for LostTransport {
        fn is_running(&mut self) -> BridgeResult<bool> {
            Ok(false)
        }
    }

    let mut state = Store {
        child: Some(Box::new(LostTransport)),
        ..Store::default()
    };
    let old = ProfileSyncTask::claim(&mut state, Codex).unwrap();
    state.summary.codex_profile_state = Synced;
    refresh(&mut state);
    assert!(state.child.is_none());
    assert!(state.profile_syncing.is_none());
    assert_eq!(state.summary.codex_profile_state, NotStarted);

    // A replacement may be recovered in the same connection generation.
    state.child = Some(Box::new(DiscoveryTransport));
    let recovered = ProfileSyncTask::claim(&mut state, Codex).unwrap();
    assert_eq!(old.generation, recovered.generation);
    assert!(!old.finish(&mut state, Some(InvalidLocalProfile)));
    assert_eq!(state.profile_syncing, Some(recovered));
    assert!(recovered.finish(&mut state, Some(Synced)));

    let next = ProfileSyncTask::claim(&mut state, Codex).unwrap();
    reconnect::cancel(&mut state);
    assert!(state.profile_syncing.is_none());
    assert!(!next.finish(&mut state, Some(InvalidLocalProfile)));
    assert_eq!(state.summary.codex_profile_state, Synced);
}

fn automatic_setup_fixture() -> super::Store {
    use super::*;
    Store {
        child: Some(Box::new(DiscoveryTransport)),
        summary: Summary {
            cc: Some(Endpoint {
                local: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 15721,
                    protocol: ProxyProtocol::Http,
                },
                remote_port: 15721,
            }),
            cc_status: Some(Status::Connected),
            tool_installations: tool_adapter::unknown_installations(),
            ..Summary::default()
        },
        ..Store::default()
    }
}
#[test]
fn automatic_egress_requires_a_live_unchecked_network_lane() {
    use super::*;
    let mut summary = Summary {
        proxy: Some(Endpoint {
            local: ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 7897,
                protocol: ProxyProtocol::Mixed,
            },
            remote_port: 7897,
        }),
        proxy_status: Some(Status::Connected),
        ..Summary::default()
    };
    assert!(should_auto_proxy_test(&summary, true));
    assert!(!should_auto_proxy_test(&summary, false));
    for status in [
        None,
        Some(Status::Connecting),
        Some(Status::Disconnected),
        Some(Status::Error),
    ] {
        summary.proxy_status = status;
        assert!(!should_auto_proxy_test(&summary, true));
    }
    summary.proxy_status = Some(Status::Connected);
    for state in [
        DiagnosticState::Testing,
        DiagnosticState::Passed,
        DiagnosticState::Failed,
    ] {
        summary.diagnostics.general_proxy_egress.state = state;
        assert!(!should_auto_proxy_test(&summary, true));
    }
    summary.diagnostics.general_proxy_egress.reset();
    assert!(should_auto_proxy_test(&summary, true));
    summary.proxy = None;
    assert!(!should_auto_proxy_test(&summary, true));
    // An AI-only bridge never triggers a general-network or model request.
    let ai_only = automatic_setup_fixture();
    assert!(!should_auto_proxy_test(&ai_only.summary, true));
    assert_eq!(
        ai_only.summary.diagnostics.ai_route_verification.state,
        DiagnosticState::NotTested
    );
}
#[test]
fn automatic_setup_requires_an_enabled_route_and_compatible_cli_or_plugin() {
    use super::*;
    use tool_adapter::{RemoteToolId as T, RemoteToolInstallState as I};
    for tool in [T::Codex, T::Claude] {
        for cli in [
            I::Unknown,
            I::Checking,
            I::Installed,
            I::Missing,
            I::Unsupported,
            I::Broken,
        ] {
            for plugin in [
                I::Unknown,
                I::Checking,
                I::Installed,
                I::Missing,
                I::Unsupported,
                I::Broken,
            ] {
                let mut state = automatic_setup_fixture();
                let item = state
                    .summary
                    .tool_installations
                    .iter_mut()
                    .find(|item| item.tool == tool)
                    .unwrap();
                item.state = cli;
                item.extension_state = plugin;
                let eligible = cli != I::Checking
                    && plugin != I::Checking
                    && (cli == I::Installed || plugin == I::Installed);
                assert_eq!(
                    automatic_tool_setup_allowed(&state, tool),
                    eligible,
                    "{tool:?}/{cli:?}/{plugin:?}"
                );
                state.summary.cc_status = Some(Status::Disconnected);
                assert!(!automatic_tool_setup_allowed(&state, tool));
                state.summary.cc_status = Some(Status::Connected);
                state.summary.cc = None;
                assert!(!automatic_tool_setup_allowed(&state, tool));
            }
        }
    }
}
#[test]
fn automatic_setup_preserves_explicit_off_and_skips_already_configured_tools() {
    use super::*;
    use tool_adapter::{RemoteToolId as T, RemoteToolInstallState as I};
    let mut state = automatic_setup_fixture();
    for item in &mut state.summary.tool_installations {
        item.state = I::Installed;
    }
    state.disabled_tools.push(T::Codex);
    let previous_summary = serde_json::to_value(&state.summary).unwrap();
    for _ in 0..2 {
        assert!(!automatic_tool_setup_allowed(&state, T::Codex));
        assert!(automatic_tool_setup_allowed(&state, T::Claude));
    }
    assert_eq!(
        serde_json::to_value(&state.summary).unwrap(),
        previous_summary
    );
    assert_eq!(state.disabled_tools, [T::Codex]);
    // Discovery and a new transport do not clear the user's per-tool OFF.
    state.summary.tool_installations = tool_adapter::unknown_installations();
    for item in &mut state.summary.tool_installations {
        item.extension_state = I::Installed;
    }
    state.child = Some(Box::new(DiscoveryTransport));
    assert!(!automatic_tool_setup_allowed(&state, T::Codex));
    state.disabled_tools.clear();
    assert!(automatic_tool_setup_allowed(&state, T::Codex));
    state.summary.codex_configured = true;
    assert!(!automatic_tool_setup_allowed(&state, T::Codex));
    state.summary.claude_configured = true;
    assert!(!automatic_tool_setup_allowed(&state, T::Claude));
    state.summary.claude_configured = false;
    assert!(automatic_tool_setup_allowed(&state, T::Claude));
    state.child = None;
    assert!(!automatic_tool_setup_allowed(&state, T::Claude));
}
#[test]
fn installation_snapshot_invalidation_and_generation_guards_are_independent_of_core_bridge() {
    use super::*;
    let target:RemoteTarget=serde_json::from_value(json!({"id":"discovery-target","displayName":"Test","source":"manual","sourceLabel":"Test","configPath":"","sshAlias":null,"host":"test.example","user":null,"port":22,"identityFile":null,"authenticationMethod":"agent","available":true,"compatibility":"compatible","unavailableReason":null,"canOpenVscode":false,"canOpenMobaxterm":false})).unwrap();
    let mut state = Store {
        child: Some(Box::new(DiscoveryTransport)),
        connection_generation: 7,
        tool_discovery_ticket: 9,
        target_fingerprint: Some("first".into()),
        tool_discovery_fingerprint: Some("first".into()),
        ..Store::default()
    };
    state.summary.target = Some(target);
    state.summary.status = Status::Connected;
    state.summary.codex_configured = true;
    state.summary.session_environment_state = RuntimeState::Ready;
    state.summary.install_capabilities.npm = true;
    state
        .disabled_tools
        .push(tool_adapter::RemoteToolId::Claude);
    let profile_task = ProfileSyncTask::claim(&mut state, tool_adapter::RemoteToolId::Codex);
    assert!(profile_task.is_some());
    state.summary.tool_installations = vec![
        tool_adapter::project_installation(tool_adapter::RemoteToolId::Codex, false, false, None),
        tool_adapter::project_installation(
            tool_adapter::RemoteToolId::Claude,
            true,
            true,
            Some("2.1.227"),
        ),
    ];
    assert!(discovery_context_current(
        &state,
        "discovery-target",
        "first",
        7,
        9
    ));
    for (target, fingerprint, generation, ticket) in [
        ("other", "first", 7, 9),
        ("discovery-target", "other", 7, 9),
        ("discovery-target", "first", 6, 9),
        ("discovery-target", "first", 7, 8),
    ] {
        assert!(!discovery_context_current(
            &state,
            target,
            fingerprint,
            generation,
            ticket
        ));
    }
    invalidate_tool_discovery(&mut state, Some("first"));
    assert_eq!(state.tool_discovery_ticket, 9);
    assert!(state.summary.install_capabilities.npm);
    assert_eq!(
        state.summary.tool_installations[0].state,
        tool_adapter::RemoteToolInstallState::Missing
    );
    let report = serde_json::to_value(project_report(&state)).unwrap();
    assert_eq!(report["toolInstallations"][1]["version"], "2.1.227");
    assert!(!report.to_string().contains("test.example"));
    invalidate_tool_discovery(&mut state, Some("changed"));
    assert_eq!(state.tool_discovery_ticket, 10);
    assert!(state.tool_discovery_fingerprint.is_none());
    assert_eq!(
        state.summary.install_capabilities,
        tool_discovery::RemoteInstallCapabilities::default()
    );
    assert!(state.summary.tool_installations.iter().all(|tool| {
        tool.state == tool_adapter::RemoteToolInstallState::Unknown
            && tool.extension_state == tool_adapter::RemoteToolInstallState::Unknown
    }));
    assert!(!discovery_context_current(
        &state,
        "discovery-target",
        "first",
        7,
        9
    ));
    assert_eq!(state.summary.status, Status::Connected);
    assert!(state.summary.codex_configured);
    assert!(state.child.is_some());
    assert_eq!(state.connection_generation, 7);
    assert_eq!(state.target_fingerprint.as_deref(), Some("first"));
    assert_eq!(state.summary.session_environment_state, RuntimeState::Ready);
    assert_eq!(state.disabled_tools, [tool_adapter::RemoteToolId::Claude]);
    assert_eq!(state.profile_syncing, profile_task);
    invalidate_tool_discovery(&mut state, None);
    assert_eq!(state.tool_discovery_ticket, 10);
}
#[test]
fn tool_configuration_rejects_unconfirmed_or_stale_requests_before_io() {
    assert_eq!(
        config_apply("fixture-preview".into(), false).unwrap_err(),
        "confirmationRequired"
    );
    assert_eq!(
        config_restore("fixture-preview".into(), false).unwrap_err(),
        "confirmationRequired"
    );

    let mut state = automatic_setup_fixture();
    for (requested_id, restore) in [("new-preview", false), ("fixture-preview", true)] {
        state.pending = Some(Pending {
            preview: ConfigPreview {
                id: "fixture-preview".into(),
                tool: tool_adapter::RemoteToolId::Codex,
                path: String::new(),
                before: String::new(),
                after: String::new(),
                version: "1.2.3".into(),
                launch: String::new(),
                alias: "fixture-old-target".into(),
                restore,
                existing_config: false,
                route_update: false,
                permission_hardening: false,
            },
            hash: "fixture-hash".into(),
            target_id: "fixture-old-target".into(),
            port: 15721,
            backup_hash: None,
            target_fingerprint: "fixture-fingerprint".into(),
            local_profile: None,
            connection_generation: state.connection_generation,
            ai_route_generation: 0,
            session_token_fingerprint: None,
        });
        assert_eq!(
            config_apply_locked(&mut state, requested_id.into()).unwrap_err(),
            "configConflict"
        );
        assert!(state.pending.is_none());
        assert!(!state.summary.codex_configured);
    }
}

#[test]
fn terminal_command_is_a_read_only_session_scoped_projection() {
    let mut summary = super::Summary {
        proxy: Some(super::Endpoint {
            local: super::ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 7897,
                protocol: super::ProxyProtocol::Mixed,
            },
            remote_port: 7897,
        }),
        proxy_status: Some(super::Status::Connected),
        session_environment_state: super::RuntimeState::Ready,
        ..super::Summary::default()
    };
    let command = super::projected_session_command(&summary, true, Some("session-one"));
    assert_eq!(
        command.as_deref(),
        Some(". \"$HOME/.proxyenv/sessions/session-one/env.sh\"")
    );
    assert_eq!(
        super::projected_session_command(&summary, true, Some("session-one")),
        command
    );
    assert_ne!(
        super::projected_session_command(&summary, true, Some("session-two")),
        command
    );
    assert!(super::projected_session_command(&summary, false, Some("session-one")).is_none());
    assert!(super::projected_session_command(&summary, true, None).is_none());
    for state in [
        super::RuntimeState::Pending,
        super::RuntimeState::Preparing,
        super::RuntimeState::Warning,
    ] {
        summary.session_environment_state = state;
        assert!(super::projected_session_command(&summary, true, Some("session-one")).is_none());
    }
    summary.session_environment_state = super::RuntimeState::Ready;
    summary.proxy_status = Some(super::Status::Disconnected);
    assert!(super::projected_session_command(&summary, true, Some("session-one")).is_none());
    summary.proxy_status = Some(super::Status::Connected);
    summary.proxy = None;
    assert!(super::projected_session_command(&summary, true, Some("session-one")).is_none());
}
use super::*;

#[test]
fn profile_polling_alternates_even_when_one_tool_cannot_sync() {
    use tool_adapter::RemoteToolId::{Claude, Codex};
    assert_eq!(profile_poll_order(Codex), [Claude, Codex]);
    assert_eq!(profile_poll_order(Claude), [Codex, Claude]);
}

#[test]
fn summary_exposes_independent_codex_sync_state_after_reenable() {
    use settings::ProfileSyncState;
    let mut summary = Summary {
        claude_profile_state: ProfileSyncState::InvalidLocalProfile,
        ..Summary::default()
    };
    let adapter = tool_adapter::by_id(tool_adapter::RemoteToolId::Codex);
    for synced in [true, false, true] {
        if synced {
            adapter.apply(&mut summary);
            summary.codex_profile_state = ProfileSyncState::Synced;
        } else {
            adapter.restore(&mut summary);
            summary.codex_profile_state = ProfileSyncState::NotStarted;
        }
        let value = serde_json::to_value(exposed_summary(&summary)).unwrap();
        assert_eq!(value["codexConfigured"], synced);
        assert_eq!(
            value["codexProfileState"],
            if synced { "synced" } else { "notStarted" }
        );
        assert_eq!(value["claudeProfileState"], "invalidLocalProfile");
        assert_eq!(value["tools"][0]["configured"], synced);
    }
}

#[test]
fn inactive_local_routes_are_reported_as_unconfigured_warnings() {
    let mut state = Store::default();
    for tool in [
        tool_adapter::RemoteToolId::Codex,
        tool_adapter::RemoteToolId::Claude,
    ] {
        record_inactive_tool_route(&mut state, tool);
        let event = serde_json::to_value(&state.events.recent(1)[0]).unwrap();
        assert_eq!(event["action"], "toolSetup");
        assert_eq!(event["outcome"], "warning");
        assert_eq!(event["level"], "warning");
        assert_eq!(event["errorCode"], "localRouteInactive");
        assert!(!tool_adapter::by_id(tool).configured(&state.summary));
        assert!(state.summary.post_connect_error.is_none());
    }
}

#[test]
fn report_projection_omits_untrusted_text_and_preserves_cached_proof() {
    let mut state = Store::default();
    state.summary.environment = "secret-password /home/private/user".into();
    state.summary.error = Some("https://private.invalid/?token=secret".into());
    state.summary.post_connect_error = Some("Authorization: secret-token".into());
    state.summary.codex_extension = Some("/home/private/settings.json".into());
    state.summary.claude_extension = Some("configured".into());
    state.summary.timings = vec![
        PhaseTiming {
            phase: "ssh.authenticate".into(),
            duration_ms: 4,
            outcome: "success".into(),
        },
        PhaseTiming {
            phase: "secret-token".into(),
            duration_ms: 6,
            outcome: "secret-password".into(),
        },
    ];
    let ticket = state.summary.diagnostics.general_proxy_egress.begin();
    state
        .summary
        .diagnostics
        .general_proxy_egress
        .finish(ticket, None, 12);
    let report = serde_json::to_value(project_report(&state)).unwrap();
    assert_eq!(
        report["diagnostics"]["generalProxyEgress"]["state"],
        "passed"
    );
    assert_eq!(report["phaseTimings"][0]["phase"], "ssh.authenticate");
    assert_eq!(report["phaseTimings"][1]["phase"], "unknown");
    assert_eq!(report["postConnectErrorCategory"], "unknown");
    let text = report.to_string();
    for forbidden in [
        "private",
        "secret-token",
        "secret-password",
        "Authorization",
        "environment",
        "target",
        "revision",
        "passwordStored",
    ] {
        assert!(!text.contains(forbidden), "report leaked {forbidden}");
    }
}

#[test]
fn bridge_projection_matches_pre_extraction_json() {
    use tool_adapter::{RemoteToolId, RemoteToolInstallState};

    let snapshot = |state: &Store| {
        json!({
            "report": project_report(state),
            "summary": exposed_summary(&state.summary),
        })
    };
    let mut state = Store::default();
    let missing_target = snapshot(&state);

    state.summary.target = Some(RemoteTarget {
        id: "fixture-target".into(),
        display_name: "Fixture target".into(),
        source: RemoteTargetSource::Manual,
        source_label: "Fixture".into(),
        config_path: String::new(),
        ssh_alias: None,
        host: Some("fixture.invalid".into()),
        user: None,
        port: Some(22),
        identity_file: None,
        authentication_method: SshAuthMethod::Agent,
        available: true,
        compatibility: RemoteTargetCompatibility::Compatible,
        unavailable_reason: None,
        can_open_vscode: false,
        can_open_mobaxterm: false,
    });
    let disconnected = snapshot(&state);

    state.summary.status = Status::Connecting;
    state.summary.reconnect_state = reconnect::State::Retrying;
    let reconnecting = snapshot(&state);

    state.summary.status = Status::Connected;
    state.summary.reconnect_state = reconnect::State::Idle;
    state.summary.cc_status = Some(Status::Connected);
    state.summary.cc = Some(Endpoint {
        local: ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: 15721,
            protocol: ProxyProtocol::Http,
        },
        remote_port: 15721,
    });
    state.cc_detected = true;
    state.cc_status = Status::Connected;
    state.reachable = true;
    state.target_fingerprint = Some("fixture-current".into());
    state.tool_discovery_fingerprint = Some("fixture-stale".into());
    state.summary.tool_installations = tool_adapter::unknown_installations();
    let codex = &mut state.summary.tool_installations[0];
    assert_eq!(codex.tool, RemoteToolId::Codex);
    codex.state = RemoteToolInstallState::Installed;
    codex.version = Some("1.2.3".into());
    let stale_fingerprint = snapshot(&state);

    state.tool_discovery_fingerprint = state.target_fingerprint.clone();
    state.summary.codex_extension = Some("fixture.untrusted.extension".into());
    state.summary.tool_installations[0].extension_state = RemoteToolInstallState::Broken;
    let codex_adapter = tool_adapter::by_id(RemoteToolId::Codex);
    codex_adapter.apply(&mut state.summary);
    let extension_failure = snapshot(&state);

    state.disabled_tools.push(RemoteToolId::Codex);
    codex_adapter.restore(&mut state.summary);
    let tool_disabled = snapshot(&state);

    let snapshots = json!({
        "missingTarget": missing_target,
        "disconnected": disconnected,
        "reconnecting": reconnecting,
        "staleFingerprint": stale_fingerprint,
        "extensionFailure": extension_failure,
        "toolDisabled": tool_disabled,
    });
    let baseline: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/projection_baseline.json")).unwrap();
    let snapshots = snapshots.as_object().unwrap();
    let baseline = baseline.as_object().unwrap();
    assert_eq!(snapshots.len(), baseline.len());
    for (scenario, actual) in snapshots {
        assert_eq!(baseline.get(scenario), Some(actual), "scenario {scenario}");
    }
}

#[test]
fn diagnostic_report_preserves_verified_snapshot_during_store_contention() {
    let source = StateStore::default();
    {
        let mut state = source.lock().unwrap();
        state.summary.status = Status::Connected;
        state.reachable = true;
        state.summary.codex_configured = true;
        state.summary.claude_configured = true;
        state.summary.runtime_proxy_match = RuntimeProxyMatch::Matched;
        state.summary.tool_installations = vec![tool_adapter::project_installation(
            tool_adapter::RemoteToolId::Claude,
            true,
            true,
            Some("2.1.227"),
        )];
        let ticket = state.summary.diagnostics.general_proxy_egress.begin();
        state
            .summary
            .diagnostics
            .general_proxy_egress
            .finish(ticket, None, 12);
        state.summary.environment = "private-host secret-token /home/private".into();
    }
    let expected = serde_json::to_value(source.report()).unwrap();
    assert_eq!(expected["status"], "connected");
    assert_eq!(expected["toolInstallations"][0]["version"], "2.1.227");
    let _busy = source.lock().unwrap();
    for _ in 0..3 {
        assert_eq!(
            serde_json::to_value(source.report()).unwrap(),
            expected,
            "A busy bridge must not replace verified report data with defaults"
        );
    }
    assert!(!expected.to_string().contains("private"));
    assert!(!expected.to_string().contains("secret-token"));
}

#[test]
fn diagnostic_report_publishes_complete_updates_and_clears_previous_session() {
    let source = StateStore::default();
    {
        let mut state = source.lock().unwrap();
        state.summary.status = Status::Connected;
        state.summary.codex_configured = true;
    }
    let previous = serde_json::to_value(source.report()).unwrap();
    let mut state = source.try_lock().unwrap();
    state.summary.status = Status::Stale;
    state.summary.codex_configured = false;
    assert_eq!(serde_json::to_value(source.report()).unwrap(), previous);
    drop(state);
    let current = source.report();
    assert_eq!(current.status, Status::Stale);
    assert!(!current.codex_configured);
    {
        let mut state = source.lock().unwrap();
        *state = Store::default();
    }
    let current = source.report();
    assert_eq!(current.status, Status::Disconnected);
    assert!(!current.codex_configured);
    assert_eq!(
        current.diagnostics.general_proxy_egress.state,
        DiagnosticState::NotTested
    );
    let other = StateStore::default();
    assert_eq!(other.report().status, Status::Disconnected);
}

#[test]
fn cc_route_discovery_tracks_changed_ports_and_excludes_foreign_listeners() {
    use crate::features::proxy::{listeners::TcpListener, processes::RunningProcess};
    let processes = std::collections::HashMap::from([
        (
            1,
            RunningProcess {
                pid: 1,
                name: "cc-switch.exe".into(),
                start_time: 0,
                parent_pid: None,
                exe_path: None,
            },
        ),
        (
            2,
            RunningProcess {
                pid: 2,
                name: "other.exe".into(),
                start_time: 0,
                parent_pid: None,
                exe_path: None,
            },
        ),
    ]);
    let listener = |port, pid| TcpListener {
        host: "127.0.0.1".into(),
        port,
        pids: vec![pid],
    };
    let old = listener(15721, 1);
    let new = listener(15722, 1);
    let foreign = listener(7897, 2);
    assert_eq!(
        cc_route_ports(&[old.clone(), new.clone(), old], &processes, 15721),
        vec![15721, 15722]
    );
    assert_eq!(
        cc_route_ports(&[new, foreign.clone()], &processes, 15721),
        vec![15722]
    );
    assert!(cc_route_ports(&[foreign], &processes, 15721).is_empty());
}

#[test]
fn cc_route_health_requires_bounded_healthy_json_without_redirects() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    for (status, body, expected) in [
        (200, r#"{"status":"healthy"}"#.to_owned(), true),
        (200, r#"{"status":"unhealthy"}"#.to_owned(), false),
        (200, "not json".to_owned(), false),
        (200, " ".repeat(4097), false),
        (302, r#"{"status":"healthy"}"#.to_owned(), false),
    ] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        assert_eq!(cc_route_healthy(&client, port), expected);
        worker.join().unwrap();
    }
}
#[test]
fn route_actions_depend_only_on_their_own_capability_and_ssh() {
    for unrelated in [Status::Stale, Status::Unavailable, Status::Connected] {
        assert!(capability_ready(true, Some(Status::Connected)));
        assert_eq!(
            capability_ready(true, Some(unrelated)),
            unrelated == Status::Connected
        );
    }
    assert!(!capability_ready(false, Some(Status::Connected)));
    assert!(!capability_ready(true, None));
}

#[test]
fn remote_environment_obeys_protocol_and_uses_remote_socks_dns() {
    let endpoint = |protocol| Endpoint {
        local: ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: 10809,
            protocol,
        },
        remote_port: 17897,
    };
    assert_eq!(
        remote_environment(&endpoint(ProxyProtocol::Http)).unwrap(),
        "unset HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY\nexport HTTP_PROXY=http://127.0.0.1:17897\nexport HTTPS_PROXY=http://127.0.0.1:17897\nexport NO_PROXY=localhost,127.0.0.1,::1"
    );
    assert_eq!(
        remote_environment(&endpoint(ProxyProtocol::Socks5)).unwrap(),
        "unset HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY\nexport ALL_PROXY=socks5h://127.0.0.1:17897\nexport NO_PROXY=localhost,127.0.0.1,::1"
    );
    assert_eq!(
        remote_environment(&endpoint(ProxyProtocol::Mixed))
            .unwrap()
            .lines()
            .count(),
        5
    );
    assert!(remote_environment(&endpoint(ProxyProtocol::Unknown)).is_err());
}
#[test]
fn codex_projection_contains_profile_and_claude_remains_route_only() {
    let codex: toml::Value = toml::from_str(
        &tool_adapter::by_name("codex")
            .unwrap()
            .preview(25721, Some("deepseek-flash"))
            .content,
    )
    .unwrap();
    assert_eq!(codex["model_provider"].as_str(), Some("proxyenv_bridge"));
    assert_eq!(codex["model"].as_str(), Some("deepseek-flash"));
    assert_eq!(
        codex["model_catalog_json"].as_str(),
        Some("proxyenv-codex-model-catalog.json")
    );
    assert_eq!(codex.as_table().unwrap().len(), 4);
    let claude: serde_json::Value = serde_json::from_str(
        &tool_adapter::by_name("claude")
            .unwrap()
            .preview(25721, None)
            .content,
    )
    .unwrap();
    assert_eq!(claude["env"]["ANTHROPIC_AUTH_TOKEN"], "PROXY_MANAGED");
}
#[test]
fn remote_ports_exclude_privileged_range() {
    assert!(port(1023).is_err());
    assert!(port(1024).is_ok());
    assert!(port(65535).is_ok());
}
#[test]
fn remote_port_fallbacks_are_repeatable_and_independent() {
    assert_eq!(DEFAULT_CC_REMOTE_PORT, 15_721);
    assert_eq!(
        derived_port("same-ssh-target", 0, 0),
        derived_port("same-ssh-target", 0, 0)
    );
    assert_ne!(
        derived_port("same-ssh-target", 0, 0),
        derived_port("same-ssh-target", 0, 1)
    );
    assert!((20_000..=60_000).contains(&derived_port("same-ssh-target", 0, 0)));
}

#[test]
fn runtime_proxy_port_and_local_upstream_are_independent() {
    let expected = 7897;
    for active in [expected, 10809, 2080] {
        let allocation =
            resolve_port_pair("fixture", Some(active), Some(expected), true, |_| Ok(true)).unwrap();
        assert_eq!(allocation.proxy_port, expected);
        assert_eq!(allocation.cc_port, DEFAULT_CC_REMOTE_PORT);
        assert!(!allocation.runtime_port_conflict);
    }
    let no_runtime = resolve_port_pair("fixture", Some(10809), None, true, |_| Ok(true)).unwrap();
    assert_eq!(no_runtime.proxy_port, 10809);
    assert_eq!(no_runtime.runtime_expected_proxy_port, None);
    let switched =
        resolve_port_pair("fixture", Some(2080), Some(expected), true, |_| Ok(true)).unwrap();
    assert_eq!(switched.proxy_port, expected);
}

#[test]
fn occupied_runtime_proxy_port_falls_back_without_moving_cc() {
    let expected = 7897;
    let fallback = derived_port("fixture", 0, 0);
    let result = resolve_port_pair("fixture", Some(10809), Some(expected), true, |port| {
        Ok(port != expected)
    })
    .unwrap();
    assert_eq!(result.proxy_port, fallback);
    assert!(result.runtime_port_conflict);
    assert_eq!(result.cc_port, DEFAULT_CC_REMOTE_PORT);
    assert_eq!(
        runtime_proxy_match(result.runtime_expected_proxy_port, Some(result.proxy_port)),
        RuntimeProxyMatch::Mismatch
    );
    let cc_conflict = resolve_port_pair("fixture", Some(10809), Some(expected), true, |port| {
        Ok(port != DEFAULT_CC_REMOTE_PORT)
    })
    .unwrap();
    assert_eq!(cc_conflict.proxy_port, expected);
    assert_eq!(
        runtime_proxy_match(
            cc_conflict.runtime_expected_proxy_port,
            Some(cc_conflict.proxy_port)
        ),
        RuntimeProxyMatch::Matched
    );
    assert_eq!(cc_conflict.cc_port, derived_port("fixture", 0, 1));
    assert!(!cc_conflict.runtime_port_conflict);
    let shared_preference = resolve_port_pair(
        "fixture",
        Some(10809),
        Some(DEFAULT_CC_REMOTE_PORT),
        true,
        |_| Ok(true),
    )
    .unwrap();
    assert_eq!(shared_preference.proxy_port, DEFAULT_CC_REMOTE_PORT);
    assert_ne!(shared_preference.cc_port, shared_preference.proxy_port);
    let no_runtime =
        resolve_port_pair("fixture", Some(10809), None, true, |port| Ok(port != 10809)).unwrap();
    assert_eq!(no_runtime.proxy_port, fallback);
    assert_eq!(no_runtime.cc_port, DEFAULT_CC_REMOTE_PORT);
    assert_eq!(
        runtime_proxy_match(None, Some(no_runtime.proxy_port)),
        RuntimeProxyMatch::Unknown
    );
}

#[test]
fn port_allocation_preserves_preference_and_probe_order() {
    for (expected, prefer_defaults, occupied, probes, ports_and_conflict) in [
        (
            Some(7897),
            true,
            &[][..],
            &[7897, 15721][..],
            (7897, 15721, false),
        ),
        (
            Some(7897),
            true,
            &[7897, 41616],
            &[7897, 41616, 28163, 15721],
            (28163, 15721, true),
        ),
        (
            None,
            true,
            &[15721, 28527],
            &[10809, 15721, 28527, 20824],
            (10809, 20824, false),
        ),
        (
            Some(15721),
            true,
            &[],
            &[15721, 28527],
            (15721, 28527, false),
        ),
        (None, false, &[], &[41616, 28527], (41616, 28527, false)),
        (Some(7897), false, &[], &[7897, 28527], (7897, 28527, false)),
    ] {
        let mut actual_probes = Vec::new();
        let result = resolve_port_pair("fixture", Some(10809), expected, prefer_defaults, |port| {
            actual_probes.push(port);
            Ok(!occupied.contains(&port))
        })
        .unwrap();

        assert_eq!(actual_probes, probes);
        assert_eq!(
            (
                result.proxy_port,
                result.cc_port,
                result.runtime_port_conflict
            ),
            ports_and_conflict
        );
        assert_eq!(result.runtime_expected_proxy_port, expected);
    }
}

#[test]
fn port_allocation_exhausts_exactly_one_lane_at_a_time() {
    let proxy_candidates = [
        41616, 28163, 25112, 44388, 33528, 59968, 42541, 26399, 32686, 58926, 20028, 27725, 56069,
        54916, 27711, 37597, 21990, 36099, 24358, 44080, 42880, 51138, 36773, 58601,
    ];
    let cc_candidates = [
        28527, 20824, 36294, 41394, 38242, 35846, 24561, 46913, 22811, 24470, 46457, 44289, 22210,
        58564, 41362, 39839, 58134, 49950, 33913, 56613, 23024, 34753, 51682, 27225,
    ];
    for (expected, candidates) in [(None, proxy_candidates), (Some(7897), cc_candidates)] {
        let mut probes = Vec::new();
        let result = resolve_port_pair("fixture", None, expected, false, |port| {
            probes.push(port);
            Ok(Some(port) == expected)
        });

        assert_eq!(result.unwrap_err(), "portAllocationFailed");
        assert_eq!(
            probes,
            expected.into_iter().chain(candidates).collect::<Vec<_>>()
        );
    }
}

#[test]
fn port_allocation_propagates_probe_errors_without_trying_more_ports() {
    for (unavailable, error_port, expected_probes) in [
        (&[][..], 7897, &[7897][..]),
        (&[7897][..], 41616, &[7897, 41616][..]),
        (&[15721][..], 28527, &[7897, 15721, 28527][..]),
    ] {
        let mut probes = Vec::new();
        let result = resolve_port_pair("fixture", Some(10809), Some(7897), true, |port| {
            probes.push(port);
            if port == error_port {
                Err("fixtureAvailabilityError".into())
            } else {
                Ok(!unavailable.contains(&port))
            }
        });

        assert_eq!(result.unwrap_err(), "fixtureAvailabilityError");
        assert_eq!(probes, expected_probes);
    }
}

#[test]
fn revision_changes_never_retarget_an_existing_tunnel() {
    let original = Endpoint {
        local: ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: 10809,
            protocol: ProxyProtocol::Mixed,
        },
        remote_port: 17897,
    };
    let summary = Summary {
        proxy: Some(original),
        active_proxy_revision: Some(8),
        ..Summary::default()
    };
    let mut context = active::ActiveProxyContext {
        available: true,
        revision: 8,
        ..Default::default()
    };
    assert_eq!(
        observed_status(&summary, Some(&context), true),
        Status::Connected
    );
    context.revision = 9;
    assert_eq!(
        observed_status(&summary, Some(&context), true),
        Status::Stale
    );
    context.available = false;
    assert_eq!(
        observed_status(&summary, Some(&context), true),
        Status::Unavailable
    );
    assert_eq!(summary.proxy.unwrap().local.port, 10809);
    assert_eq!(
        observed_status(&Summary::default(), None, true),
        Status::Connected
    );
    assert_eq!(
        observed_status(&Summary::default(), None, false),
        Status::Unavailable
    );
}
#[test]
fn request_cannot_override_local_endpoint_or_add_commands() {
    let valid = json!({"targetId":"openssh|example|dev-vm","proxyPort":23841,"ccPort":null,"ccLocalPort":15721,"expectedRevision":8});
    assert!(serde_json::from_value::<Request>(valid.clone()).is_ok());
    let mut value = valid;
    value["localHost"] = json!("0.0.0.0");
    assert!(serde_json::from_value::<Request>(value).is_err());
    for invalid in [-1, 65536] {
        let value = json!({"targetId":"openssh|example|dev-vm","proxyPort":invalid,"ccPort":null,"ccLocalPort":15721,"expectedRevision":8});
        assert!(serde_json::from_value::<Request>(value).is_err());
    }
}
#[test]
fn report_does_not_expose_target_or_paths() {
    let value = serde_json::to_string(&Report::default()).unwrap();
    for forbidden in ["alias", "host", "path", "before", "after", "environment"] {
        assert!(!value.contains(forbidden));
    }
}

#[test]
fn target_and_auth_enums_use_the_existing_ipc_strings() {
    use crate::features::remote_bridge::{
        RemoteTargetCompatibility, RemoteTargetSource, SshAuthMethod, SshAuthMode,
    };

    fn assert_wire_values<T>(cases: &[(T, &str)])
    where
        T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug + PartialEq,
    {
        for (value, spelling) in cases {
            let wire = json!(spelling);
            assert_eq!(serde_json::to_value(value).unwrap(), wire);
            assert_eq!(&serde_json::from_value::<T>(wire).unwrap(), value);
        }
    }

    assert_wire_values(&[
        (RemoteTargetSource::Openssh, "openssh"),
        (RemoteTargetSource::Vscode, "vscode"),
        (RemoteTargetSource::Mobaxterm, "mobaxterm"),
        (RemoteTargetSource::Manual, "manual"),
    ]);
    assert_wire_values(&[
        (RemoteTargetCompatibility::Compatible, "compatible"),
        (RemoteTargetCompatibility::Unsupported, "unsupported"),
    ]);
    assert_wire_values(&[
        (SshAuthMode::NonInteractive, "nonInteractive"),
        (SshAuthMode::Interactive, "interactive"),
    ]);
    assert_wire_values(&[
        (SshAuthMethod::IdentityFile, "identityFile"),
        (SshAuthMethod::Agent, "agent"),
        (SshAuthMethod::Password, "password"),
        (SshAuthMethod::KeyboardInteractive, "keyboardInteractive"),
        (SshAuthMethod::Unknown, "unknown"),
    ]);
}

#[test]
fn target_and_auth_keep_the_frontend_summary_shape() {
    use crate::features::remote_bridge::{RemoteTarget, SshAuthState, Summary};

    let target_wire = concat!(
        r#"{"id":"manual|demo","displayName":"Demo","source":"manual","sourceLabel":"Manual","#,
        r#""configPath":"fixture/config","sshAlias":null,"host":"demo.invalid","user":null,"#,
        r#""port":22,"identityFile":null,"authenticationMethod":"identityFile","available":true,"#,
        r#""compatibility":"compatible","unavailableReason":null,"canOpenVscode":true,"#,
        r#""canOpenMobaxterm":false}"#,
    );
    let target: RemoteTarget = serde_json::from_str(target_wire).unwrap();
    assert_eq!(serde_json::to_string(&target).unwrap(), target_wire);

    let target_value: serde_json::Value = serde_json::from_str(target_wire).unwrap();
    for (field, invalid) in [("source", json!("unknown")), ("port", json!(65_536))] {
        let mut input = target_value.clone();
        input[field] = invalid;
        assert!(serde_json::from_value::<RemoteTarget>(input).is_err());
    }

    let auth = SshAuthState::default();
    let auth_wire = r#"{"mode":"nonInteractive","method":"unknown","authenticated":false,"passwordStored":false}"#;
    assert_eq!(serde_json::to_string(&auth).unwrap(), auth_wire);
    assert_eq!(
        serde_json::from_str::<SshAuthState>(auth_wire).unwrap(),
        auth
    );

    // These nested properties are the BridgeSummary fields consumed by state.ts.
    let summary = serde_json::to_value(Summary {
        target: Some(target),
        ssh_auth: auth,
        ..Summary::default()
    })
    .unwrap();
    assert_eq!(summary["target"], target_value);
    assert_eq!(
        summary["sshAuth"],
        serde_json::from_str::<serde_json::Value>(auth_wire).unwrap()
    );
}

#[test]
fn bridge_request_preserves_optional_ports_and_rejects_invalid_input() {
    use crate::features::remote_bridge::Request;

    let wire = r#"{"targetId":"manual|demo","proxyPort":null,"ccPort":null,"ccLocalPort":15721,"expectedRevision":8}"#;
    for input in [
        wire,
        r#"{"targetId":"manual|demo","ccLocalPort":15721,"expectedRevision":8}"#,
    ] {
        let request: Request = serde_json::from_str(input).unwrap();
        assert_eq!(serde_json::to_string(&request).unwrap(), wire);
    }

    let valid: serde_json::Value = serde_json::from_str(wire).unwrap();
    for (field, invalid) in [
        ("ccPort", json!(65_536)),
        ("ccLocalPort", json!(-1)),
        ("expectedRevision", json!(null)),
        ("expected_revision", json!(8)),
    ] {
        let mut input = valid.clone();
        input[field] = invalid;
        assert!(serde_json::from_value::<Request>(input).is_err());
    }
}

#[test]
fn proxy_relay_disables_on_upstream_exit_recovers_same_endpoint_and_keeps_ai_isolated() {
    use super::authenticated_relay::{AuthenticatedRelay, RelayMode};
    use super::{reconcile_proxy_relay_state, Endpoint, Store};
    use crate::features::proxy::{Confidence, ProxyCandidate};

    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let ai_upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ai_port = ai_upstream.local_addr().unwrap().port();

    let proxy_relay = AuthenticatedRelay::start(
        ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: upstream_port,
            protocol: ProxyProtocol::Mixed,
        },
        RelayMode::General(ProxyProtocol::Mixed),
    )
    .unwrap();
    let ai_relay = AuthenticatedRelay::start(
        ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: ai_port,
            protocol: ProxyProtocol::Http,
        },
        RelayMode::AiHttp,
    )
    .unwrap();

    let mut state = Store::default();
    state.summary.proxy = Some(Endpoint {
        local: ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: upstream_port,
            protocol: ProxyProtocol::Mixed,
        },
        remote_port: 17897,
    });
    state.summary.active_proxy_revision = Some(4);
    state.bound_proxy_client_identity = Some("client:clash-verge-rev:1111".into());
    state.proxy_relay = Some(proxy_relay);
    state.ai_relay = Some(ai_relay);

    let make_ctx =
        |port: u16, rev: u64, available: bool, identity: Option<&str>| active::ActiveProxyContext {
            available,
            revision: rev,
            candidate: Some(ProxyCandidate {
                id: format!("127.0.0.1:{port}:100:Mixed"),
                client_name: Some("Clash Verge Rev".into()),
                icon_key: Some("clash-verge-rev".into()),
                client_identity: identity.map(str::to_owned),
                instance_id: Some("100:1000".into()),
                process_name: Some("verge-mihomo.exe".into()),
                pid: Some(100),
                host: "127.0.0.1".into(),
                port,
                protocol: ProxyProtocol::Mixed,
                source: Vec::new(),
                confidence: Confidence::High,
                listening: available,
            }),
            ..Default::default()
        };

    let make_obs =
        |port: u16,
         rev: u64,
         available: bool,
         identity: Option<&str>,
         freshness: active::ObservationFreshness| active::ProxyObservation {
            context: make_ctx(port, rev, available, identity),
            freshness,
        };

    // T34: upstream exit -> proxy_status Unavailable and proxy_relay disabled, AI relay untouched.
    let down = make_obs(
        upstream_port,
        5,
        false,
        Some("client:clash-verge-rev:1111"),
        active::ObservationFreshness::Current,
    );
    reconcile_proxy_relay_state(&mut state, Some(&down), false);
    assert_eq!(state.proxy_status, Status::Unavailable);
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
    assert!(state.ai_relay.as_ref().unwrap().is_enabled());

    // B-F05: ScanFailed or Historical snapshot of the same client MUST NOT auto-recover!
    let stale_after_scan_failure = make_obs(
        upstream_port,
        6,
        true,
        Some("client:clash-verge-rev:1111"),
        active::ObservationFreshness::ScanFailed,
    );
    reconcile_proxy_relay_state(&mut state, Some(&stale_after_scan_failure), true);
    assert_eq!(state.proxy_status, Status::Unavailable);
    assert_eq!(state.summary.active_proxy_revision, Some(4));
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
    assert!(state.ai_relay.as_ref().unwrap().is_enabled());

    let historical_snapshot = make_obs(
        upstream_port,
        6,
        true,
        Some("client:clash-verge-rev:1111"),
        active::ObservationFreshness::Historical,
    );
    reconcile_proxy_relay_state(&mut state, Some(&historical_snapshot), true);
    assert_eq!(state.proxy_status, Status::Unavailable);
    assert_eq!(state.summary.active_proxy_revision, Some(4));
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
    assert!(state.ai_relay.as_ref().unwrap().is_enabled());

    // A-F01: DIFFERENT client occupying the EXACT SAME endpoint MUST NOT auto-recover!
    let other_client_same_port = make_obs(
        upstream_port,
        6,
        true,
        Some("client:v2rayn:2222"),
        active::ObservationFreshness::Current,
    );
    reconcile_proxy_relay_state(&mut state, Some(&other_client_same_port), true);
    assert_eq!(state.proxy_status, Status::Stale);
    assert_eq!(state.summary.active_proxy_revision, Some(4));
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
    assert!(state.ai_relay.as_ref().unwrap().is_enabled());

    // A-F01: Unproven client attribution (None) on the same endpoint MUST NOT auto-recover!
    let unproven_same_port = make_obs(
        upstream_port,
        6,
        true,
        None,
        active::ObservationFreshness::Current,
    );
    reconcile_proxy_relay_state(&mut state, Some(&unproven_same_port), true);
    assert_eq!(state.proxy_status, Status::Stale);
    assert_eq!(state.summary.active_proxy_revision, Some(4));
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());

    // T35: same trusted client restarts on same endpoint with Current observation -> revision syncs and proxy_relay re-enables.
    let recovered = make_obs(
        upstream_port,
        6,
        true,
        Some("client:clash-verge-rev:1111"),
        active::ObservationFreshness::Current,
    );
    reconcile_proxy_relay_state(&mut state, Some(&recovered), true);
    assert_eq!(state.proxy_status, Status::Connected);
    assert_eq!(state.summary.active_proxy_revision, Some(6));
    assert!(state.proxy_relay.as_ref().unwrap().is_enabled());

    // T36: port changes -> Stale, revision NOT synced, proxy_relay disabled, AI relay still enabled.
    let port_changed = make_obs(
        upstream_port.wrapping_add(1),
        7,
        true,
        Some("client:clash-verge-rev:1111"),
        active::ObservationFreshness::Current,
    );
    reconcile_proxy_relay_state(&mut state, Some(&port_changed), true);
    assert_eq!(state.proxy_status, Status::Stale);
    assert_eq!(state.summary.active_proxy_revision, Some(6));
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
    assert!(state.ai_relay.as_ref().unwrap().is_enabled());

    // T37: stopped/unavailable relay cannot resurrect even when local proxy is available.
    reconcile_proxy_relay_state(&mut state, Some(&recovered), false);
    assert_eq!(state.proxy_status, Status::Unavailable);
    assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());

    // B-F05: verify_bound_proxy_observation rejects ScanFailed / Historical / other client, accepts Current match.
    let bound_ep = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: upstream_port,
        protocol: ProxyProtocol::Mixed,
    };
    assert_eq!(
        super::verify_bound_proxy_observation(
            &stale_after_scan_failure,
            6,
            Some(&bound_ep),
            Some("client:clash-verge-rev:1111"),
        )
        .unwrap_err(),
        "proxyUnavailable"
    );
    assert_eq!(
        super::verify_bound_proxy_observation(
            &historical_snapshot,
            6,
            Some(&bound_ep),
            Some("client:clash-verge-rev:1111"),
        )
        .unwrap_err(),
        "proxyUnavailable"
    );
    assert_eq!(
        super::verify_bound_proxy_observation(
            &other_client_same_port,
            6,
            Some(&bound_ep),
            Some("client:clash-verge-rev:1111"),
        )
        .unwrap_err(),
        "activeChanged"
    );
    assert!(super::verify_bound_proxy_observation(
        &recovered,
        6,
        Some(&bound_ep),
        Some("client:clash-verge-rev:1111"),
    )
    .is_ok());

    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    if let Some(mut relay) = state.proxy_relay.take() {
        let _ = relay.close_until(deadline);
    }
    if let Some(mut relay) = state.ai_relay.take() {
        let _ = relay.close_until(deadline);
    }
    drop(upstream);
    drop(ai_upstream);
}

#[test]
fn remote_proxy_in_use_guard_is_conservative_for_paused_connecting_reconnecting_and_busy_store() {
    use super::{has_active_proxy_bridge, store, store_uses_local_proxy, Endpoint, Request, Store};

    let idle = Store::default();
    assert!(!store_uses_local_proxy(&idle));

    // Paused proxy lane still reserves the port and depends on the active proxy.
    let paused = Store {
        paused_proxy: Some(Endpoint {
            local: ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 7897,
                protocol: ProxyProtocol::Mixed,
            },
            remote_port: 17897,
        }),
        ..Store::default()
    };
    assert!(store_uses_local_proxy(&paused));

    // Connecting / interactive preparation state protects against auto-reselection.
    let mut connecting = Store::default();
    connecting.summary.status = Status::Connecting;
    assert!(store_uses_local_proxy(&connecting));

    let interactive = Store {
        interactive_connect: Some("attempt-1".into()),
        ..Store::default()
    };
    assert!(store_uses_local_proxy(&interactive));

    // Reconnecting session with proxy_port protects against auto-reselection.
    let reconnecting = Store {
        reconnect: Some(super::reconnect::Retry::new()),
        last_request: Some(Request {
            target_id: "manual|demo".into(),
            proxy_port: Some(17897),
            cc_port: None,
            cc_local_port: 15721,
            expected_revision: 1,
        }),
        ..Store::default()
    };
    assert!(store_uses_local_proxy(&reconnecting));

    // When the global StateStore mutex is currently held (busy), has_active_proxy_bridge()
    // MUST fail conservatively (return true) instead of falsely reporting idle.
    let _held = store().lock().unwrap();
    assert!(has_active_proxy_bridge());
}

#[test]
fn dr_t05_to_t21_dynamic_network_migration_lifecycle_concurrency_and_isolation() {
    let _serial = crate::desktop::updates::serialize_update_gate_test();
    use super::{
        authenticated_relay::{AuthenticatedRelay, RelayMode},
        migrate_network_upstream_with, reconcile_proxy_relay_state, Endpoint,
        NetworkMigrationState, RemoteTarget, RemoteTargetCompatibility, RemoteTargetSource,
        Request, SshAuthMethod, StateStore, Status,
    };
    use crate::features::proxy::{
        active, Confidence, ProxyCandidate, ProxyEndpoint, ProxyEndpointInspection, ProxyProtocol,
    };
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    fn spawn_http_echo_upstream(tag: &'static str) -> (u16, Arc<AtomicU64>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&hits);
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 1024];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let body = format!("tag={tag}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, hits)
    }

    fn http_get_through(port: u16) -> String {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    fn make_candidate(
        id: &str,
        name: &str,
        port: u16,
        protocol: ProxyProtocol,
        identity: Option<&str>,
    ) -> ProxyCandidate {
        ProxyCandidate {
            id: id.into(),
            client_name: Some(name.into()),
            icon_key: None,
            client_identity: identity.map(String::from),
            instance_id: Some(format!("inst-{id}")),
            process_name: Some(name.into()),
            pid: Some(1000 + u32::from(port % 100)),
            host: "127.0.0.1".into(),
            port,
            protocol,
            listening: true,
            source: Vec::new(),
            confidence: Confidence::High,
        }
    }

    let (port_a, hits_a) = spawn_http_echo_upstream("clash");
    let (port_b, hits_b) = spawn_http_echo_upstream("v2rayn");
    let (port_c, hits_c) = spawn_http_echo_upstream("v2rayn-port2");
    let (ai_port, _ai_hits) = spawn_http_echo_upstream("ai");

    let ep_a = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: port_a,
        protocol: ProxyProtocol::Http,
    };
    let ai_ep = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: ai_port,
        protocol: ProxyProtocol::Http,
    };
    let proxy_relay =
        AuthenticatedRelay::start(ep_a.clone(), RelayMode::General(ProxyProtocol::Http)).unwrap();
    let ai_relay = AuthenticatedRelay::start(ai_ep.clone(), RelayMode::AiHttp).unwrap();
    let stable_relay_port = proxy_relay.port();
    let stable_ai_port = ai_relay.port();
    let stable_ai_token = ai_relay.token();

    // Baseline traffic goes to Clash Verge upstream A
    assert!(http_get_through(stable_relay_port).ends_with("tag=clash"));
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);

    let isolated = StateStore::default();
    {
        let mut state = isolated.lock().unwrap();
        state.connection_generation = 42;
        state.child = Some(Box::new(DiscoveryTransport));
        state.target_fingerprint = Some("fp-linux-01".into());
        state.bound_proxy_client_identity = Some("client:clash-verge:1111".into());
        state.proxy_status = Status::Connected;
        state.cc_status = Status::Connected;
        state.summary.status = Status::Connected;
        state.summary.proxy_status = Some(Status::Connected);
        state.summary.cc_status = Some(Status::Connected);
        state.summary.active_proxy_revision = Some(10);
        state.summary.route_generation = Some(proxy_relay.route_generation());
        state.summary.target = Some(RemoteTarget {
            id: "manual|linux-dev".into(),
            display_name: "Linux Dev".into(),
            source: RemoteTargetSource::Manual,
            source_label: "Manual".into(),
            config_path: String::new(),
            ssh_alias: None,
            host: Some("10.0.0.50".into()),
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
        state.summary.proxy = Some(Endpoint {
            local: ep_a.clone(),
            remote_port: 17897,
        });
        state.summary.cc = Some(Endpoint {
            local: ai_ep.clone(),
            remote_port: 15721,
        });
        state.last_request = Some(Request {
            target_id: "manual|linux-dev".into(),
            proxy_port: Some(17897),
            cc_port: Some(15721),
            cc_local_port: ai_port,
            expected_revision: 10,
        });
        state.proxy_relay = Some(proxy_relay);
        state.ai_relay = Some(ai_relay);
    }

    let v2ray_cand = make_candidate(
        "cand-v2rayn",
        "v2rayN",
        port_b,
        ProxyProtocol::Http,
        Some("client:v2rayn:2222"),
    );

    // DR-T07 / DR-T09: Switching local proxy to v2rayN must NOT auto-takeover; it pauses
    // proxy_relay, leaves ai_relay enabled, and surfaces network_migration_candidate.
    {
        let mut state = isolated.lock().unwrap();
        let obs = active::ProxyObservation {
            context: active::ActiveProxyContext {
                selected_candidate_id: Some(v2ray_cand.id.clone()),
                candidate: Some(v2ray_cand.clone()),
                selection_source: active::SelectionSource::User,
                available: true,
                revision: 11,
                recovery_candidate: None,
                recovery_reason: None,
            },
            freshness: active::ObservationFreshness::Current,
        };
        reconcile_proxy_relay_state(&mut state, Some(&obs), true);
        assert_eq!(state.proxy_status, Status::Stale);
        assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
        assert!(state.ai_relay.as_ref().unwrap().is_enabled());
        let mig = state
            .summary
            .network_migration_candidate
            .as_ref()
            .expect("migration candidate surfaced");
        assert_eq!(mig.candidate_id, "cand-v2rayn");
        assert!(mig.protocol_compatible);
        assert!(!mig.same_client_identity);
        assert_eq!(mig.revision, 11);
    }

    let make_commit = |ctx: &active::ActiveProxyContext,
                       cand: &ProxyCandidate,
                       mutated: bool|
     -> active::MigrationSelectionCommit {
        active::MigrationSelectionCommit {
            context: ctx.clone(),
            candidate: cand.clone(),
            previous_candidate: None,
            previous_source: active::SelectionSource::User,
            mutated,
        }
    };

    // Confirmed flag is mandatory
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-v2rayn".into(),
            11,
            false,
            Duration::from_secs(2),
            || unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
            |_, _, _| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap_err(),
        "confirmationRequired"
    );

    // DR-T10: Stale revision rejected cleanly
    let v2ray_ctx = active::ActiveProxyContext {
        selected_candidate_id: Some(v2ray_cand.id.clone()),
        candidate: Some(v2ray_cand.clone()),
        selection_source: active::SelectionSource::User,
        available: true,
        revision: 11,
        recovery_candidate: None,
        recovery_reason: None,
    };
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-v2rayn".into(),
            999,
            true,
            Duration::from_secs(2),
            || Ok((v2ray_ctx.clone(), vec![v2ray_cand.clone()], 1)),
            |_| unreachable!(),
            |_| unreachable!(),
            |_, _, _| unreachable!(),
            |_| Ok("fp-linux-01".into()),
        )
        .unwrap_err(),
        "activeChanged"
    );

    // DR-T08: Incompatible protocol (Http -> Socks5) rejected pre-drain
    let socks_cand = make_candidate(
        "cand-socks",
        "SocksClient",
        port_b,
        ProxyProtocol::Socks5,
        Some("client:socks:3333"),
    );
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-socks".into(),
            11,
            true,
            Duration::from_secs(2),
            || Ok((v2ray_ctx.clone(), vec![socks_cand.clone()], 1)),
            |_| unreachable!(),
            |_| unreachable!(),
            |_, _, _| unreachable!(),
            |_| Ok("fp-linux-01".into()),
        )
        .unwrap_err(),
        "proxyProtocolIncompatible"
    );

    // DR-T08: Fake Mixed label whose live probe detects Socks5 while bound is Http -> rejected!
    let fake_mixed = make_candidate(
        "cand-fake-mixed",
        "FakeMixed",
        port_b,
        ProxyProtocol::Mixed,
        Some("client:fake:4444"),
    );
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-fake-mixed".into(),
            11,
            true,
            Duration::from_secs(2),
            || Ok((v2ray_ctx.clone(), vec![fake_mixed.clone()], 1)),
            |_| {
                Ok(ProxyEndpointInspection {
                    listening: true,
                    detected_protocol: ProxyProtocol::Socks5,
                    protocol_matches: false,
                })
            },
            |_| unreachable!(),
            |_, _, _| unreachable!(),
            |_| Ok("fp-linux-01".into()),
        )
        .unwrap_err(),
        "proxyProtocolIncompatible"
    );

    // DR-T13: Single-flight blocks overlapping migration attempt
    {
        isolated.lock().unwrap().migration_in_flight = Some(777);
    }
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-v2rayn".into(),
            11,
            true,
            Duration::from_secs(2),
            || unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
            |_, _, _| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap_err(),
        "migrationInProgress"
    );
    {
        isolated.lock().unwrap().migration_in_flight = None;
    }

    // DR-T07 / DR-T18 / DR-T20 / DR-T21: Confirmed hot switch Clash Verge -> v2rayN
    let migrated = migrate_network_upstream_with(
        &isolated,
        "cand-v2rayn".into(),
        11,
        true,
        Duration::from_secs(2),
        || Ok((v2ray_ctx.clone(), vec![v2ray_cand.clone()], 2)),
        |_| {
            Ok(ProxyEndpointInspection {
                listening: true,
                detected_protocol: ProxyProtocol::Http,
                protocol_matches: true,
            })
        },
        |exp| {
            assert_eq!(exp.expected_scan_seq, 2);
            assert_eq!(exp.expected_endpoint.port, port_b);
            Ok(make_commit(&v2ray_ctx, &v2ray_cand, true))
        },
        |_, _, _| unreachable!(),
        |_| Ok("fp-linux-01".into()),
    )
    .expect("Clash Verge -> v2rayN hot switch succeeds");

    assert_eq!(migrated.proxy.as_ref().unwrap().remote_port, 17897);
    assert_eq!(migrated.proxy.as_ref().unwrap().local.port, port_b);
    assert_eq!(migrated.active_proxy_revision, Some(11));
    assert!(migrated.route_generation.unwrap() > 1);
    assert_eq!(
        migrated.network_migration_state,
        Some(NetworkMigrationState::Idle)
    );
    assert!(migrated.network_migration_candidate.is_none());
    {
        let state = isolated.lock().unwrap();
        // Stable local Relay port, SSH transport, and independent AI lane remain UNCHANGED!
        assert_eq!(
            state.proxy_relay.as_ref().unwrap().port(),
            stable_relay_port
        );
        assert_eq!(state.ai_relay.as_ref().unwrap().port(), stable_ai_port);
        assert_eq!(*state.ai_relay.as_ref().unwrap().token(), *stable_ai_token);
        assert_eq!(state.cc_status, Status::Connected);
        assert_eq!(state.last_request.as_ref().unwrap().expected_revision, 11);
        assert_eq!(
            state.bound_proxy_client_identity.as_deref(),
            Some("client:v2rayn:2222")
        );
    }
    // Live HTTP request over the EXACT SAME Relay port now hits v2rayN (B), zero hits on Clash (A)!
    assert!(http_get_through(stable_relay_port).ends_with("tag=v2rayn"));
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);

    // DR-T06: Same client port change (v2rayN port_b -> port_c) keeps Relay port & remote_port stable
    let v2ray_port2 = make_candidate(
        "cand-v2rayn-p2",
        "v2rayN",
        port_c,
        ProxyProtocol::Http,
        Some("client:v2rayn:2222"),
    );
    let v2ray_p2_ctx = active::ActiveProxyContext {
        selected_candidate_id: Some(v2ray_port2.id.clone()),
        candidate: Some(v2ray_port2.clone()),
        selection_source: active::SelectionSource::User,
        available: true,
        revision: 12,
        recovery_candidate: None,
        recovery_reason: None,
    };
    let migrated2 = migrate_network_upstream_with(
        &isolated,
        "cand-v2rayn-p2".into(),
        12,
        true,
        Duration::from_secs(2),
        || Ok((v2ray_p2_ctx.clone(), vec![v2ray_port2.clone()], 3)),
        |_| {
            Ok(ProxyEndpointInspection {
                listening: true,
                detected_protocol: ProxyProtocol::Http,
                protocol_matches: true,
            })
        },
        |_| Ok(make_commit(&v2ray_p2_ctx, &v2ray_port2, true)),
        |_, _, _| unreachable!(),
        |_| Ok("fp-linux-01".into()),
    )
    .expect("same-client port migration succeeds");
    assert_eq!(migrated2.proxy.as_ref().unwrap().remote_port, 17897);
    assert_eq!(migrated2.proxy.as_ref().unwrap().local.port, port_c);
    assert!(http_get_through(stable_relay_port).ends_with("tag=v2rayn-port2"));
    assert_eq!(hits_c.load(Ordering::SeqCst), 1);

    // C-F06 (R21): Candidate replaced between Phase 2 & Phase 4 triggers activeChanged + rollback!
    let rollback_called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rollback_ref = Arc::clone(&rollback_called);
    let mut drifted_cand = v2ray_cand.clone();
    drifted_cand.client_identity = Some("client:imposter:9999".into());
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-v2rayn".into(),
            12,
            true,
            Duration::from_secs(2),
            || Ok((v2ray_p2_ctx.clone(), vec![v2ray_cand.clone()], 4)),
            |_| {
                Ok(ProxyEndpointInspection {
                    listening: true,
                    detected_protocol: ProxyProtocol::Http,
                    protocol_matches: true,
                })
            },
            |_| Ok(make_commit(&v2ray_ctx, &drifted_cand, true)),
            move |rev, _, _| {
                assert_eq!(rev, 11);
                rollback_ref.fetch_add(1, Ordering::SeqCst);
            },
            |_| Ok("fp-linux-01".into()),
        )
        .unwrap_err(),
        "activeChanged"
    );
    assert_eq!(
        rollback_called.load(Ordering::SeqCst),
        1,
        "drifted Phase-4 candidate must roll back ActiveProxyStore mutation"
    );

    // C-F07 (R24/R25/R27): Linux refresh/reconcile MUST NEVER reopen CleanupIncomplete!
    {
        // Re-enable paused relay after the drifted-candidate abort, then force drain timeout.
        isolated
            .lock()
            .unwrap()
            .proxy_relay
            .as_ref()
            .unwrap()
            .set_enabled(true);
        let held_guard = isolated
            .lock()
            .unwrap()
            .proxy_relay
            .as_ref()
            .unwrap()
            .hold_test_connection();
        assert_eq!(
            migrate_network_upstream_with(
                &isolated,
                "cand-v2rayn".into(),
                12,
                true,
                Duration::ZERO,
                || Ok((v2ray_p2_ctx.clone(), vec![v2ray_cand.clone()], 5)),
                |_| {
                    Ok(ProxyEndpointInspection {
                        listening: true,
                        detected_protocol: ProxyProtocol::Http,
                        protocol_matches: true,
                    })
                },
                |_| panic!("must NEVER mutate ActiveProxyStore when drain fails"),
                |_, _, _| unreachable!(),
                |_| Ok("fp-linux-01".into()),
            )
            .unwrap_err(),
            "relayCleanupPending"
        );
        // Repeated reconcile_proxy_relay_state with matching live proxy MUST stay CleanupIncomplete!
        {
            let mut state = isolated.lock().unwrap();
            let current_obs = active::ProxyObservation {
                context: v2ray_p2_ctx.clone(),
                freshness: active::ObservationFreshness::Current,
            };
            for _ in 0..3 {
                reconcile_proxy_relay_state(&mut state, Some(&current_obs), true);
                assert_eq!(
                    state.network_migration_state,
                    NetworkMigrationState::CleanupIncomplete
                );
                assert_eq!(state.proxy_status, Status::Unavailable);
                assert!(!state.proxy_relay.as_ref().unwrap().is_enabled());
            }
        }
        // Drop held connection -> next reconcile transitions CleanupIncomplete -> Paused -> Idle!
        drop(held_guard);
        {
            let mut state = isolated.lock().unwrap();
            let current_obs = active::ProxyObservation {
                context: v2ray_p2_ctx.clone(),
                freshness: active::ObservationFreshness::Current,
            };
            reconcile_proxy_relay_state(&mut state, Some(&current_obs), true);
            assert_eq!(state.network_migration_state, NetworkMigrationState::Idle);
            assert_eq!(state.proxy_status, Status::Connected);
            assert!(state.proxy_relay.as_ref().unwrap().is_enabled());
        }
    }

    // DR-T14 + C-F06 (R20): Generation change (disconnect/switch device) mid-migration
    // cancels stale attempt and MUST NEVER call commit_selection on ActiveProxyStore!
    assert_eq!(
        migrate_network_upstream_with(
            &isolated,
            "cand-v2rayn".into(),
            12,
            true,
            Duration::from_secs(2),
            || {
                // Simulate disconnect / generation bump while discovery runs outside Store lock!
                isolated.lock().unwrap().connection_generation += 1;
                Ok((v2ray_p2_ctx.clone(), vec![v2ray_cand.clone()], 6))
            },
            |_| {
                Ok(ProxyEndpointInspection {
                    listening: true,
                    detected_protocol: ProxyProtocol::Http,
                    protocol_matches: true,
                })
            },
            |_| panic!("C-F06: must NEVER mutate ActiveProxyStore after mid-migration disconnect"),
            |_, _, _| unreachable!(),
            |_| Ok("fp-linux-01".into()),
        )
        .unwrap_err(),
        "operationCancelled"
    );

    // DR-T18: AI-only session rejects network migration cleanly
    let ai_only = StateStore::default();
    {
        let mut s = ai_only.lock().unwrap();
        s.child = Some(Box::new(DiscoveryTransport));
        s.summary.proxy = None;
        s.summary.cc = Some(Endpoint {
            local: ai_ep,
            remote_port: 15721,
        });
    }
    assert_eq!(
        migrate_network_upstream_with(
            &ai_only,
            "cand-v2rayn".into(),
            11,
            true,
            Duration::from_secs(2),
            || unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
            |_, _, _| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap_err(),
        "bridgeUnavailable"
    );
}

/// C-R06 (T18 + T19 + T20 + T21 + T23 + T24 + T25): Deterministic barrier/channel
/// race proofs across Phase-2/Phase-4 candidate CAS, atomic cross-Store
/// `ActiveProxyStore -> Session::connections` commit & rollback exclusion,
/// mid-migration disconnect/revocation, stable ingress/AI isolation, and
/// update-install exclusion gate (ZERO sleep guessing).
#[test]
fn c_r06_deterministic_barrier_races_across_cas_publish_disconnect_rollback_and_update_gate() {
    use super::{
        authenticated_relay::{AuthenticatedRelay, RelayMode},
        migrate_network_upstream_with_tx, Endpoint, NetworkMigrationState, RemoteTarget,
        RemoteTargetCompatibility, RemoteTargetSource, Request, SshAuthMethod, StateStore, Status,
    };
    use crate::desktop::updates;
    use crate::features::proxy::{
        active::{MigrationTransactionError, SelectionSource, TestActiveProxyStore},
        Confidence, ProxyCandidate, ProxyEndpoint, ProxyEndpointInspection, ProxyProtocol,
    };
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc, Arc, Barrier,
        },
        thread,
        time::Duration,
    };

    fn spawn_tagged_upstream(tag: &'static str) -> (u16, Arc<AtomicU64>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&hits);
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 1024];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let body = format!("tag={tag}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, hits)
    }

    fn try_http_get(port: u16) -> String {
        let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
            return String::new();
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n");
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    fn make_cand(id: &str, name: &str, port: u16, protocol: ProxyProtocol) -> ProxyCandidate {
        ProxyCandidate {
            id: id.into(),
            client_name: Some(name.into()),
            icon_key: None,
            client_identity: Some(format!("client:{id}")),
            instance_id: Some(format!("inst:{id}:{port}")),
            process_name: Some(name.into()),
            pid: Some(2000 + u32::from(port % 100)),
            host: "127.0.0.1".into(),
            port,
            protocol,
            listening: true,
            source: Vec::new(),
            confidence: Confidence::High,
        }
    }

    let (port_a, hits_a) = spawn_tagged_upstream("A");
    let (port_b, hits_b) = spawn_tagged_upstream("B");
    let (port_c, hits_c) = spawn_tagged_upstream("C");
    let (port_ai, _hits_ai) = spawn_tagged_upstream("AI");

    let cand_a = make_cand("cand-a", "Clash Verge", port_a, ProxyProtocol::Http);
    let cand_b = make_cand("cand-b", "v2rayN", port_b, ProxyProtocol::Mixed);
    let cand_c = make_cand("cand-c", "FlClash", port_c, ProxyProtocol::Http);

    let (raw_proxy_store, init_ctx, _init_seq) = TestActiveProxyStore::new_with_scan(
        vec![cand_a.clone(), cand_b.clone(), cand_c.clone()],
        "cand-a",
        SelectionSource::Auto,
    );
    let proxy_store = Arc::new(raw_proxy_store);

    let ep_a = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: port_a,
        protocol: ProxyProtocol::Http,
    };
    let ep_ai = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: port_ai,
        protocol: ProxyProtocol::Http,
    };
    let relay = AuthenticatedRelay::start(ep_a.clone(), RelayMode::General(ProxyProtocol::Http))
        .expect("start general relay");
    let ai_relay = AuthenticatedRelay::start(ep_ai.clone(), RelayMode::AiHttp)
        .expect("start independent ai relay");
    let stable_ingress = relay.port();
    let stable_ai_ingress = ai_relay.port();

    let state_store = Arc::new(StateStore::default());
    {
        let mut s = state_store.lock().unwrap();
        s.connection_generation = 7;
        s.child = Some(Box::new(DiscoveryTransport));
        s.proxy_relay = Some(relay);
        s.ai_relay = Some(ai_relay);
        s.target_fingerprint = Some("fp-cr06".into());
        s.bound_proxy_client_identity = cand_a.client_identity.clone();
        s.proxy_status = Status::Connected;
        s.cc_status = Status::Connected;
        s.summary.status = Status::Connected;
        s.summary.proxy_status = Some(Status::Connected);
        s.summary.cc_status = Some(Status::Connected);
        s.summary.active_proxy_revision = Some(init_ctx.revision);
        s.summary.target = Some(RemoteTarget {
            id: "manual|cr06".into(),
            display_name: "cr06-linux".into(),
            source: RemoteTargetSource::Manual,
            source_label: "Manual".into(),
            config_path: String::new(),
            ssh_alias: None,
            host: Some("cr06.example".into()),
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
            local: ep_a.clone(),
            remote_port: 17890,
        });
        s.summary.cc = Some(Endpoint {
            local: ep_ai.clone(),
            remote_port: 15721,
        });
        s.last_request = Some(Request {
            target_id: "manual|cr06".into(),
            proxy_port: Some(17890),
            cc_port: Some(15721),
            cc_local_port: port_ai,
            expected_revision: init_ctx.revision,
        });
    }

    assert!(try_http_get(stable_ingress).contains("tag=A"));
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);

    // T18: Candidate changes BEFORE Phase-4 CAS -> rejects `activeChanged`, keeps newer selection C,
    // and leaves Relay closed so ZERO traffic ever routes to stale candidate B!
    {
        let entered_probe = Arc::new(Barrier::new(2));
        let proceed_to_cas = Arc::new(Barrier::new(2));
        let s_mig = Arc::clone(&state_store);
        let p_mig = Arc::clone(&proxy_store);
        let b_in = Arc::clone(&entered_probe);
        let b_go = Arc::clone(&proceed_to_cas);
        let rev_before = proxy_store.snapshot_with_candidates_and_seq().0.revision;

        let handle = thread::spawn(move || {
            migrate_network_upstream_with_tx(
                &s_mig,
                "cand-b".into(),
                rev_before,
                true,
                Duration::from_secs(2),
                || Ok(p_mig.snapshot_with_candidates_and_seq()),
                |_| {
                    b_in.wait();
                    b_go.wait();
                    Ok(ProxyEndpointInspection {
                        listening: true,
                        detected_protocol: ProxyProtocol::Mixed,
                        protocol_matches: true,
                    })
                },
                |exp, publish| {
                    p_mig
                        .commit_transaction(exp, publish)
                        .map_err(|err| match err {
                            MigrationTransactionError::Selection(
                                crate::error::ProxyEnvError::ActiveProxyChanged,
                            ) => "activeChanged".into(),
                            MigrationTransactionError::Selection(_) => "proxyUnavailable".into(),
                            MigrationTransactionError::Publish(code) => code,
                        })
                },
                |_| Ok("fp-cr06".into()),
            )
        });

        entered_probe.wait();
        // Concurrent user switches ActiveProxyStore to C before Phase-4 CAS!
        let ctx_c = proxy_store.select_user(cand_c.clone());
        assert_eq!(ctx_c.selected_candidate_id.as_deref(), Some("cand-c"));
        proceed_to_cas.wait();

        assert_eq!(handle.join().unwrap().unwrap_err(), "activeChanged");
        // Newer selection C is untouched, Relay stays closed, ZERO traffic leaks to B!
        assert_eq!(
            proxy_store
                .snapshot_with_candidates_and_seq()
                .0
                .selected_candidate_id
                .as_deref(),
            Some("cand-c")
        );
        assert!(
            !try_http_get(stable_ingress).contains("tag="),
            "paused relay after CAS rejection must NEVER forward to stale upstream"
        );
        assert_eq!(hits_b.load(Ordering::SeqCst), 0);
        assert_eq!(
            state_store.lock().unwrap().network_migration_state,
            NetworkMigrationState::Paused
        );
    }

    // T19 + T24: Atomic cross-Store commit holds `ActiveProxyStore` continuously across CAS AND
    // `Session::connections` publication so concurrent `select`/`scan` CANNOT interleave between
    // them; compatible HTTP -> Mixed migration keeps ingress port, remote port, and AI lane intact!
    {
        // Re-apply fresh scan so C is current, then migrate cleanly from A -> B while proving lock exclusion.
        proxy_store.apply_fresh_scan(vec![cand_a.clone(), cand_b.clone(), cand_c.clone()]);
        let rev_curr = proxy_store.snapshot_with_candidates_and_seq().0.revision;

        let inside_tx = Arc::new(Barrier::new(2));
        let release_tx = Arc::new(Barrier::new(2));
        let s_mig = Arc::clone(&state_store);
        let p_mig = Arc::clone(&proxy_store);
        let b_tx = Arc::clone(&inside_tx);
        let b_rel = Arc::clone(&release_tx);

        let handle = thread::spawn(move || {
            migrate_network_upstream_with_tx(
                &s_mig,
                "cand-b".into(),
                rev_curr,
                true,
                Duration::from_secs(2),
                || Ok(p_mig.snapshot_with_candidates_and_seq()),
                |_| {
                    Ok(ProxyEndpointInspection {
                        listening: true,
                        detected_protocol: ProxyProtocol::Mixed,
                        protocol_matches: true,
                    })
                },
                |exp, publish| {
                    p_mig
                        .commit_transaction(exp, |commit| {
                            // Inside ActiveProxyStore lock right between CAS and Relay publish!
                            b_tx.wait();
                            b_rel.wait();
                            publish(commit)
                        })
                        .map_err(|err| match err {
                            MigrationTransactionError::Selection(
                                crate::error::ProxyEnvError::ActiveProxyChanged,
                            ) => "activeChanged".into(),
                            MigrationTransactionError::Selection(_) => "proxyUnavailable".into(),
                            MigrationTransactionError::Publish(code) => code,
                        })
                },
                |_| Ok("fp-cr06".into()),
            )
        });

        inside_tx.wait();
        // Deterministic proof: while migration is between CAS and Relay publish, ActiveProxyStore
        // mutex IS HELD — no concurrent user selection or scan can interleave!
        assert!(
            proxy_store.try_select_user(cand_c.clone()).is_err(),
            "ActiveProxyStore lock MUST remain held continuously until Relay publish completes"
        );
        // Spawn a contending writer that blocks on ActiveProxyStore until atomic commit completes.
        let p_contender = Arc::clone(&proxy_store);
        let cand_c_contender = cand_c.clone();
        let (tx_done, rx_done) = mpsc::channel();
        let contender = thread::spawn(move || {
            let ctx = p_contender.select_user(cand_c_contender);
            let _ = tx_done.send(ctx.revision);
        });
        assert!(
            rx_done.try_recv().is_err(),
            "contending writer must block until cross-Store transaction completes"
        );
        release_tx.wait();

        let summary = handle
            .join()
            .unwrap()
            .expect("atomic HTTP->Mixed migration");
        let contender_rev = rx_done
            .recv_timeout(Duration::from_secs(2))
            .expect("contender finishes strictly after transaction");
        contender.join().unwrap();

        // Contender strictly linearized AFTER our committed revision!
        assert!(contender_rev > summary.active_proxy_revision.unwrap());
        // T24: Stable ingress port, remote port, and independent AI relay are unchanged!
        {
            let s = state_store.lock().unwrap();
            assert_eq!(s.proxy_relay.as_ref().unwrap().port(), stable_ingress);
            assert_eq!(s.ai_relay.as_ref().unwrap().port(), stable_ai_ingress);
            assert!(s.ai_relay.as_ref().unwrap().is_running());
            assert_eq!(s.summary.proxy.as_ref().unwrap().remote_port, 17890);
            assert_eq!(s.summary.cc.as_ref().unwrap().remote_port, 15721);
        }
        assert!(try_http_get(stable_ingress).contains("tag=B"));
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);
    }

    // T19b + T23: Publish failure inside atomic transaction rolls back ActiveProxyStore INSIDE the
    // same mutex critical section before any contender can observe the uncommitted state, and
    // leaves Relay closed (`CleanupIncomplete` if a held connection failed to drain).
    {
        proxy_store.apply_fresh_scan(vec![cand_a.clone(), cand_b.clone(), cand_c.clone()]);
        let rev_before = proxy_store.snapshot_with_candidates_and_seq().0.revision;
        let held = state_store
            .lock()
            .unwrap()
            .proxy_relay
            .as_ref()
            .unwrap()
            .hold_test_connection();
        let err = migrate_network_upstream_with_tx(
            &state_store,
            "cand-b".into(),
            rev_before,
            true,
            Duration::ZERO,
            || Ok(proxy_store.snapshot_with_candidates_and_seq()),
            |_| {
                Ok(ProxyEndpointInspection {
                    listening: true,
                    detected_protocol: ProxyProtocol::Mixed,
                    protocol_matches: true,
                })
            },
            |_, _| panic!("must not even enter ActiveProxyStore transaction when drain timed out"),
            |_| Ok("fp-cr06".into()),
        )
        .unwrap_err();
        assert_eq!(err, "relayCleanupPending");
        // Gate stays CleanupIncomplete & closed; set_enabled(true) cannot reopen!
        {
            let s = state_store.lock().unwrap();
            let r = s.proxy_relay.as_ref().unwrap();
            r.set_enabled(true);
            assert!(r.gate_state().is_cleanup_incomplete());
            assert!(!r.is_enabled());
        }
        drop(held);
        let drain_deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut drained = false;
        while std::time::Instant::now() < drain_deadline {
            if state_store
                .lock()
                .unwrap()
                .proxy_relay
                .as_ref()
                .unwrap()
                .recheck_cleanup_drained()
            {
                drained = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            drained,
            "relay must transition CleanupIncomplete -> Paused once all tracked connections exit"
        );
    }

    // T25: Deterministic bidirectional exclusion between `updates::prepare_update_install`
    // and in-flight `migrate_network_upstream_with_tx`!
    {
        let _serial = updates::serialize_update_gate_test();
        proxy_store.apply_fresh_scan(vec![cand_a.clone(), cand_b.clone(), cand_c.clone()]);
        let rev_curr = proxy_store.snapshot_with_candidates_and_seq().0.revision;

        // 1) Active migration holds `bridge_operation()` -> `prepare_update_install` MUST return `updateBusy`!
        let in_mig = Arc::new(Barrier::new(2));
        let release_mig = Arc::new(Barrier::new(2));
        let s_mig = Arc::clone(&state_store);
        let p_mig = Arc::clone(&proxy_store);
        let b_in = Arc::clone(&in_mig);
        let b_rel = Arc::clone(&release_mig);
        let handle = thread::spawn(move || {
            migrate_network_upstream_with_tx(
                &s_mig,
                "cand-b".into(),
                rev_curr,
                true,
                Duration::from_secs(2),
                || {
                    b_in.wait();
                    b_rel.wait();
                    Ok(p_mig.snapshot_with_candidates_and_seq())
                },
                |_| {
                    Ok(ProxyEndpointInspection {
                        listening: true,
                        detected_protocol: ProxyProtocol::Mixed,
                        protocol_matches: true,
                    })
                },
                |exp, publish| {
                    p_mig
                        .commit_transaction(exp, publish)
                        .map_err(|err| match err {
                            MigrationTransactionError::Selection(_) => "activeChanged".into(),
                            MigrationTransactionError::Publish(code) => code,
                        })
                },
                |_| Ok("fp-cr06".into()),
            )
        });
        in_mig.wait();
        assert_eq!(
            updates::prepare_update_install(true).unwrap_err(),
            "updateBusy"
        );
        release_mig.wait();
        handle
            .join()
            .unwrap()
            .expect("migration succeeds after update gate check");

        // 2) Active update lease blocks new migration with `updateInProgress` BEFORE Phase 1!
        let lease = updates::acquire_test_update_lease_when_idle(true)
            .expect("acquire update lease when idle");
        let blocked_err = migrate_network_upstream_with_tx(
            &state_store,
            "cand-b".into(),
            rev_curr + 1,
            true,
            Duration::from_secs(2),
            || panic!("must reject updateInProgress before discovery"),
            |_| unreachable!(),
            |_, _| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap_err();
        let _ = updates::release_update_install(lease);
        assert_eq!(blocked_err, "updateInProgress");
    }

    // T20: Revocation mid-migration aborts Phase-4 commit, rolls back ActiveProxyStore atomically,
    // and keeps revoked Relay permanently closed!
    {
        proxy_store.apply_fresh_scan(vec![cand_a.clone(), cand_b.clone(), cand_c.clone()]);
        let rev_curr = proxy_store.snapshot_with_candidates_and_seq().0.revision;
        let pre_rev = Arc::new(Barrier::new(2));
        let post_rev = Arc::new(Barrier::new(2));
        let s_mig = Arc::clone(&state_store);
        let p_mig = Arc::clone(&proxy_store);
        let b_pre = Arc::clone(&pre_rev);
        let b_post = Arc::clone(&post_rev);
        let handle = thread::spawn(move || {
            migrate_network_upstream_with_tx(
                &s_mig,
                "cand-b".into(),
                rev_curr,
                true,
                Duration::from_secs(2),
                || Ok(p_mig.snapshot_with_candidates_and_seq()),
                |_| {
                    b_pre.wait();
                    b_post.wait();
                    Ok(ProxyEndpointInspection {
                        listening: true,
                        detected_protocol: ProxyProtocol::Mixed,
                        protocol_matches: true,
                    })
                },
                |exp, publish| {
                    p_mig
                        .commit_transaction(exp, publish)
                        .map_err(|err| match err {
                            MigrationTransactionError::Selection(_) => "activeChanged".into(),
                            MigrationTransactionError::Publish(code) => code,
                        })
                },
                |_| Ok("fp-cr06".into()),
            )
        });
        pre_rev.wait();
        // Revoke active relay mid-migration!
        state_store
            .lock()
            .unwrap()
            .proxy_relay
            .as_ref()
            .unwrap()
            .revoke();
        post_rev.wait();

        assert_eq!(handle.join().unwrap().unwrap_err(), "relayUnavailable");
        assert!(
            !try_http_get(stable_ingress).contains("tag="),
            "revoked relay must stay permanently closed"
        );
        assert_eq!(hits_c.load(Ordering::SeqCst), 0);
    }
}
