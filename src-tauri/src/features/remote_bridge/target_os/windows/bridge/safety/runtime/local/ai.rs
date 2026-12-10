mod tool_config;
pub(in super::super::super) use tool_config::ToolConfigApply;

use super::{cleanup_deadline, LocalRuntime, Phase, Task};
use crate::features::{
    proxy::{ProxyEndpoint, ProxyProtocol},
    remote_bridge::{
        ai_policy::{AiRoutePolicy, AiToolScope},
        authenticated_relay::{AiRouteMetadata, AuthenticatedRelay, RelayClose, RelayMode},
        cc_compatibility::{CcCompatibilityStatus, CcContractId, CcRouteMode},
        cc_service::{CcDetection, CcDetectionState, CcServiceState},
        target_os::WindowsAiState,
        BridgeResult,
    },
};
use std::{sync::Arc, time::Instant};

use crate::features::remote_bridge::target_os::windows_bridge::safety::{
    policy::ClockSample, WindowsBridgeInput,
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ServiceBinding {
    port: u16,
    revision: u64,
    instance_id: Option<String>,
    install_identity: Option<String>,
    contract_id: Option<CcContractId>,
}

impl ServiceBinding {
    fn recognized(service: &CcDetection) -> Option<Self> {
        let compat_ok = service
            .compatibility
            .is_none_or(|c| c == CcCompatibilityStatus::Compatible);
        let mode_ok = service.route_mode.is_none_or(|m| m == CcRouteMode::Routing);
        (service.state == CcDetectionState::Confirmed
            && service.service == CcServiceState::Recognized
            && service.local_port >= 1024
            && service.revision > 0
            && compat_ok
            && mode_ok)
            .then(|| Self {
                port: service.local_port,
                revision: service.revision,
                instance_id: service.instance_id.clone(),
                install_identity: service.install_identity.clone(),
                contract_id: service.contract_id,
            })
    }

    fn ai_metadata(&self) -> Option<AiRouteMetadata> {
        let contract_id = self.contract_id?;
        Some(AiRouteMetadata {
            instance_id: self.instance_id.clone(),
            install_identity: self.install_identity.clone(),
            cc_service_revision: self.revision,
            policy: AiRoutePolicy {
                contract_id,
                tool_scope: AiToolScope::all(),
            },
        })
    }
}

pub(in super::super::super) struct AiPreparation(Arc<ServiceBinding>);

pub(super) enum AiSession {
    Inactive(WindowsAiState),
    Preparing(Arc<ServiceBinding>),
    Prepared {
        binding: Arc<ServiceBinding>,
        relay: AuthenticatedRelay,
    },
    Retiring {
        relay: AuthenticatedRelay,
        target_state: WindowsAiState,
        last_report: RelayClose,
    },
}

impl Default for AiSession {
    fn default() -> Self {
        Self::Inactive(WindowsAiState::NotEnabled)
    }
}

impl AiSession {
    pub(super) fn state(&self) -> WindowsAiState {
        match self {
            Self::Inactive(state) => *state,
            Self::Preparing(_) => WindowsAiState::Preparing,
            Self::Prepared { .. } => WindowsAiState::Prepared,
            Self::Retiring { last_report, .. } if last_report.failed => {
                WindowsAiState::CleanupFailed
            }
            Self::Retiring { .. } => WindowsAiState::CleanupIncomplete,
        }
    }

    pub(super) fn recheck(&mut self, deadline: Instant) -> Option<RelayClose> {
        let Self::Retiring {
            relay,
            target_state,
            last_report,
        } = self
        else {
            return None;
        };
        let report = relay.close_until(deadline);
        *last_report = report;
        let resolved = *target_state;
        if report.complete() {
            *self = Self::Inactive(resolved);
        }
        Some(report)
    }

    pub(super) fn close(
        &mut self,
        state: WindowsAiState,
        deadline: Instant,
    ) -> (WindowsAiState, Option<RelayClose>) {
        if let Self::Retiring { target_state, .. } = self {
            if state == WindowsAiState::Invalidated {
                *target_state = WindowsAiState::Invalidated;
            }
            let report = self.recheck(deadline);
            return (self.state(), report);
        }
        let mut close_report = None;
        if let Self::Prepared { mut relay, .. } = std::mem::replace(self, Self::Inactive(state)) {
            let report = relay.close_until(deadline);
            close_report = Some(report);
            if !report.complete() {
                *self = Self::Retiring {
                    relay,
                    target_state: state,
                    last_report: report,
                };
            }
        }
        (self.state(), close_report)
    }
}

impl LocalRuntime<'_, '_> {
    pub(in super::super::super) fn prepare_ai(
        &mut self,
        task: &Task,
        current: WindowsBridgeInput<'_>,
        service: CcDetection,
        confirmed: bool,
        clock: impl FnMut() -> ClockSample,
    ) -> BridgeResult<AiPreparation> {
        if !self.runtime.owns(task) {
            return Err("windowsBridgeContextChanged".into());
        }
        if self.verified_endpoint.is_none() || !self.poll(task, current, clock) {
            return Err("bridgeUnavailable".into());
        }
        if matches!(
            self.ai.state(),
            WindowsAiState::Preparing
                | WindowsAiState::Prepared
                | WindowsAiState::CleanupIncomplete
                | WindowsAiState::CleanupFailed
        ) {
            return Err("bridgeBusy".into());
        }
        if !confirmed {
            self.ai
                .close(WindowsAiState::AwaitingAuthorization, cleanup_deadline());
            return Err("confirmationRequired".into());
        }
        let Some(binding) = ServiceBinding::recognized(&service) else {
            self.ai
                .close(WindowsAiState::Unavailable, cleanup_deadline());
            return Err("ccUnavailable".into());
        };
        let binding = Arc::new(binding);
        self.ai = AiSession::Preparing(Arc::clone(&binding));
        Ok(AiPreparation(binding))
    }

    // The detached coordinator is only driven by local fixtures. It keeps the
    // existing authenticated relay in its own lane and issues no route to SSH.
    pub(in super::super::super) fn finish_ai<'context>(
        &mut self,
        task: &Task,
        attempt: AiPreparation,
        current: impl Fn() -> WindowsBridgeInput<'context>,
        mut service: impl FnMut() -> CcDetection,
        mut clock: impl FnMut() -> ClockSample,
    ) -> BridgeResult<()> {
        let token = attempt.0;
        if !self.runtime.owns(task)
            || !matches!(&self.ai, AiSession::Preparing(active) if Arc::ptr_eq(active, &token))
        {
            return Err("windowsBridgeContextChanged".into());
        }
        if !self.poll(task, current(), &mut clock) {
            return Err("bridgeUnavailable".into());
        }
        if ServiceBinding::recognized(&service()).as_ref() != Some(&*token) {
            self.ai
                .close(WindowsAiState::Invalidated, cleanup_deadline());
            return Err("ccUnavailable".into());
        }
        let endpoint = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: token.port,
            protocol: ProxyProtocol::Http,
        };
        let relay = match token.ai_metadata() {
            Some(meta) => AuthenticatedRelay::start_ai_with_metadata(endpoint, meta),
            None => AuthenticatedRelay::start(endpoint, RelayMode::AiHttp),
        }
        .inspect_err(|_| {
            self.ai
                .close(WindowsAiState::Unavailable, cleanup_deadline());
        })?;
        relay.set_enabled(false);
        // Take ownership before either recheck can close this session. Staged
        // relays use the same retirement path as an established capability.
        self.ai = AiSession::Prepared {
            binding: Arc::clone(&token),
            relay,
        };
        if !self.poll(task, current(), clock) {
            return Err("bridgeUnavailable".into());
        }
        if ServiceBinding::recognized(&service()).as_ref() != Some(&*token) {
            self.ai
                .close(WindowsAiState::Invalidated, cleanup_deadline());
            return Err("ccUnavailable".into());
        }
        if let AiSession::Prepared { relay, .. } = &self.ai {
            relay.set_enabled(true);
        }
        Ok(())
    }

    /// D10-C dynamic AI upstream migration on the existing Windows `LocalRuntime`
    /// AI lane: keeps ingress port & session token stable while migrating to a
    /// verified compatible CC Switch port/instance without touching the network lane.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(in super::super::super) fn migrate_ai_upstream(
        &mut self,
        task: &Task,
        current: WindowsBridgeInput<'_>,
        next_service: CcDetection,
        allow_instance_switch: bool,
        drain_deadline: Instant,
        clock: impl FnMut() -> ClockSample,
    ) -> BridgeResult<u64> {
        if !self.runtime.owns(task) {
            return Err("windowsBridgeContextChanged".into());
        }
        if !self.poll(task, current, clock) {
            return Err("bridgeUnavailable".into());
        }
        let Some(next_binding) = ServiceBinding::recognized(&next_service) else {
            if let AiSession::Prepared { relay, .. } = &self.ai {
                relay.set_enabled(false);
            }
            return Err(next_service
                .error_code
                .unwrap_or_else(|| "ccUnavailable".into()));
        };
        let AiSession::Prepared { binding, relay } = &mut self.ai else {
            return Err("bridgeUnavailable".into());
        };
        if !allow_instance_switch
            && binding.install_identity.is_some()
            && next_binding.install_identity != binding.install_identity
        {
            return Err("ccInstanceSwitchRequired".into());
        }
        let drain = relay.begin_route_migration(drain_deadline)?;
        if drain.timed_out || drain.pending_connections > 0 {
            return Err("relayCleanupPending".into());
        }
        let meta = next_binding.ai_metadata().unwrap_or(AiRouteMetadata {
            instance_id: next_binding.instance_id.clone(),
            install_identity: next_binding.install_identity.clone(),
            cc_service_revision: next_binding.revision,
            policy: AiRoutePolicy::default(),
        });
        let committed = relay.commit_ai_route_migration(
            drain.staged_generation,
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: next_binding.port,
                protocol: ProxyProtocol::Http,
            },
            meta,
        )?;
        *binding = Arc::new(next_binding);
        Ok(committed.route_generation)
    }

    pub(in super::super::super) fn poll_ai(
        &mut self,
        task: &Task,
        current: WindowsBridgeInput<'_>,
        service: CcDetection,
        clock: impl FnMut() -> ClockSample,
    ) -> Option<WindowsAiState> {
        if !self.runtime.owns(task) {
            return None;
        }
        if self.poll(task, current, clock) {
            self.ai.recheck(Instant::now());
            let observed = ServiceBinding::recognized(&service);
            let invalid = match &self.ai {
                AiSession::Preparing(binding) => observed.as_ref() != Some(&**binding),
                AiSession::Prepared { binding, relay } => {
                    !relay.is_running() || observed.as_ref() != Some(&**binding)
                }
                AiSession::Inactive(_) | AiSession::Retiring { .. } => false,
            };
            if invalid {
                self.ai
                    .close(WindowsAiState::Invalidated, cleanup_deadline());
            }
        }
        Some(self.ai.state())
    }

    pub(in super::super::super) fn stop_ai(&mut self, task: &Task) -> Option<WindowsAiState> {
        self.stop_ai_until(task, cleanup_deadline())
    }

    pub(in super::super::super) fn stop_ai_until(
        &mut self,
        task: &Task,
        deadline: Instant,
    ) -> Option<WindowsAiState> {
        if !self.runtime.owns(task) {
            return None;
        }
        if matches!(
            self.runtime.phase,
            Phase::Closed(_) | Phase::ClosedAbnormally(_)
        ) {
            return self
                .recheck_ai_cleanup(task, deadline)
                .map(|(state, _)| state);
        }
        Some(self.ai.close(WindowsAiState::Closed, deadline).0)
    }

    pub(in super::super::super) fn recheck_ai_cleanup(
        &mut self,
        task: &Task,
        deadline: Instant,
    ) -> Option<(WindowsAiState, Option<RelayClose>)> {
        if !self.runtime.owns(task) {
            return None;
        }
        let report = self.ai.recheck(deadline);
        let state = self.ai.state();
        if let Phase::Closed(shutdown) | Phase::ClosedAbnormally(shutdown) = &mut self.runtime.phase
        {
            shutdown.ai = state;
            if report.is_some() {
                shutdown.ai_close = report;
            }
        }
        Some((state, report))
    }

    #[cfg(test)]
    pub(in super::super::super) fn preview_ai_tool(
        &self,
        task: &Task,
        now: ClockSample,
        tool: crate::features::remote_bridge::tool_adapter::RemoteToolId,
        version: &str,
        source: Option<&[u8]>,
    ) -> BridgeResult<tool_config::ToolConfigPreview> {
        if !self.available(task, now) {
            return Err("bridgeUnavailable".into());
        }
        let AiSession::Prepared { binding, relay } = &self.ai else {
            return Err("bridgeUnavailable".into());
        };
        if !relay.is_running() {
            return Err("bridgeUnavailable".into());
        }
        tool_config::ToolConfigPreview::new(
            binding,
            tool,
            version,
            source,
            tool_config::LocalRelayToolEndpoint::from_local_relay(relay),
        )
    }

    pub(in super::super::super) fn apply_ai_tool(
        &mut self,
        task: &Task,
        current: WindowsBridgeInput<'_>,
        service: CcDetection,
        clock: impl FnMut() -> ClockSample,
        change: ToolConfigApply<'_>,
    ) -> BridgeResult<tool_config::AppliedToolConfig> {
        let AiSession::Prepared { binding, .. } = &self.ai else {
            return Err("bridgeUnavailable".into());
        };
        if !self.runtime.owns(task) || !change.preview.belongs_to(binding) {
            return Err("windowsBridgeContextChanged".into());
        }
        if self.poll_ai(task, current, service, clock) != Some(WindowsAiState::Prepared) {
            return Err("bridgeUnavailable".into());
        }
        change
            .preview
            .apply(change.source, change.occupied, change.confirmed)
    }

    #[cfg(test)]
    pub(in super::super::super) fn ai_relay_fixture(&self) -> Option<&AuthenticatedRelay> {
        match &self.ai {
            AiSession::Prepared { relay, .. } => Some(relay),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in super::super::super) fn ai_retiring_relay_retained(&self) -> bool {
        matches!(self.ai, AiSession::Retiring { .. })
    }
}
