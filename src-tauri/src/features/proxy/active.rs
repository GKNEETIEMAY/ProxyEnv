//! The only owner of proxy selection. Discovery may change observations, never a selection.
use std::sync::{Mutex, OnceLock};

use serde::Serialize;

use crate::error::{ProxyEnvError, Result};

use super::{
    models::DetectionSource, ProxyCandidate, ProxyEndpoint, ProxyEnvironmentService,
    ProxyEnvironmentStatus, ProxyProtocol, ProxyVariable,
};

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SelectionSource {
    #[default]
    Auto,
    User,
    SystemProxy,
    Manual,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProxyRecoveryReason {
    EndpointChanged,
    ProtocolChanged,
    AmbiguousCandidates,
    ClientStopped,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveProxyContext {
    pub selected_candidate_id: Option<String>,
    /// Includes host, port, protocol, client name and PID; retained when unavailable.
    pub candidate: Option<ProxyCandidate>,
    pub selection_source: SelectionSource,
    pub available: bool,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_candidate: Option<ProxyCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_reason: Option<ProxyRecoveryReason>,
}

impl ActiveProxyContext {
    pub fn available_candidate(&self) -> Option<&ProxyCandidate> {
        self.candidate.as_ref().filter(|_| self.available)
    }

    fn require_candidate(&self, expected_revision: Option<u64>) -> Result<&ProxyCandidate> {
        if expected_revision.is_some_and(|revision| revision != self.revision) {
            return Err(ProxyEnvError::ActiveProxyChanged);
        }
        self.available_candidate()
            .ok_or(ProxyEnvError::ActiveProxyMissing)
    }
}

#[derive(Default)]
struct ActiveProxyStore {
    context: ActiveProxyContext,
    candidates: Vec<ProxyCandidate>,
    scan_epoch: u64,
}

impl ActiveProxyStore {
    fn select(&mut self, candidate: ProxyCandidate, source: SelectionSource) {
        self.scan_epoch += 1;
        self.context = ActiveProxyContext {
            selected_candidate_id: Some(candidate.id.clone()),
            available: usable(&candidate),
            candidate: Some(candidate),
            selection_source: source,
            revision: self.context.revision + 1,
            recovery_candidate: None,
            recovery_reason: None,
        };
    }

    #[cfg(test)]
    fn reconcile(&mut self, candidates: Vec<ProxyCandidate>, manual: Option<ProxyCandidate>) {
        self.reconcile_with_guard(candidates, manual, false);
    }

    fn reconcile_with_guard(
        &mut self,
        candidates: Vec<ProxyCandidate>,
        manual: Option<ProxyCandidate>,
        locked_by_active_usage: bool,
    ) {
        self.candidates = candidates;
        if let Some(previous) = self.context.candidate.clone() {
            let current = if self.context.selection_source == SelectionSource::Manual {
                manual.as_ref()
            } else {
                self.candidates
                    .iter()
                    .find(|candidate| same_identity(&previous, candidate))
                    .or_else(|| {
                        self.candidates
                            .iter()
                            .find(|candidate| same_restarted_client(&previous, candidate))
                    })
            };
            if let Some(candidate) = current.filter(|candidate| usable(candidate)).cloned() {
                if !self.context.available || !same_identity(&previous, &candidate) {
                    self.context.revision += 1;
                }
                self.context.available = true;
                self.context.selected_candidate_id = Some(candidate.id.clone());
                self.context.candidate = Some(candidate);
                self.context.recovery_candidate = None;
                self.context.recovery_reason = None;
                return;
            }

            // LP01: Auto/SystemProxy selections may re-select a usable candidate when
            // nothing is actively using the previous proxy (no configured env vars and
            // no active general-proxy remote bridge session).
            if matches!(
                self.context.selection_source,
                SelectionSource::Auto | SelectionSource::SystemProxy
            ) && !locked_by_active_usage
            {
                if let Some(replacement) = self
                    .candidates
                    .iter()
                    .find(|candidate| usable(candidate))
                    .cloned()
                {
                    let source = auto_selection_source(&replacement);
                    self.select(replacement, source);
                    return;
                }
            }

            if self.context.available {
                self.context.revision += 1;
            }
            self.context.available = false;
            if let Some(candidate) = self.context.candidate.as_mut() {
                candidate.listening = false;
            }
            let (recovery_candidate, recovery_reason) =
                if self.context.selection_source == SelectionSource::Manual {
                    (None, Some(ProxyRecoveryReason::ClientStopped))
                } else {
                    compute_recovery_hint(&previous, &self.candidates)
                };
            self.context.recovery_candidate = recovery_candidate;
            self.context.recovery_reason = recovery_reason;
            return;
        }
        // Detector ranking is consulted when no selection exists yet.
        if let Some(candidate) = self
            .candidates
            .iter()
            .find(|candidate| usable(candidate))
            .cloned()
        {
            let source = auto_selection_source(&candidate);
            self.select(candidate, source);
        }
    }

    fn apply_scan_if_current(
        &mut self,
        started_epoch: u64,
        candidates: Vec<ProxyCandidate>,
        manual: Option<ProxyCandidate>,
        locked_by_active_usage: bool,
    ) -> bool {
        if self.scan_epoch != started_epoch {
            return false;
        }
        self.reconcile_with_guard(candidates, manual, locked_by_active_usage);
        true
    }

    fn status(&self, selected: &[ProxyVariable]) -> Result<ProxyEnvironmentStatus> {
        let mut status = ProxyEnvironmentService::status(selected, self.context.candidate.clone())?;
        status.active_proxy = self.context.clone();
        status.candidates = self.candidates.clone();
        Ok(status)
    }
}

fn auto_selection_source(candidate: &ProxyCandidate) -> SelectionSource {
    if candidate
        .source
        .iter()
        .any(|source| matches!(source, DetectionSource::WindowsSystemProxy))
    {
        SelectionSource::SystemProxy
    } else {
        SelectionSource::Auto
    }
}

fn effective_client_identity(candidate: &ProxyCandidate) -> Option<String> {
    if let Some(identity) = candidate
        .client_identity
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        return Some(identity.to_owned());
    }
    let icon = candidate
        .icon_key
        .as_deref()
        .filter(|key| !key.is_empty() && *key != "generic-proxy")?;
    let name = candidate
        .client_name
        .as_deref()
        .filter(|value| !value.is_empty())?;
    Some(format!("legacy:{icon}:{name}"))
}

fn compute_recovery_hint(
    previous: &ProxyCandidate,
    candidates: &[ProxyCandidate],
) -> (Option<ProxyCandidate>, Option<ProxyRecoveryReason>) {
    if let Some(prev_identity) = effective_client_identity(previous) {
        let matches = candidates
            .iter()
            .filter(|candidate| {
                usable(candidate)
                    && effective_client_identity(candidate).as_deref()
                        == Some(prev_identity.as_str())
            })
            .collect::<Vec<_>>();
        return match matches.len() {
            1 => {
                let target = matches[0].clone();
                let reason = if target.host == previous.host
                    && target.port == previous.port
                    && target.protocol != previous.protocol
                {
                    ProxyRecoveryReason::ProtocolChanged
                } else {
                    ProxyRecoveryReason::EndpointChanged
                };
                (Some(target), Some(reason))
            }
            0 => (None, Some(ProxyRecoveryReason::ClientStopped)),
            _ => (None, Some(ProxyRecoveryReason::AmbiguousCandidates)),
        };
    }

    if candidates.iter().any(|candidate| {
        usable(candidate)
            && candidate.host == previous.host
            && candidate.port == previous.port
            && candidate.protocol != previous.protocol
    }) {
        (None, Some(ProxyRecoveryReason::ProtocolChanged))
    } else {
        (None, Some(ProxyRecoveryReason::ClientStopped))
    }
}

fn usable(candidate: &ProxyCandidate) -> bool {
    candidate.listening && candidate.protocol != ProxyProtocol::Unknown
}

fn same_identity(previous: &ProxyCandidate, current: &ProxyCandidate) -> bool {
    previous.id == current.id
        && previous.host == current.host
        && previous.port == current.port
        && previous.protocol == current.protocol
        && previous.pid == current.pid
        && previous.process_name == current.process_name
        && previous.instance_id == current.instance_id
}

fn same_restarted_client(previous: &ProxyCandidate, current: &ProxyCandidate) -> bool {
    // A known client can restart or update its core without changing the selected endpoint.
    // Never recover by port alone, never cross clients, and never guess on ambiguous shared cores.
    let Some(prev_identity) = effective_client_identity(previous) else {
        return false;
    };
    let Some(curr_identity) = effective_client_identity(current) else {
        return false;
    };
    usable(current)
        && previous.host == current.host
        && previous.port == current.port
        && previous.protocol == current.protocol
        && previous.pid.is_some()
        && current.pid.is_some()
        && prev_identity == curr_identity
}

pub fn endpoint(candidate: &ProxyCandidate) -> ProxyEndpoint {
    ProxyEndpoint {
        host: candidate.host.clone(),
        port: candidate.port,
        protocol: candidate.protocol,
    }
}

static STORE: OnceLock<Mutex<ActiveProxyStore>> = OnceLock::new();

fn with_snapshot<T>(operation: impl FnOnce(&mut ActiveProxyStore) -> Result<T>) -> Result<T> {
    let mut store = STORE
        .get_or_init(|| Mutex::new(ActiveProxyStore::default()))
        .lock()
        .map_err(|_| ProxyEnvError::Detection("active proxy state is unavailable".into()))?;
    operation(&mut store)
}

fn is_active_proxy_in_use() -> bool {
    ProxyEnvironmentService::has_configured_proxy_variables()
        || crate::features::remote_bridge::has_active_proxy_bridge()
}

/// Runs process/listener discovery and probes outside the store mutex, then applies
/// the observation only if no newer explicit selection occurred while scanning.
fn refresh_store() -> Result<()> {
    let (started_epoch, manual_candidate) = with_snapshot(|store| {
        let manual = if store.context.selection_source == SelectionSource::Manual {
            store.context.candidate.clone()
        } else {
            None
        };
        Ok((store.scan_epoch, manual))
    })?;

    let Ok(candidates) = super::detect() else {
        return Ok(());
    };
    let manual = manual_candidate.map(|mut candidate| {
        candidate.listening = super::inspect_endpoint(&endpoint(&candidate))
            .is_ok_and(|inspection| inspection.listening && inspection.protocol_matches);
        candidate
    });
    let locked_by_active_usage = is_active_proxy_in_use();

    with_snapshot(|store| {
        store.apply_scan_if_current(started_epoch, candidates, manual, locked_by_active_usage);
        Ok(())
    })
}

fn with_store<T>(operation: impl FnOnce(&mut ActiveProxyStore) -> Result<T>) -> Result<T> {
    refresh_store()?;
    with_snapshot(operation)
}

/// A report may read the latest observation, but must never trigger discovery or probes.
pub fn snapshot() -> Result<ActiveProxyContext> {
    with_snapshot(|store| Ok(store.context.clone()))
}

pub fn snapshot_status(selected: &[ProxyVariable]) -> Result<ProxyEnvironmentStatus> {
    with_snapshot(|store| store.status(selected))
}

pub fn context() -> Result<ActiveProxyContext> {
    with_store(|store| Ok(store.context.clone()))
}

pub fn status(selected: &[ProxyVariable]) -> Result<ProxyEnvironmentStatus> {
    with_store(|store| store.status(selected))
}

pub fn select(candidate_id: &str, selected: &[ProxyVariable]) -> Result<ProxyEnvironmentStatus> {
    with_store(|store| {
        let candidate = store
            .candidates
            .iter()
            .find(|candidate| candidate.id == candidate_id && usable(candidate))
            .cloned()
            .ok_or(ProxyEnvError::ActiveProxyMissing)?;
        store.select(candidate, SelectionSource::User);
        store.status(selected)
    })
}

/// Atomically verifies the target candidate is live, applies environment variables
/// (with snapshot + rollback inside EnvironmentManager), and commits the selection.
pub fn select_and_apply(
    candidate_id: &str,
    expected_revision: Option<u64>,
    selected: &[ProxyVariable],
) -> Result<ProxyEnvironmentStatus> {
    refresh_store()?;
    let candidate = with_snapshot(|store| {
        if expected_revision.is_some_and(|revision| revision != store.context.revision) {
            return Err(ProxyEnvError::ActiveProxyChanged);
        }
        store
            .candidates
            .iter()
            .find(|candidate| candidate.id == candidate_id && usable(candidate))
            .cloned()
            .ok_or(ProxyEnvError::ActiveProxyMissing)
    })?;

    // Re-verify endpoint liveness outside the store lock before mutating user env.
    let inspection = super::inspect_endpoint(&endpoint(&candidate))?;
    if !inspection.listening || !inspection.protocol_matches {
        return Err(ProxyEnvError::ActiveProxyMissing);
    }

    with_snapshot(|store| {
        if expected_revision.is_some_and(|revision| revision != store.context.revision) {
            return Err(ProxyEnvError::ActiveProxyChanged);
        }
        ProxyEnvironmentService::sync(
            &candidate.host,
            candidate.port,
            candidate.protocol,
            selected,
        )?;
        store.select(candidate, SelectionSource::User);
        store.status(selected)
    })
}

/// Selection and a synchronous operation are serialized, so a write/launch cannot change target mid-flight.
pub fn with_current<T>(
    expected_revision: Option<u64>,
    operation: impl FnOnce(&ProxyCandidate) -> Result<T>,
) -> Result<T> {
    with_store(|store| operation(store.context.require_candidate(expected_revision)?))
}

/// Manual override is an explicit user action and also becomes the global selection.
pub fn sync_manual(
    endpoint: &ProxyEndpoint,
    selected: &[ProxyVariable],
) -> Result<ProxyEnvironmentStatus> {
    let endpoint = super::plan::validate_and_normalize_endpoint(endpoint)?;
    refresh_store()?;
    let listening = super::inspect_endpoint(&endpoint)?;
    with_snapshot(|store| {
        ProxyEnvironmentService::sync_manual(&endpoint, selected)?;
        store.select(
            ProxyCandidate {
                id: format!(
                    "manual:{}:{}:{:?}",
                    endpoint.host, endpoint.port, endpoint.protocol
                ),
                client_name: None,
                icon_key: None,
                client_identity: None,
                instance_id: None,
                process_name: None,
                pid: None,
                host: endpoint.host,
                port: endpoint.port,
                protocol: endpoint.protocol,
                source: Vec::new(),
                confidence: super::models::Confidence::Low,
                listening: listening.listening && listening.protocol_matches,
            },
            SelectionSource::Manual,
        );
        store.status(selected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(port: u16, pid: u32) -> ProxyCandidate {
        ProxyCandidate {
            id: format!("127.0.0.1:{port}"),
            host: "127.0.0.1".into(),
            port,
            protocol: ProxyProtocol::Mixed,
            pid: Some(pid),
            process_name: Some(format!("client-{pid}")),
            client_name: None,
            icon_key: None,
            client_identity: None,
            instance_id: Some(format!("{pid}:1000")),
            source: Vec::new(),
            confidence: super::super::models::Confidence::High,
            listening: true,
        }
    }

    #[test]
    fn starts_with_ranked_recommendation_and_records_source() {
        let mut store = ActiveProxyStore::default();
        let mut recommended = candidate(10809, 2);
        recommended.source = vec![DetectionSource::WindowsSystemProxy];
        store.reconcile(vec![recommended, candidate(7897, 1)], None);
        assert_eq!(store.context.candidate.unwrap().port, 10809);
        assert_eq!(store.context.selection_source, SelectionSource::SystemProxy);
    }

    #[test]
    fn manual_client_selection_survives_ranking_changes() {
        let mut store = ActiveProxyStore::default();
        let clash = candidate(7897, 1);
        let v2ray = candidate(10809, 2);
        store.reconcile(vec![v2ray.clone(), clash.clone()], None);
        store.select(clash.clone(), SelectionSource::User);
        let revision = store.context.revision;
        for candidates in [vec![v2ray.clone(), clash.clone()], vec![clash, v2ray]] {
            store.reconcile(candidates, None);
            assert_eq!(
                endpoint(store.context.require_candidate(Some(revision)).unwrap()).port,
                7897
            );
            assert_eq!(store.context.selection_source, SelectionSource::User);
        }
    }

    #[test]
    fn missing_selection_is_retained_and_never_falls_back() {
        let mut store = ActiveProxyStore::default();
        store.select(candidate(7897, 1), SelectionSource::User);
        let revision = store.context.revision;
        store.reconcile(vec![candidate(10809, 2)], None);
        assert!(!store.context.available);
        assert_eq!(store.context.candidate.as_ref().unwrap().port, 7897);
        assert!(store.context.require_candidate(None).is_err());
        assert!(store.context.require_candidate(Some(revision)).is_err());
        store.reconcile(vec![candidate(10809, 2)], None);
        assert!(!store.context.available);
    }

    #[test]
    fn endpoint_reuse_by_another_process_requires_reselection() {
        let mut store = ActiveProxyStore::default();
        store.select(candidate(7897, 1), SelectionSource::User);
        store.reconcile(vec![candidate(7897, 3)], None);
        assert!(!store.context.available);
    }

    fn known_client(pid: u32) -> ProxyCandidate {
        let mut proxy = candidate(7897, pid);
        proxy.id = format!("127.0.0.1:7897:{pid}:Mixed");
        proxy.process_name = Some("verge-mihomo.exe".into());
        proxy.client_name = Some("Clash Verge Rev".into());
        proxy.icon_key = Some("clash-verge-rev".into());
        proxy.client_identity = Some("client:clash-verge-rev".into());
        proxy
    }

    #[test]
    fn restarted_client_recovers_with_or_without_an_observed_gap() {
        for observe_gap in [false, true] {
            let mut store = ActiveProxyStore::default();
            store.select(known_client(1), SelectionSource::User);
            let original_revision = store.context.revision;
            if observe_gap {
                store.reconcile(vec![candidate(10809, 2)], None);
                assert!(!store.context.available);
            }
            let before_recovery = store.context.revision;
            let restarted = known_client(3);
            store.reconcile(vec![candidate(10809, 2), restarted.clone()], None);
            assert!(store.context.available);
            assert_eq!(store.context.selection_source, SelectionSource::User);
            assert_eq!(
                store.context.selected_candidate_id.as_ref(),
                Some(&restarted.id)
            );
            assert_eq!(store.context.candidate.as_ref().unwrap().pid, Some(3));
            assert_eq!(store.context.revision, before_recovery + 1);
            assert!(store
                .context
                .require_candidate(Some(original_revision))
                .is_err());
            let recovered_revision = store.context.revision;
            store.reconcile(vec![restarted], None);
            assert_eq!(store.context.revision, recovered_revision);
        }
    }

    #[test]
    fn recovery_requires_the_same_known_client_and_endpoint() {
        for change in 0..6 {
            let mut store = ActiveProxyStore::default();
            store.select(known_client(1), SelectionSource::User);
            let mut replacement = known_client(3);
            match change {
                0 => replacement.port = 7898,
                1 => replacement.host = "::1".into(),
                2 => replacement.protocol = ProxyProtocol::Http,
                3 => replacement.client_identity = Some("client:v2rayn".into()),
                4 => {
                    replacement.client_identity = None;
                    replacement.client_name = Some("Other client".into());
                }
                _ => {
                    replacement.client_identity = None;
                    replacement.icon_key = Some("generic-proxy".into());
                }
            }
            store.reconcile(vec![replacement], None);
            assert!(
                !store.context.available,
                "unexpected recovery for change {change}"
            );
        }
    }

    #[test]
    fn core_binary_upgrade_within_same_client_recovers_on_same_endpoint() {
        let mut store = ActiveProxyStore::default();
        store.select(known_client(1), SelectionSource::User);
        let original_revision = store.context.revision;
        let mut upgraded = known_client(42);
        upgraded.process_name = Some("verge-mihomo-alpha.exe".into());
        store.reconcile(vec![upgraded.clone()], None);
        assert!(store.context.available);
        assert_eq!(store.context.candidate.as_ref().unwrap().pid, Some(42));
        assert_eq!(
            store
                .context
                .candidate
                .as_ref()
                .unwrap()
                .process_name
                .as_deref(),
            Some("verge-mihomo-alpha.exe")
        );
        assert_eq!(store.context.revision, original_revision + 1);
    }

    #[test]
    fn temporary_probe_failure_recovers_the_original_selection() {
        let mut store = ActiveProxyStore::default();
        let original = known_client(1);
        store.select(original.clone(), SelectionSource::User);
        let mut failed = original.clone();
        failed.protocol = ProxyProtocol::Unknown;
        store.reconcile(vec![failed], None);
        assert!(!store.context.available);
        store.reconcile(vec![original.clone()], None);
        assert!(store.context.available);
        assert_eq!(store.context.selected_candidate_id, Some(original.id));
    }

    #[test]
    fn stale_operation_is_rejected_after_explicit_switch() {
        let mut store = ActiveProxyStore::default();
        store.select(candidate(7897, 1), SelectionSource::User);
        let revision = store.context.revision;
        store.select(candidate(10809, 2), SelectionSource::User);
        assert!(matches!(
            store.context.require_candidate(Some(revision)),
            Err(ProxyEnvError::ActiveProxyChanged)
        ));
    }

    #[test]
    fn automatic_selection_reselects_when_unused_but_locks_when_in_use() {
        // T01: unused auto selection switches when previous proxy disappears.
        let mut unused = ActiveProxyStore::default();
        unused.reconcile_with_guard(vec![candidate(7897, 1)], None, false);
        assert_eq!(unused.context.candidate.as_ref().unwrap().port, 7897);
        unused.reconcile_with_guard(vec![candidate(10809, 2)], None, false);
        assert!(unused.context.available);
        assert_eq!(unused.context.candidate.as_ref().unwrap().port, 10809);
        assert_eq!(unused.context.selection_source, SelectionSource::Auto);

        // T02: in-use auto selection stays locked and becomes unavailable instead of silently switching.
        let mut in_use = ActiveProxyStore::default();
        in_use.reconcile_with_guard(vec![candidate(7897, 1)], None, false);
        in_use.reconcile_with_guard(vec![candidate(10809, 2)], None, true);
        assert!(!in_use.context.available);
        assert_eq!(in_use.context.candidate.as_ref().unwrap().port, 7897);

        // T03: running auto selection never switches while still usable.
        let mut running = ActiveProxyStore::default();
        running.reconcile_with_guard(vec![candidate(7897, 1)], None, false);
        running.reconcile_with_guard(vec![candidate(10809, 2), candidate(7897, 1)], None, false);
        assert!(running.context.available);
        assert_eq!(running.context.candidate.as_ref().unwrap().port, 7897);
    }

    #[test]
    fn same_client_port_change_exposes_single_recovery_candidate_without_auto_switch() {
        let mut store = ActiveProxyStore::default();
        store.select(known_client(1), SelectionSource::User);
        let mut moved = known_client(5);
        moved.port = 7898;
        moved.id = "127.0.0.1:7898:5:Mixed".into();
        store.reconcile(vec![moved.clone()], None);
        assert!(!store.context.available);
        assert_eq!(store.context.candidate.as_ref().unwrap().port, 7897);
        assert_eq!(
            store.context.recovery_reason,
            Some(ProxyRecoveryReason::EndpointChanged)
        );
        assert_eq!(
            store.context.recovery_candidate.as_ref().map(|c| c.port),
            Some(7898)
        );
    }

    #[test]
    fn multiple_endpoints_for_same_client_report_ambiguous_recovery() {
        let mut store = ActiveProxyStore::default();
        store.select(known_client(1), SelectionSource::User);
        let mut ep1 = known_client(5);
        ep1.port = 7898;
        ep1.id = "127.0.0.1:7898:5:Mixed".into();
        let mut ep2 = known_client(5);
        ep2.port = 7899;
        ep2.id = "127.0.0.1:7899:5:Mixed".into();
        store.reconcile(vec![ep1, ep2], None);
        assert!(!store.context.available);
        assert!(store.context.recovery_candidate.is_none());
        assert_eq!(
            store.context.recovery_reason,
            Some(ProxyRecoveryReason::AmbiguousCandidates)
        );
    }

    #[test]
    fn pid_reuse_is_detected_via_instance_id() {
        // Unknown client with reused PID -> rejected (not available).
        let mut store = ActiveProxyStore::default();
        let original = candidate(7897, 100);
        store.select(original.clone(), SelectionSource::User);
        let mut reused_unknown = original.clone();
        reused_unknown.instance_id = Some("100:2000".into());
        store.reconcile(vec![reused_unknown], None);
        assert!(!store.context.available);

        // Same known client with reused PID -> recovers and bumps revision.
        let mut known_store = ActiveProxyStore::default();
        let known = known_client(100);
        known_store.select(known.clone(), SelectionSource::User);
        let before = known_store.context.revision;
        let mut reused_known = known;
        reused_known.instance_id = Some("100:2000".into());
        known_store.reconcile(vec![reused_known], None);
        assert!(known_store.context.available);
        assert_eq!(known_store.context.revision, before + 1);
    }

    #[test]
    fn stale_scan_epoch_cannot_overwrite_newer_explicit_selection() {
        let mut store = ActiveProxyStore::default();
        store.reconcile(vec![candidate(7897, 1)], None);
        let started_epoch = store.scan_epoch;

        // User explicitly selects a different proxy while the earlier scan was in flight.
        store.select(candidate(10809, 2), SelectionSource::User);
        let user_revision = store.context.revision;

        // Stale scan arrives with only the old candidate; must be discarded.
        let applied =
            store.apply_scan_if_current(started_epoch, vec![candidate(7897, 1)], None, false);
        assert!(!applied);
        assert_eq!(store.context.candidate.as_ref().unwrap().port, 10809);
        assert_eq!(store.context.revision, user_revision);
    }

    #[test]
    fn steady_state_reconcile_does_not_bump_revision() {
        let mut store = ActiveProxyStore::default();
        let proxy = known_client(1);
        store.select(proxy.clone(), SelectionSource::User);
        let rev = store.context.revision;
        for _ in 0..5 {
            store.reconcile(vec![proxy.clone()], None);
            assert_eq!(store.context.revision, rev);
        }
    }

    #[test]
    fn unknown_protocol_is_not_an_initial_recommendation() {
        let mut store = ActiveProxyStore::default();
        let mut unknown = candidate(7897, 1);
        unknown.protocol = ProxyProtocol::Unknown;
        store.reconcile(vec![unknown], None);
        assert!(store.context.selected_candidate_id.is_none());
        assert!(!store.context.available);
        store.reconcile(vec![candidate(10809, 2)], None);
        assert_eq!(store.context.require_candidate(None).unwrap().port, 10809);
    }

    #[test]
    fn changed_protocol_does_not_silently_replace_selected_protocol() {
        let mut store = ActiveProxyStore::default();
        store.select(candidate(7897, 1), SelectionSource::User);
        let mut changed = candidate(7897, 1);
        changed.protocol = ProxyProtocol::Socks5;
        store.reconcile(vec![changed], None);
        assert!(!store.context.available);
        assert_eq!(
            store.context.candidate.unwrap().protocol,
            ProxyProtocol::Mixed
        );
    }

    #[test]
    fn environment_plan_and_serialized_context_use_the_selected_endpoint() {
        let mut store = ActiveProxyStore::default();
        store.reconcile(vec![candidate(10809, 2), candidate(7897, 1)], None);
        store.select(candidate(7897, 1), SelectionSource::User);
        let selected = endpoint(store.context.require_candidate(None).unwrap());
        let plan = super::super::plan::build_proxy_environment_plan(
            &selected,
            &[ProxyVariable::Http, ProxyVariable::Https],
        )
        .unwrap();
        for entry in plan.variables.iter().filter(|entry| entry.value.is_some()) {
            assert_eq!(entry.value.as_deref(), Some("http://127.0.0.1:7897"));
        }
        let serialized = serde_json::to_value(&store.context).unwrap();
        assert_eq!(serialized["candidate"]["port"], 7897);
        assert_eq!(serialized["selectionSource"], "user");
        assert_eq!(serialized["available"], true);
    }

    #[test]
    fn manual_endpoint_survives_detection_and_can_recover_without_switching() {
        let mut store = ActiveProxyStore::default();
        let manual = candidate(9000, 1);
        store.select(manual.clone(), SelectionSource::Manual);
        store.reconcile(vec![candidate(7897, 2)], None);
        assert!(!store.context.available);
        store.reconcile(vec![candidate(7897, 2)], Some(manual));
        assert_eq!(store.context.require_candidate(None).unwrap().port, 9000);
        assert_eq!(store.context.selection_source, SelectionSource::Manual);
    }
}
