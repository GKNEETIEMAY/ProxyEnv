use super::{
    acquire_active_write_permit_locked, base64, base64_bytes, cancel_tool_profile_sync,
    capability_ready, elapsed_ms, is_stopping, listening, lock, refresh, remote_request,
    session_ops::SessionOpKind, set_cached_profile, settings, ssh, store, sync_tool_states,
    tool_adapter, BridgeResult, ConfigPreview, DiagnosticState, ErrorCategory, EventAction,
    EventComponent, EventOutcome, LocalToolProfile, Pending, PendingConfigRecovery, Store,
    ToolVerificationResult,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Instant;

fn token_fingerprint(token: &str) -> String {
    let digest = hex::encode(Sha256::digest(token.as_bytes()));
    digest[..16].to_owned()
}

fn record_pending_recovery(
    state: &mut Store,
    target_id: &str,
    tool: tool_adapter::RemoteToolId,
    config_path: &str,
    reason: &str,
) {
    let entry = PendingConfigRecovery {
        target_id: target_id.to_owned(),
        tool,
        config_path: config_path.to_owned(),
        reason: reason.to_owned(),
        generation: state.connection_generation,
    };
    if let Some(existing) = state
        .pending_config_recoveries
        .iter_mut()
        .find(|item| item.target_id == target_id && item.tool == tool)
    {
        *existing = entry;
    } else {
        state.pending_config_recoveries.push(entry);
    }
    state.summary.pending_config_recoveries = (!state.pending_config_recoveries.is_empty())
        .then(|| state.pending_config_recoveries.clone());
}

fn clear_pending_recovery(state: &mut Store, target_id: &str, tool: tool_adapter::RemoteToolId) {
    state
        .pending_config_recoveries
        .retain(|item| !(item.target_id == target_id && item.tool == tool));
    state.summary.pending_config_recoveries = (!state.pending_config_recoveries.is_empty())
        .then(|| state.pending_config_recoveries.clone());
}

/// Lock-free production config preview: snapshots under brief Store lock, runs
/// local inspection and remote SSH preview OUTSIDE Store lock, then commits `pending`.
pub(super) fn config_preview_live(
    adapter: &'static dyn tool_adapter::RemoteToolAdapter,
) -> BridgeResult<ConfigPreview> {
    let (
        generation,
        target_id,
        expected_fingerprint,
        local_cc,
        port,
        session_token,
        ai_route_generation,
    ) = {
        let mut state = lock()?;
        refresh(&mut state);
        if state.recovery_in_flight || is_stopping() {
            return Err("restoreInProgress".into());
        }
        if state.profile_syncing.is_some() {
            return Err("configConflict".into());
        }
        if state.child.is_none() || state.summary.cc.is_none() {
            return Err("bridgeUnavailable".into());
        }
        if let Some(observation) = state
            .summary
            .tool_installations
            .iter()
            .find(|item| item.tool == adapter.id())
        {
            match observation.state {
                _ if observation.extension_state
                    == tool_adapter::RemoteToolInstallState::Installed => {}
                tool_adapter::RemoteToolInstallState::Missing => return Err("cliMissing".into()),
                tool_adapter::RemoteToolInstallState::Unsupported => {
                    return Err("cliUnsupported".into())
                }
                tool_adapter::RemoteToolInstallState::Broken => return Err("cliUnsupported".into()),
                tool_adapter::RemoteToolInstallState::Checking => {
                    return Err("stateUnavailable".into())
                }
                _ => {}
            }
        }
        let cc = state.summary.cc.clone().ok_or("ccUnavailable")?;
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone())
            .ok_or("invalidTarget")?;
        let expected_fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        let port = tool_adapter::VerifiedRemoteAiEndpoint::new(cc.remote_port)?.remote_port();
        let ai_relay = state.ai_relay.as_ref().ok_or("ccUnavailable")?;
        (
            state.connection_generation,
            target_id,
            expected_fingerprint,
            cc.local,
            port,
            ai_relay.token(),
            ai_relay.route_generation(),
        )
    };

    let local_profile = Some(LocalToolProfile::inspect(adapter.id()).map_err(
        |_| match adapter.id() {
            tool_adapter::RemoteToolId::Codex => "localCodexProfileInvalid",
            tool_adapter::RemoteToolId::Claude => "localClaudeProfileInvalid",
        },
    )?);
    if !local_profile
        .as_ref()
        .is_some_and(|profile| profile.routes_to(local_cc.port))
    {
        return Err("localRouteInactive".into());
    }
    let target_fingerprint = ssh::fingerprint(&target_id)?;
    if target_fingerprint != expected_fingerprint {
        return Err("sshConfigChanged".into());
    }
    if !listening(&local_cc) {
        return Err("ccUnavailable".into());
    }
    let value = ssh::remote(
        &target_id,
        remote_request(
            "preview",
            adapter,
            port,
            local_profile.as_ref(),
            Some(session_token.as_str()),
        ),
    )?;
    let remote_changed = value["remoteChanged"].as_bool() == Some(true);
    let hash = value["expectedHash"]
        .as_str()
        .ok_or("remoteFailed")?
        .to_string();
    let existing_config = value["configExists"].as_bool().ok_or("remoteFailed")?;
    let permission_hardening = value["permissionHardening"]
        .as_bool()
        .ok_or("remoteFailed")?;
    let previous_port = value["previousPort"].as_u64();
    let before = match value["previousPort"].as_u64() {
        Some(p) if (1024..=65535).contains(&p) => {
            adapter
                .preview(p as u16, value["remoteModel"].as_str())
                .content
        }
        None if value["previousPort"].is_null() => String::new(),
        _ => return Err("remoteFailed".into()),
    };
    let version = value["version"]
        .as_str()
        .filter(|s| s.len() < 32 && s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .ok_or("remoteFailed")?
        .to_owned();
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    if !adapter.detect(&version) {
        return Err("cliUnsupported".into());
    }
    let plan = adapter.preview(
        port,
        local_profile.as_ref().and_then(LocalToolProfile::model),
    );
    let preview = ConfigPreview {
        id: hex::encode(nonce),
        tool: adapter.id(),
        path: plan.path.into(),
        before,
        after: plan.content,
        version,
        launch: plan.launch.into(),
        alias: target_id.clone(),
        restore: false,
        existing_config,
        route_update: previous_port.is_some_and(|previous| previous != u64::from(port)),
        permission_hardening,
    };

    let mut state = lock()?;
    if is_stopping()
        || state.recovery_in_flight
        || state.connection_generation != generation
        || state.child.is_none()
        || state.target_fingerprint.as_deref() != Some(target_fingerprint.as_str())
    {
        return Err("bridgeUnavailable".into());
    }
    if remote_changed {
        if adapter.id() == tool_adapter::RemoteToolId::Codex {
            state.summary.codex_profile_state = settings::ProfileSyncState::RemoteChanged;
        } else if adapter.id() == tool_adapter::RemoteToolId::Claude {
            state.summary.claude_profile_state = settings::ProfileSyncState::RemoteChanged;
        }
    }
    state.pending = Some(Pending {
        preview: preview.clone(),
        hash,
        target_id,
        port,
        backup_hash: None,
        target_fingerprint,
        local_profile,
        connection_generation: generation,
        ai_route_generation,
        session_token_fingerprint: Some(token_fingerprint(session_token.as_str())),
    });
    Ok(preview)
}

/// Lock-free production config apply: validates pending + acquires a fenced
/// `SessionWritePermit` under brief Store lock, runs journal/SSH/readback
/// OUTSIDE Store lock, and commits only if the session generation is still active.
pub(super) fn config_apply_live(id: String) -> BridgeResult<()> {
    let (pending, permit, local_cc, session_token, rec_platform, rec_account, generation) = {
        let mut state = lock()?;
        refresh(&mut state);
        if state.recovery_in_flight || is_stopping() {
            return Err("restoreInProgress".into());
        }
        if state.child.is_none() {
            return Err("bridgeUnavailable".into());
        }
        let pending = state
            .pending
            .take()
            .filter(|p| p.preview.id == id && !p.preview.restore)
            .ok_or("configConflict")?;
        if state.connection_generation != pending.connection_generation {
            return Err("configConflict".into());
        }
        let cc = state.summary.cc.clone().ok_or("ccUnavailable")?;
        if cc.remote_port != pending.port {
            return Err("configConflict".into());
        }
        let ai_relay = state.ai_relay.as_ref().ok_or("ccUnavailable")?;
        if ai_relay.route_generation() != pending.ai_route_generation {
            return Err("configConflict".into());
        }
        let session_token = ai_relay.token();
        if pending.session_token_fingerprint.as_deref()
            != Some(token_fingerprint(session_token.as_str()).as_str())
        {
            return Err("configConflict".into());
        }
        let permit = acquire_active_write_permit_locked(&state, SessionOpKind::ConfigApply)?;
        let rec_platform = state.resolved_target_platform();
        let rec_account = state
            .summary
            .target
            .as_ref()
            .and_then(|t| t.user.clone())
            .unwrap_or_default();
        let generation = state.connection_generation;
        (
            pending,
            permit,
            cc.local,
            session_token,
            rec_platform,
            rec_account,
            generation,
        )
    };

    permit.check_active()?;
    if ssh::fingerprint(&pending.target_id)? != pending.target_fingerprint {
        return Err("sshConfigChanged".into());
    }
    if !listening(&local_cc) {
        return Err("ccUnavailable".into());
    }
    let adapter = tool_adapter::by_id(pending.preview.tool);

    // DF-A / DF-CLOSE-02: Persist pre-write snapshot & intent BEFORE any remote mutation.
    let now = super::recovery_now_secs();
    let rec_resource_id = format!("ai-config:{}", pending.preview.tool.as_str());
    let rec_scope = format!("{}:{}", pending.preview.tool.as_str(), pending.preview.path);
    let rec_before = if pending.preview.existing_config {
        super::recovery::OriginalValue::Known(format!("original:{}", pending.hash))
    } else {
        super::recovery::OriginalValue::Absent
    };
    let rec_journal = super::recovery::RecoveryJournal::open_default()?;
    rec_journal.record_intent(
        &pending.target_id,
        &pending.target_fingerprint,
        &rec_account,
        rec_platform,
        &pending.preview.id,
        generation,
        &rec_resource_id,
        super::recovery::ManagedResourceKind::AiToolConfig,
        &rec_scope,
        rec_before,
        &format!("managedRoute:pending:{}", pending.port),
        super::recovery::ResourceOwnership::ManagedBySession,
        Vec::new(),
        true,
        super::recovery::UndoAction::RestoreValue,
        Some(pending.preview.tool.as_str().to_owned()),
        None,
        now,
    )?;

    // Re-check write fence strictly before dispatching the remote write.
    permit.check_active()?;

    let applied = ssh::remote(
        &pending.target_id,
        json!({
            "operation":"apply",
            "tool":pending.preview.tool.as_str(),
            "port":pending.port,
            "expectedHash":pending.hash,
            "repairPermissions":pending.preview.permission_hardening,
            "profileModelBase64":pending.local_profile.as_ref().and_then(|profile| match profile { LocalToolProfile::Codex(profile) => Some(base64(&profile.model)), _ => None }),
            "profileCatalogBase64":pending.local_profile.as_ref().and_then(|profile| match profile { LocalToolProfile::Codex(profile) => Some(base64_bytes(&profile.catalog_bytes)), _ => None }),
            "profileSettingsBase64":pending.local_profile.as_ref().and_then(|profile| match profile { LocalToolProfile::Claude(profile) => Some(base64_bytes(&profile.settings_bytes)), _ => None }),
            "profileHash":pending.local_profile.as_ref().map(LocalToolProfile::hash),
            "sessionToken":session_token.as_str()
        }),
    )?;
    let applied_hash = applied["appliedHash"].as_str().ok_or("remoteFailed")?;
    let backup_hash = applied["backupHash"].as_str().ok_or("remoteFailed")?;
    let rollback = || {
        ssh::remote(
            &pending.target_id,
            json!({
                "operation":"restore",
                "tool":pending.preview.tool.as_str(),
                "expectedHash":applied_hash,
                "backupHash":backup_hash,
                "repairPermissions":pending.preview.permission_hardening
            }),
        )
    };
    let verified = match ssh::remote(
        &pending.target_id,
        remote_request(
            "preview",
            adapter,
            pending.port,
            pending.local_profile.as_ref(),
            Some(session_token.as_str()),
        ),
    ) {
        Ok(value) => value,
        Err(_) => {
            return Err(if rollback().is_ok() {
                "writeRolledBack"
            } else {
                if let Ok(mut state) = lock() {
                    if state.connection_generation == generation {
                        record_pending_recovery(
                            &mut state,
                            &pending.target_id,
                            pending.preview.tool,
                            &pending.preview.path,
                            "rollbackFailed",
                        );
                    }
                }
                "rollbackFailed"
            }
            .into());
        }
    };
    let profile_verified = pending
        .local_profile
        .as_ref()
        .is_none_or(|profile| verified["profileHash"].as_str() == Some(profile.hash()));
    if verified["configured"].as_bool() != Some(true)
        || verified["previousPort"].as_u64() != Some(u64::from(pending.port))
        || !profile_verified
    {
        return Err(if rollback().is_ok() {
            "writeRolledBack"
        } else {
            if let Ok(mut state) = lock() {
                if state.connection_generation == generation {
                    record_pending_recovery(
                        &mut state,
                        &pending.target_id,
                        pending.preview.tool,
                        &pending.preview.path,
                        "rollbackFailed",
                    );
                }
            }
            "rollbackFailed"
        }
        .into());
    }

    let applied_marker = format!("managedRoute:{applied_hash}");
    let applied_now = super::recovery_now_secs();
    // DF-CLOSE-02 (R-04): Never silently swallow journal persistence failures.
    let _updated_record = match rec_journal.mark_applied_with_backup(
        &pending.target_id,
        rec_platform,
        &rec_resource_id,
        &applied_marker,
        Some(backup_hash.to_owned()),
        applied_now,
    ) {
        Ok(record) => record,
        Err(journal_err) => {
            if let Ok(mut state) = lock() {
                if state.connection_generation == generation {
                    record_pending_recovery(
                        &mut state,
                        &pending.target_id,
                        pending.preview.tool,
                        &pending.preview.path,
                        "journalPersistFailed",
                    );
                }
            }
            return Err(journal_err);
        }
    };
    if let Ok(profile) = rec_journal.load_profile(&pending.target_id, rec_platform, applied_now) {
        super::record_verified_session_observation(
            &pending.target_id,
            &permit.binding().host_fingerprint,
            &permit.binding().account,
            rec_platform,
            generation,
            profile.revision,
            &rec_resource_id,
            Some(applied_marker),
            true,
            applied_now,
        );
    }

    let mut state = lock()?;
    if permit.is_cancelled() || state.connection_generation != generation || state.child.is_none() {
        return Err("operationCancelled".into());
    }
    clear_pending_recovery(&mut state, &pending.target_id, pending.preview.tool);
    tool_adapter::by_id(pending.preview.tool).apply(&mut state.summary);
    if let Some(profile) = pending.local_profile {
        let tool = pending.preview.tool;
        set_cached_profile(&mut state, Some(profile));
        if tool == tool_adapter::RemoteToolId::Codex {
            state.summary.codex_profile_state = settings::ProfileSyncState::Synced;
        } else {
            state.summary.claude_profile_state = settings::ProfileSyncState::Synced;
        }
    }
    state
        .disabled_tools
        .retain(|tool| *tool != pending.preview.tool);
    if let Some(relay) = state.ai_relay.as_ref() {
        let _ = relay.update_ai_tool_scope(pending.preview.tool, true);
    }
    sync_tool_states(&mut state.summary);
    Ok(())
}

#[cfg(test)]
pub(super) fn config_apply_locked(state: &mut Store, id: String) -> BridgeResult<()> {
    if state.recovery_in_flight || is_stopping() {
        return Err("restoreInProgress".into());
    }
    if state.child.is_none() {
        return Err("bridgeUnavailable".into());
    }
    let pending = state
        .pending
        .take()
        .filter(|p| p.preview.id == id && !p.preview.restore)
        .ok_or("configConflict")?;
    if state.connection_generation != pending.connection_generation {
        return Err("configConflict".into());
    }
    if state
        .summary
        .cc
        .as_ref()
        .map(|endpoint| endpoint.remote_port)
        != Some(pending.port)
    {
        return Err("configConflict".into());
    }
    if ssh::fingerprint(&pending.target_id)? != pending.target_fingerprint {
        return Err("sshConfigChanged".into());
    }
    if state
        .summary
        .cc
        .as_ref()
        .is_none_or(|e| !listening(&e.local))
    {
        return Err("ccUnavailable".into());
    }
    let ai_relay = state.ai_relay.as_ref().ok_or("ccUnavailable")?;
    if ai_relay.route_generation() != pending.ai_route_generation {
        return Err("configConflict".into());
    }
    let session_token = ai_relay.token();
    if pending.session_token_fingerprint.as_deref()
        != Some(token_fingerprint(session_token.as_str()).as_str())
    {
        return Err("configConflict".into());
    }
    Err("bridgeUnavailable".into())
}

pub fn config_restore_preview(target_id: String, tool: String) -> BridgeResult<ConfigPreview> {
    let adapter = tool_adapter::by_name(&tool)?;
    let (generation, ai_route_generation) = {
        let state = lock()?;
        if state.recovery_in_flight || is_stopping() {
            return Err("restoreInProgress".into());
        }
        if state.profile_syncing.is_some() {
            return Err("configConflict".into());
        }
        (
            state.connection_generation,
            state
                .ai_relay
                .as_ref()
                .map_or(0, |relay| relay.route_generation()),
        )
    };
    let target_fingerprint = ssh::fingerprint(&target_id)?;
    let value = ssh::remote(
        &target_id,
        json!({"operation":"restore-preview","tool":adapter.id().as_str()}),
    )?;
    let content = |key: &str| -> BridgeResult<String> {
        match value[key].as_u64() {
            Some(p) if (1024..=65535).contains(&p) => Ok(adapter.preview(p as u16, None).content),
            None if value[key].is_null() => Ok(String::new()),
            _ => Err("remoteFailed".into()),
        }
    };
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let preview = ConfigPreview {
        id: hex::encode(nonce),
        alias: target_id.clone(),
        tool: adapter.id(),
        restore: true,
        existing_config: value["originalExists"].as_bool().ok_or("remoteFailed")?,
        route_update: false,
        permission_hardening: value["permissionHardening"]
            .as_bool()
            .ok_or("remoteFailed")?,
        path: adapter.config_path().into(),
        before: content("previousPort")?,
        after: content("originalPort")?,
        version: String::new(),
        launch: String::new(),
    };
    let expected_hash = value["expectedHash"].as_str().ok_or("remoteFailed")?.into();
    let backup_hash = Some(value["backupHash"].as_str().ok_or("remoteFailed")?.into());
    let mut state = lock()?;
    if state.recovery_in_flight || is_stopping() || state.connection_generation != generation {
        return Err("restoreInProgress".into());
    }
    state.pending = Some(Pending {
        preview: preview.clone(),
        target_id,
        port: 25721,
        hash: expected_hash,
        backup_hash,
        target_fingerprint,
        local_profile: None,
        connection_generation: generation,
        ai_route_generation,
        session_token_fingerprint: None,
    });
    Ok(preview)
}

pub fn config_restore(id: String, confirmed: bool) -> BridgeResult<()> {
    if !confirmed {
        return Err("confirmationRequired".into());
    }
    let _operation = crate::desktop::updates::bridge_operation()?;
    let (pending, active_permit, _historical_guard, rec_platform, generation) = {
        let mut state = lock()?;
        if is_stopping() {
            return Err("bridgeUnavailable".into());
        }
        let pending = state
            .pending
            .take()
            .filter(|p| p.preview.id == id && p.preview.restore)
            .ok_or("configConflict")?;
        let is_active_target = state.has_active_transport()
            && state.summary.target.as_ref().map(|t| t.id.as_str())
                == Some(pending.target_id.as_str());
        let (active_permit, historical_guard) = if is_active_target {
            if state.recovery_in_flight {
                return Err("restoreInProgress".into());
            }
            (
                Some(acquire_active_write_permit_locked(
                    &state,
                    SessionOpKind::ConfigRestore,
                )?),
                None,
            )
        } else {
            (
                None,
                Some(
                    store()
                        .ops
                        .try_acquire_device_recovery(&pending.target_id)?,
                ),
            )
        };
        let rec_platform = if is_active_target {
            state.resolved_target_platform()
        } else {
            super::recovery::TargetPlatformKind::Linux
        };
        (
            pending,
            active_permit,
            historical_guard,
            rec_platform,
            state.connection_generation,
        )
    };

    if let Some(permit) = active_permit.as_ref() {
        permit.check_active()?;
    }
    if ssh::fingerprint(&pending.target_id)? != pending.target_fingerprint {
        return Err("sshConfigChanged".into());
    }
    if let Some(permit) = active_permit.as_ref() {
        permit.check_active()?;
    }
    if let Err(code) = ssh::remote(
        &pending.target_id,
        json!({
            "operation":"restore",
            "tool":pending.preview.tool.as_str(),
            "expectedHash":pending.hash,
            "backupHash":pending.backup_hash,
            "repairPermissions":pending.preview.permission_hardening
        }),
    ) {
        // Remote unreachable or external edit conflict -> retain CleanupPending
        // recovery record and never claim remote cleanup succeeded (D12).
        if let Ok(mut state) = lock() {
            if state.connection_generation == generation {
                record_pending_recovery(
                    &mut state,
                    &pending.target_id,
                    pending.preview.tool,
                    &pending.preview.path,
                    &code,
                );
            }
        }
        return Err(code);
    }
    let rec_journal = super::recovery::RecoveryJournal::open_default()?;
    let rec_resource_id = format!("ai-config:{}", pending.preview.tool.as_str());
    rec_journal.mark_restored(
        &pending.target_id,
        rec_platform,
        &rec_resource_id,
        super::recovery_now_secs(),
    )?;

    let mut state = lock()?;
    clear_pending_recovery(&mut state, &pending.target_id, pending.preview.tool);
    let permit_still_current = active_permit
        .as_ref()
        .is_none_or(|permit| !permit.is_cancelled())
        && state.connection_generation == generation;
    if permit_still_current
        && state.summary.target.as_ref().map(|target| &target.id) == Some(&pending.target_id)
    {
        cancel_tool_profile_sync(&mut state, pending.preview.tool);
        if !state.disabled_tools.contains(&pending.preview.tool) {
            state.disabled_tools.push(pending.preview.tool);
        }
        if let Some(relay) = state.ai_relay.as_ref() {
            let _ = relay.update_ai_tool_scope(pending.preview.tool, false);
        }
        tool_adapter::by_id(pending.preview.tool).restore(&mut state.summary);
        if pending.preview.tool == tool_adapter::RemoteToolId::Codex {
            state.local_codex_profile = None;
            state.summary.codex_profile_state = settings::ProfileSyncState::NotStarted;
        } else {
            state.local_claude_profile = None;
            state.summary.claude_profile_state = settings::ProfileSyncState::NotStarted;
        }
        sync_tool_states(&mut state.summary);
    }
    state.pending = None;
    Ok(())
}

pub(super) fn verify_tool_for_generation(
    tool: String,
    expected_generation: Option<u64>,
) -> BridgeResult<ToolVerificationResult> {
    let started = Instant::now();
    let adapter = tool_adapter::by_name(&tool)?;
    if !adapter.verification_supported() {
        return Err("toolVerificationUnsupported".into());
    }
    let (target_id, target_fingerprint, route_port, session_token, generation, ticket) = {
        let mut state = lock()?;
        if expected_generation.is_some_and(|expected| state.connection_generation != expected) {
            return Err("bridgeUnavailable".into());
        }
        refresh(&mut state);
        if !capability_ready(state.child.is_some(), state.summary.cc_status) {
            return Err("bridgeUnavailable".into());
        }
        if !adapter.configured(&state.summary) {
            return Err("toolNotConfigured".into());
        }
        if !adapter.inspect(&state.summary).verification_supported {
            return Err("toolVerificationUnsupported".into());
        }
        if state.summary.diagnostics.ai_route_verification.state == DiagnosticState::Testing {
            return Err("bridgeBusy".into());
        }
        let target_id = state
            .summary
            .target
            .as_ref()
            .map(|target| target.id.clone())
            .ok_or("invalidTarget")?;
        let fingerprint = state.target_fingerprint.clone().ok_or("sshConfigChanged")?;
        let route_port = state
            .summary
            .cc
            .as_ref()
            .map(|endpoint| endpoint.remote_port)
            .ok_or("bridgeUnavailable")?;
        let session_token = state
            .ai_relay
            .as_ref()
            .map(|relay| relay.token())
            .ok_or("bridgeUnavailable")?;
        if ssh::fingerprint(&target_id)? != fingerprint {
            return Err("sshConfigChanged".into());
        }
        adapter.verify(
            &mut state.summary,
            tool_adapter::RemoteToolVerification::VerifyPending,
        );
        sync_tool_states(&mut state.summary);
        let ticket = state.summary.diagnostics.ai_route_verification.begin();
        state.events.push(
            EventComponent::AiRoute,
            EventAction::ToolVerify,
            EventOutcome::Started,
            None,
            None,
        );
        (
            target_id,
            fingerprint,
            route_port,
            session_token,
            state.connection_generation,
            ticket,
        )
    };

    let result: BridgeResult<tool_adapter::RemoteToolVerification> = (|| {
        let value = ssh::remote(
            &target_id,
            json!({
                "operation":"tool-verify",
                "tool":adapter.id().as_str(),
                "port":route_port,
                "sessionToken":session_token.as_str()
            }),
        )?;
        let verification: tool_adapter::RemoteToolVerification =
            serde_json::from_value(value.get("verification").cloned().ok_or("remoteFailed")?)
                .map_err(|_| "remoteFailed")?;
        if matches!(
            verification,
            tool_adapter::RemoteToolVerification::NotConfigured
                | tool_adapter::RemoteToolVerification::VerifyPending
        ) {
            return Err("remoteFailed".into());
        }
        if ssh::fingerprint(&target_id)? != target_fingerprint {
            return Err("sshConfigChanged".into());
        }
        Ok(verification)
    })();

    let mut state = lock()?;
    refresh(&mut state);
    if !capability_ready(state.child.is_some(), state.summary.cc_status)
        || state.connection_generation != generation
        || state.summary.target.as_ref().map(|target| &target.id) != Some(&target_id)
        || state.target_fingerprint.as_ref() != Some(&target_fingerprint)
        || state
            .summary
            .cc
            .as_ref()
            .map(|endpoint| endpoint.remote_port)
            != Some(route_port)
        || state
            .ai_relay
            .as_ref()
            .is_none_or(|relay| *relay.token() != *session_token)
        || !state
            .summary
            .diagnostics
            .ai_route_verification
            .current(ticket)
        || !adapter.configured(&state.summary)
    {
        return Err("bridgeUnavailable".into());
    }
    use tool_adapter::RemoteToolVerification as V;
    let error = match &result {
        Ok(V::Verified) => None,
        Ok(V::AuthenticationRequired) => Some(ErrorCategory::Authentication),
        Ok(V::RouteUnavailable) => Some(ErrorCategory::Unavailable),
        Ok(V::TimedOut) => Some(ErrorCategory::Network),
        Ok(_) => Some(ErrorCategory::Unknown),
        Err(code) => Some(ErrorCategory::from_code(code)),
    };
    state
        .summary
        .diagnostics
        .ai_route_verification
        .finish(ticket, error, elapsed_ms(started));
    state.events.push(
        EventComponent::AiRoute,
        EventAction::ToolVerify,
        if error.is_none() {
            EventOutcome::Success
        } else {
            EventOutcome::Failed
        },
        error,
        Some(elapsed_ms(started)),
    );
    adapter.verify(
        &mut state.summary,
        result.as_ref().copied().unwrap_or(V::Failed),
    );
    sync_tool_states(&mut state.summary);
    let verification = result?;
    Ok(ToolVerificationResult {
        tool: adapter.id(),
        verification,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{
        proxy::{ProxyEndpoint, ProxyProtocol},
        remote_bridge::{
            authenticated_relay::{AuthenticatedRelay, RelayMode},
            project_report,
            ssh::ManagedSsh,
            Endpoint, Summary,
        },
    };
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    struct LiveSsh;
    impl ManagedSsh for LiveSsh {
        fn is_running(&mut self) -> BridgeResult<bool> {
            Ok(true)
        }
    }

    #[test]
    fn d_t23_provider_switch_on_same_cc_port_needs_zero_relay_or_config_rebuild() {
        let provider_stage = Arc::new(AtomicUsize::new(0));
        let stage_bg = Arc::clone(&provider_stage);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let cc_port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let provider = if stage_bg.load(Ordering::Acquire) == 0 {
                    "provider-alpha"
                } else {
                    "provider-beta"
                };
                let body = format!("{{\"provider\":\"{provider}\"}}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: cc_port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let ingress_before = relay.port();
        let gen_before = relay.route_generation();
        let session_id_before = relay.session_id().to_owned();
        let token = relay.token();

        let send = |tok: &str| {
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress_before)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            write!(
                s,
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {tok}\r\nContent-Length: 2\r\n\r\n{{}}"
            )
            .unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };

        assert!(send(token.as_str()).contains("provider-alpha"));
        // CC Switch switches upstream provider on the same port — zero Relay rebuild.
        provider_stage.store(1, Ordering::Release);
        assert!(send(token.as_str()).contains("provider-beta"));
        assert_eq!(relay.port(), ingress_before);
        assert_eq!(relay.route_generation(), gen_before);
        assert_eq!(relay.session_id(), session_id_before);
    }

    #[test]
    fn d_t30_and_d_t31_generation_drift_conflict_and_cleanup_pending_recovery() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let cc_port = listener.local_addr().unwrap().port();
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: cc_port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let tok_fp = token_fingerprint(relay.token().as_str());

        let mut state = Store {
            connection_generation: 3,
            child: Some(Box::new(LiveSsh)),
            summary: Summary {
                cc: Some(Endpoint {
                    local: ProxyEndpoint {
                        host: "127.0.0.1".into(),
                        port: cc_port,
                        protocol: ProxyProtocol::Http,
                    },
                    remote_port: 25721,
                }),
                ..Summary::default()
            },
            ai_relay: Some(relay),
            ..Store::default()
        };

        let make_pending = |id: &str, conn_gen: u64, route_gen: u64, fp: Option<String>| Pending {
            preview: ConfigPreview {
                id: id.into(),
                tool: tool_adapter::RemoteToolId::Codex,
                path: "~/.codex/config.toml".into(),
                before: String::new(),
                after: String::new(),
                version: "0.134.0".into(),
                launch: "codex".into(),
                alias: "manual|linux".into(),
                restore: false,
                existing_config: true,
                route_update: false,
                permission_hardening: false,
            },
            hash: "a".repeat(64),
            target_id: "manual|linux".into(),
            port: 25721,
            backup_hash: None,
            target_fingerprint: "fp-1".into(),
            local_profile: None,
            connection_generation: conn_gen,
            ai_route_generation: route_gen,
            session_token_fingerprint: fp,
        };

        // D-T30: Stale connection_generation after reconnect -> rejected as configConflict
        state.pending = Some(make_pending("p-old-gen", 2, 1, Some(tok_fp.clone())));
        assert_eq!(
            config_apply_locked(&mut state, "p-old-gen".into()).unwrap_err(),
            "configConflict"
        );

        // Stale remote port drift -> rejected as configConflict
        let mut wrong_port = make_pending("p-port", 3, 1, Some(tok_fp.clone()));
        wrong_port.port = 29999;
        state.pending = Some(wrong_port);
        assert_eq!(
            config_apply_locked(&mut state, "p-port".into()).unwrap_err(),
            "configConflict"
        );

        // D-T31: Unreachable/failed cleanup preserves per-tool CleanupPending record
        record_pending_recovery(
            &mut state,
            "manual|linux",
            tool_adapter::RemoteToolId::Codex,
            "~/.codex/config.toml",
            "sshFailed",
        );
        record_pending_recovery(
            &mut state,
            "manual|linux",
            tool_adapter::RemoteToolId::Claude,
            "~/.claude/settings.json",
            "configConflict",
        );
        assert_eq!(state.pending_config_recoveries.len(), 2);
        assert_eq!(
            state
                .summary
                .pending_config_recoveries
                .as_ref()
                .unwrap()
                .len(),
            2
        );

        // Clearing Codex recovery preserves Claude recovery cleanly.
        clear_pending_recovery(
            &mut state,
            "manual|linux",
            tool_adapter::RemoteToolId::Codex,
        );
        assert_eq!(state.pending_config_recoveries.len(), 1);
        assert_eq!(
            state.pending_config_recoveries[0].tool,
            tool_adapter::RemoteToolId::Claude
        );
        assert_eq!(state.pending_config_recoveries[0].reason, "configConflict");
    }

    #[test]
    fn d_t32_recreated_ai_lane_invalidates_old_token_and_never_leaks_secrets() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let cc_port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                if stream.read(&mut buf).unwrap_or(0) == 0 {
                    continue;
                }
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });

        let ep = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: cc_port,
            protocol: ProxyProtocol::Http,
        };
        let relay1 = AuthenticatedRelay::start(ep.clone(), RelayMode::AiHttp).unwrap();
        let old_token = relay1.token().to_string();
        relay1.revoke();
        drop(relay1);

        let relay2 = AuthenticatedRelay::start(ep, RelayMode::AiHttp).unwrap();
        let new_token = relay2.token().to_string();
        assert_ne!(old_token, new_token);

        // Old token against recreated AI lane -> 401 with ZERO upstream requests
        let mut s1 = TcpStream::connect((Ipv4Addr::LOCALHOST, relay2.port())).unwrap();
        s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(
            s1,
            "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {old_token}\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        let mut resp1 = String::new();
        let _ = s1.read_to_string(&mut resp1);
        assert!(resp1.starts_with("HTTP/1.1 401"), "{resp1}");
        assert!(!resp1.contains(&old_token));
        assert!(!resp1.contains(&new_token));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // New token works
        let mut s2 = TcpStream::connect((Ipv4Addr::LOCALHOST, relay2.port())).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(
            s2,
            "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {new_token}\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        let mut resp2 = String::new();
        let _ = s2.read_to_string(&mut resp2);
        assert!(resp2.starts_with("HTTP/1.1 200"), "{resp2}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Secret hygiene: serialized Summary, Report, and Events never contain tokens
        let mut state = Store {
            ai_relay: Some(relay2),
            ..Store::default()
        };
        record_pending_recovery(
            &mut state,
            "manual|linux",
            tool_adapter::RemoteToolId::Codex,
            "~/.codex/config.toml",
            "sshFailed",
        );
        let summary_json = serde_json::to_string(&state.summary).unwrap();
        let report_json = serde_json::to_string(&project_report(&state)).unwrap();
        for blob in [&summary_json, &report_json] {
            assert!(!blob.contains(&old_token));
            assert!(!blob.contains(&new_token));
        }
    }
}
