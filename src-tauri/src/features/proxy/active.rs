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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ObservationFreshness {
    #[default]
    Historical,
    Current,
    ScanFailed,
}

#[derive(Debug, Clone)]
pub struct ProxyObservation {
    pub context: ActiveProxyContext,
    pub freshness: ObservationFreshness,
}

impl ProxyObservation {
    pub fn is_current(&self) -> bool {
        self.freshness == ObservationFreshness::Current
    }
}

#[derive(Default)]
struct ActiveProxyStore {
    context: ActiveProxyContext,
    candidates: Vec<ProxyCandidate>,
    selection_epoch: u64,
    next_scan_seq: u64,
    applied_scan_seq: u64,
    last_scan_outcome_seq: u64,
    observation_freshness: ObservationFreshness,
}

impl ActiveProxyStore {
    fn begin_scan(&mut self) -> (u64, u64, Option<ProxyCandidate>) {
        self.next_scan_seq += 1;
        let manual = if self.context.selection_source == SelectionSource::Manual {
            self.context.candidate.clone()
        } else {
            None
        };
        (self.selection_epoch, self.next_scan_seq, manual)
    }

    fn select(&mut self, candidate: ProxyCandidate, source: SelectionSource) {
        self.selection_epoch += 1;
        self.observation_freshness = ObservationFreshness::Current;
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
            let mut ambiguous_multi_instance = false;
            let current = if self.context.selection_source == SelectionSource::Manual {
                manual.as_ref()
            } else {
                self.candidates
                    .iter()
                    .find(|candidate| same_identity(&previous, candidate))
                    .or_else(|| {
                        let restarted = self
                            .candidates
                            .iter()
                            .filter(|candidate| same_restarted_client(&previous, candidate))
                            .collect::<Vec<_>>();
                        if restarted.len() > 1 {
                            ambiguous_multi_instance = true;
                            return None;
                        }
                        if let Some(prev_id) = effective_client_identity(&previous) {
                            let distinct_instances =
                                distinct_running_instances_for(&self.candidates, prev_id);
                            if distinct_instances > 1 {
                                ambiguous_multi_instance = true;
                                return None;
                            }
                        }
                        restarted.into_iter().next()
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
                && !ambiguous_multi_instance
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
            let (recovery_candidate, recovery_reason) = if ambiguous_multi_instance {
                (None, Some(ProxyRecoveryReason::AmbiguousCandidates))
            } else if self.context.selection_source == SelectionSource::Manual {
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
        started_selection_epoch: u64,
        scan_seq: u64,
        candidates: Vec<ProxyCandidate>,
        manual: Option<ProxyCandidate>,
        locked_by_active_usage: bool,
    ) -> bool {
        if self.selection_epoch != started_selection_epoch || scan_seq <= self.applied_scan_seq {
            return false;
        }
        self.applied_scan_seq = scan_seq;
        if scan_seq > self.last_scan_outcome_seq {
            self.last_scan_outcome_seq = scan_seq;
        }
        self.observation_freshness = ObservationFreshness::Current;
        self.reconcile_with_guard(candidates, manual, locked_by_active_usage);
        true
    }

    /// Marks the retained observation stale after a discovery failure while keeping
    /// the last snapshot readable for diagnostics. An older failed scan cannot
    /// downgrade a newer successful scan or explicit user selection.
    fn record_scan_failure(&mut self, started_selection_epoch: u64, scan_seq: u64) {
        if self.selection_epoch == started_selection_epoch && scan_seq > self.last_scan_outcome_seq
        {
            self.last_scan_outcome_seq = scan_seq;
            self.observation_freshness = ObservationFreshness::ScanFailed;
        }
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

fn effective_client_identity(candidate: &ProxyCandidate) -> Option<&str> {
    candidate
        .client_identity
        .as_deref()
        .filter(|value| !value.is_empty())
}

fn distinct_running_instances_for(candidates: &[ProxyCandidate], client_identity: &str) -> usize {
    let mut seen = std::collections::HashSet::new();
    for candidate in candidates.iter().filter(|candidate| {
        usable(candidate) && effective_client_identity(candidate) == Some(client_identity)
    }) {
        if let Some(instance) = candidate.instance_id.as_deref() {
            seen.insert(instance.to_owned());
        } else if let Some(pid) = candidate.pid {
            seen.insert(format!("pid:{pid}"));
        } else {
            seen.insert(format!("id:{}", candidate.id));
        }
    }
    seen.len()
}

fn compute_recovery_hint(
    previous: &ProxyCandidate,
    candidates: &[ProxyCandidate],
) -> (Option<ProxyCandidate>, Option<ProxyRecoveryReason>) {
    if let Some(prev_identity) = effective_client_identity(previous) {
        let matches = candidates
            .iter()
            .filter(|candidate| {
                usable(candidate) && effective_client_identity(candidate) == Some(prev_identity)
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
        && previous.client_identity == current.client_identity
}

fn same_restarted_client(previous: &ProxyCandidate, current: &ProxyCandidate) -> bool {
    // A known client with proven attribution can restart or update its core without
    // changing the selected endpoint. Never recover by category name, icon, PID, or port alone.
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

fn refresh_store_with<FDetect, FInspect, FInUse>(
    store_lock: &Mutex<ActiveProxyStore>,
    detect: FDetect,
    inspect: FInspect,
    in_use: FInUse,
) -> Result<()>
where
    FDetect: FnOnce() -> Result<Vec<ProxyCandidate>>,
    FInspect: FnOnce(&ProxyEndpoint) -> Result<super::ProxyEndpointInspection>,
    FInUse: FnOnce() -> bool,
{
    let (started_selection_epoch, scan_seq, manual_candidate) = {
        let mut store = store_lock
            .lock()
            .map_err(|_| ProxyEnvError::Detection("active proxy state is unavailable".into()))?;
        store.begin_scan()
    };

    // Record scan failure so callers never mistake a retained historical snapshot
    // for a fresh live observation, while preserving candidates/context for diagnostics.
    let candidates = match detect() {
        Ok(candidates) => candidates,
        Err(error) => {
            if let Ok(mut store) = store_lock.lock() {
                store.record_scan_failure(started_selection_epoch, scan_seq);
            }
            return Err(error);
        }
    };
    let manual = manual_candidate.map(|mut candidate| {
        candidate.listening = inspect(&endpoint(&candidate))
            .is_ok_and(|inspection| inspection.listening && inspection.protocol_matches);
        candidate
    });
    let locked_by_active_usage = in_use();

    let mut store = store_lock
        .lock()
        .map_err(|_| ProxyEnvError::Detection("active proxy state is unavailable".into()))?;
    store.apply_scan_if_current(
        started_selection_epoch,
        scan_seq,
        candidates,
        manual,
        locked_by_active_usage,
    );
    Ok(())
}

/// Runs process/listener discovery and probes outside the store mutex, then applies
/// the observation only if no newer explicit selection or newer scan committed first.
/// Discovery failures are propagated so callers mark observations stale instead of
/// treating a scan error as "no proxy clients running".
fn refresh_store() -> Result<()> {
    let store_lock = STORE.get_or_init(|| Mutex::new(ActiveProxyStore::default()));
    refresh_store_with(
        store_lock,
        super::detect,
        super::inspect_endpoint,
        is_active_proxy_in_use,
    )
}

fn with_store<T>(operation: impl FnOnce(&mut ActiveProxyStore) -> Result<T>) -> Result<T> {
    refresh_store()?;
    with_snapshot(operation)
}

/// A report may read the latest observation, but must never trigger discovery or probes.
pub fn snapshot() -> Result<ActiveProxyContext> {
    with_snapshot(|store| Ok(store.context.clone()))
}

/// Returns the retained context along with whether it reflects the latest live scan.
pub fn observation() -> Result<ProxyObservation> {
    with_snapshot(|store| {
        Ok(ProxyObservation {
            context: store.context.clone(),
            freshness: store.observation_freshness,
        })
    })
}

/// Returns the active proxy context only when the latest observation is current.
/// Historical snapshots and post-failure snapshots are rejected for recovery/connect use.
pub fn verified_snapshot() -> Result<ActiveProxyContext> {
    let obs = observation()?;
    if !obs.is_current() {
        return Err(ProxyEnvError::Detection(
            "active proxy observation is stale or last scan failed".into(),
        ));
    }
    Ok(obs.context)
}

/// Runs a live proxy discovery outside the Store lock and returns a verified context
/// only if discovery succeeds.
pub fn refresh_and_verify() -> Result<ActiveProxyContext> {
    refresh_store()?;
    verified_snapshot()
}

/// Expectation tuple for atomic Phase-4 remote upstream migration CAS against
/// `ActiveProxyStore` (C-F06). Lock order is strictly:
/// `remote_bridge::Store` -> `ActiveProxyStore` -> `Session::connections`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationSelectionExpectation {
    pub candidate_id: String,
    pub expected_revision: u64,
    pub expected_scan_seq: u64,
    pub expected_endpoint: ProxyEndpoint,
    pub expected_client_identity: Option<String>,
    pub expected_instance_id: Option<String>,
}

/// Authoritative snapshot returned by `commit_migration_selection` so remote
/// migration binds strictly to the finalized `ActiveProxyStore` candidate
/// rather than an earlier Phase-2 clone (C-F06).
#[derive(Debug, Clone)]
pub struct MigrationSelectionCommit {
    pub context: ActiveProxyContext,
    pub candidate: ProxyCandidate,
    pub previous_candidate: Option<ProxyCandidate>,
    pub previous_source: SelectionSource,
    pub mutated: bool,
}

/// Typed error returned by `commit_migration_selection_transaction` separating
/// `ActiveProxyStore` CAS/freshness failures from downstream Relay publish
/// failures (C-R06).
#[derive(Debug)]
pub enum MigrationTransactionError<E> {
    Selection(ProxyEnvError),
    Publish(E),
}

/// Runs a live proxy discovery outside the Store lock and returns the verified
/// active context, freshly observed candidates, and `applied_scan_seq` captured
/// under the same Store lock snapshot for C-F06 Phase-4 CAS validation.
pub fn refresh_and_verify_with_candidates_and_seq(
) -> Result<(ActiveProxyContext, Vec<ProxyCandidate>, u64)> {
    refresh_store()?;
    with_snapshot(|store| {
        if store.observation_freshness != ObservationFreshness::Current {
            return Err(ProxyEnvError::Detection(
                "active proxy observation is stale or last scan failed".into(),
            ));
        }
        Ok((
            store.context.clone(),
            store.candidates.clone(),
            store.applied_scan_seq,
        ))
    })
}

fn find_migration_candidate_in_store(
    store: &ActiveProxyStore,
    candidate_id: &str,
) -> Option<ProxyCandidate> {
    store
        .candidates
        .iter()
        .find(|candidate| candidate.id == candidate_id && usable(candidate))
        .or_else(|| {
            store
                .context
                .available_candidate()
                .filter(|candidate| candidate.id == candidate_id && usable(candidate))
        })
        .or_else(|| {
            store
                .context
                .recovery_candidate
                .as_ref()
                .filter(|candidate| candidate.id == candidate_id && usable(candidate))
        })
        .cloned()
}

fn candidate_matches_expectation(
    candidate: &ProxyCandidate,
    expectation: &MigrationSelectionExpectation,
) -> bool {
    usable(candidate)
        && candidate.id == expectation.candidate_id
        && endpoint(candidate) == expectation.expected_endpoint
        && candidate.client_identity == expectation.expected_client_identity
        && candidate.instance_id == expectation.expected_instance_id
}

fn commit_migration_selection_in(
    store: &mut ActiveProxyStore,
    expectation: &MigrationSelectionExpectation,
) -> Result<MigrationSelectionCommit> {
    if store.observation_freshness != ObservationFreshness::Current {
        return Err(ProxyEnvError::Detection(
            "active proxy observation is stale or last scan failed".into(),
        ));
    }
    if store.context.revision != expectation.expected_revision
        || store.applied_scan_seq != expectation.expected_scan_seq
    {
        return Err(ProxyEnvError::ActiveProxyChanged);
    }
    let matched = find_migration_candidate_in_store(store, &expectation.candidate_id)
        .ok_or(ProxyEnvError::ActiveProxyMissing)?;
    if !candidate_matches_expectation(&matched, expectation) {
        return Err(ProxyEnvError::ActiveProxyChanged);
    }
    let previous_candidate = store.context.candidate.clone();
    let previous_source = store.context.selection_source;
    if store.context.selected_candidate_id.as_deref() == Some(expectation.candidate_id.as_str())
        && store.context.available
        && store
            .context
            .candidate
            .as_ref()
            .is_some_and(|current| same_identity(current, &matched))
    {
        return Ok(MigrationSelectionCommit {
            context: store.context.clone(),
            candidate: matched,
            previous_candidate,
            previous_source,
            mutated: false,
        });
    }
    store.select(matched.clone(), SelectionSource::User);
    Ok(MigrationSelectionCommit {
        context: store.context.clone(),
        candidate: matched,
        previous_candidate,
        previous_source,
        mutated: true,
    })
}

fn rollback_migration_selection_in(
    store: &mut ActiveProxyStore,
    committed_revision: u64,
    previous_candidate: Option<ProxyCandidate>,
    previous_source: SelectionSource,
) -> bool {
    if store.context.revision != committed_revision {
        return false;
    }
    store.selection_epoch += 1;
    let next_revision = store.context.revision + 1;
    match previous_candidate {
        Some(prev) => {
            let live = store
                .candidates
                .iter()
                .find(|candidate| same_identity(&prev, candidate) && usable(candidate))
                .cloned();
            let (candidate, available) = match live {
                Some(current) => (current, true),
                None => (prev, false),
            };
            store.context = ActiveProxyContext {
                selected_candidate_id: Some(candidate.id.clone()),
                available,
                candidate: Some(candidate),
                selection_source: previous_source,
                revision: next_revision,
                recovery_candidate: None,
                recovery_reason: None,
            };
        }
        None => {
            store.context = ActiveProxyContext {
                selected_candidate_id: None,
                available: false,
                candidate: None,
                selection_source: previous_source,
                revision: next_revision,
                recovery_candidate: None,
                recovery_reason: None,
            };
        }
    }
    true
}

fn commit_migration_selection_transaction_in<T, E, FPublish>(
    store: &mut ActiveProxyStore,
    expectation: &MigrationSelectionExpectation,
    publish_relay: FPublish,
) -> std::result::Result<(MigrationSelectionCommit, T), MigrationTransactionError<E>>
where
    FPublish: FnOnce(&MigrationSelectionCommit) -> std::result::Result<T, E>,
{
    let commit = commit_migration_selection_in(store, expectation)
        .map_err(MigrationTransactionError::Selection)?;
    match publish_relay(&commit) {
        Ok(published) => Ok((commit, published)),
        Err(error) => {
            if commit.mutated {
                rollback_migration_selection_in(
                    store,
                    commit.context.revision,
                    commit.previous_candidate,
                    commit.previous_source,
                );
            }
            Err(MigrationTransactionError::Publish(error))
        }
    }
}

/// Atomically verifies `expectation`, commits the selection inside
/// `ActiveProxyStore`, AND executes `publish_relay` WHILE STILL HOLDING the
/// `ActiveProxyStore` mutex so no concurrent selection or scan can interleave
/// between CAS and `Session::connections` `RouteBinding` publication (C-R06).
///
/// Lock hierarchy is strictly preserved:
/// `remote_bridge::Store` -> `ActiveProxyStore` -> `Session::connections`.
/// `publish_relay` MUST perform only bounded in-memory checks and
/// `Session::connections` publication (zero network/process I/O).
/// On `publish_relay` error, compensation runs inside the SAME critical section.
pub fn commit_migration_selection_transaction<T, E, FPublish>(
    expectation: &MigrationSelectionExpectation,
    publish_relay: FPublish,
) -> std::result::Result<(MigrationSelectionCommit, T), MigrationTransactionError<E>>
where
    FPublish: FnOnce(&MigrationSelectionCommit) -> std::result::Result<T, E>,
{
    let store_lock = STORE.get_or_init(|| Mutex::new(ActiveProxyStore::default()));
    let mut store = store_lock.lock().map_err(|_| {
        MigrationTransactionError::Selection(ProxyEnvError::Detection(
            "active proxy state is unavailable".into(),
        ))
    })?;
    commit_migration_selection_transaction_in(&mut store, expectation, publish_relay)
}

#[cfg(test)]
pub(crate) struct TestActiveProxyStore(Mutex<ActiveProxyStore>);

#[cfg(test)]
impl TestActiveProxyStore {
    pub(crate) fn new_with_scan(
        candidates: Vec<ProxyCandidate>,
        selected_id: &str,
        source: SelectionSource,
    ) -> (Self, ActiveProxyContext, u64) {
        let mut store = ActiveProxyStore::default();
        let initial = candidates
            .iter()
            .find(|c| c.id == selected_id)
            .cloned()
            .expect("selected candidate");
        store.select(initial, source);
        let (epoch, seq, _) = store.begin_scan();
        assert!(store.apply_scan_if_current(epoch, seq, candidates, None, true));
        let ctx = store.context.clone();
        let applied_seq = store.applied_scan_seq;
        (Self(Mutex::new(store)), ctx, applied_seq)
    }

    pub(crate) fn snapshot_with_candidates_and_seq(
        &self,
    ) -> (ActiveProxyContext, Vec<ProxyCandidate>, u64) {
        let store = self.0.lock().expect("test store lock");
        (
            store.context.clone(),
            store.candidates.clone(),
            store.applied_scan_seq,
        )
    }

    pub(crate) fn select_user(&self, candidate: ProxyCandidate) -> ActiveProxyContext {
        let mut store = self.0.lock().expect("test store lock");
        store.select(candidate, SelectionSource::User);
        store.context.clone()
    }

    pub(crate) fn try_select_user(
        &self,
        candidate: ProxyCandidate,
    ) -> std::result::Result<ActiveProxyContext, ()> {
        let mut store = self.0.try_lock().map_err(|_| ())?;
        store.select(candidate, SelectionSource::User);
        Ok(store.context.clone())
    }

    pub(crate) fn apply_fresh_scan(&self, candidates: Vec<ProxyCandidate>) -> u64 {
        let mut store = self.0.lock().expect("test store lock");
        let (epoch, seq, _) = store.begin_scan();
        let _ = store.apply_scan_if_current(epoch, seq, candidates, None, true);
        store.applied_scan_seq
    }

    pub(crate) fn commit_transaction<T, E, FPublish>(
        &self,
        expectation: &MigrationSelectionExpectation,
        publish_relay: FPublish,
    ) -> std::result::Result<(MigrationSelectionCommit, T), MigrationTransactionError<E>>
    where
        FPublish: FnOnce(&MigrationSelectionCommit) -> std::result::Result<T, E>,
    {
        let mut store = self.0.lock().expect("test store lock");
        commit_migration_selection_transaction_in(&mut store, expectation, publish_relay)
    }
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

fn verify_target_candidate_in_scan(
    target: &ProxyCandidate,
    fresh_candidates: &[ProxyCandidate],
) -> Result<ProxyCandidate> {
    if let Some(matched) = fresh_candidates
        .iter()
        .find(|candidate| same_identity(target, candidate) && usable(candidate))
    {
        return Ok(matched.clone());
    }
    // Check whether the endpoint is now owned by another instance or client.
    let endpoint_occupied_by_other = fresh_candidates.iter().any(|candidate| {
        candidate.host == target.host && candidate.port == target.port && candidate.listening
    });
    if endpoint_occupied_by_other {
        Err(ProxyEnvError::ActiveProxyChanged)
    } else {
        Err(ProxyEnvError::ActiveProxyMissing)
    }
}

fn select_and_apply_with<FInspect, FDetect, FApply>(
    store_lock: &Mutex<ActiveProxyStore>,
    candidate_id: &str,
    expected_revision: Option<u64>,
    inspect: FInspect,
    detect_fresh: FDetect,
    apply_env: FApply,
) -> Result<ProxyCandidate>
where
    FInspect: FnOnce(&ProxyEndpoint) -> Result<super::ProxyEndpointInspection>,
    FDetect: FnOnce() -> Result<Vec<ProxyCandidate>>,
    FApply: FnOnce(&ProxyCandidate) -> Result<()>,
{
    let (started_selection_epoch, tx_scan_seq, candidate) = {
        let mut store = store_lock
            .lock()
            .map_err(|_| ProxyEnvError::Detection("active proxy state is unavailable".into()))?;
        if expected_revision.is_some_and(|revision| revision != store.context.revision) {
            return Err(ProxyEnvError::ActiveProxyChanged);
        }
        let target = store
            .candidates
            .iter()
            .find(|candidate| candidate.id == candidate_id && usable(candidate))
            .cloned()
            .ok_or(ProxyEnvError::ActiveProxyMissing)?;
        store.next_scan_seq += 1;
        (store.selection_epoch, store.next_scan_seq, target)
    };

    // Re-verify live endpoint protocol AND process/client ownership outside the store lock
    // immediately prior to mutating user environment variables.
    let inspection = inspect(&endpoint(&candidate))?;
    if !inspection.listening || !inspection.protocol_matches {
        return Err(ProxyEnvError::ActiveProxyMissing);
    }
    let fresh_candidates = match detect_fresh() {
        Ok(candidates) => candidates,
        Err(error) => {
            if let Ok(mut store) = store_lock.lock() {
                store.record_scan_failure(started_selection_epoch, tx_scan_seq);
            }
            return Err(error);
        }
    };
    let verified = verify_target_candidate_in_scan(&candidate, &fresh_candidates)?;

    let mut store = store_lock
        .lock()
        .map_err(|_| ProxyEnvError::Detection("active proxy state is unavailable".into()))?;
    if store.selection_epoch != started_selection_epoch
        || expected_revision.is_some_and(|revision| revision != store.context.revision)
    {
        return Err(ProxyEnvError::ActiveProxyChanged);
    }
    // Linearize against concurrent scans: if a newer scan committed while this
    // transaction inspected outside the lock, re-verify against the newer observation
    // and never overwrite store.candidates with an older scan snapshot.
    let final_verified = if tx_scan_seq <= store.applied_scan_seq {
        verify_target_candidate_in_scan(&candidate, &store.candidates)?
    } else {
        verified
    };
    apply_env(&final_verified)?;
    if tx_scan_seq > store.applied_scan_seq {
        store.applied_scan_seq = tx_scan_seq;
        store.candidates = fresh_candidates;
    }
    store.select(final_verified.clone(), SelectionSource::User);
    Ok(final_verified)
}

/// Atomically verifies the target candidate's live protocol and process/client identity,
/// applies environment variables (with snapshot + rollback inside EnvironmentManager),
/// and commits the selection.
pub fn select_and_apply(
    candidate_id: &str,
    expected_revision: Option<u64>,
    selected: &[ProxyVariable],
) -> Result<ProxyEnvironmentStatus> {
    refresh_store()?;
    let store_lock = STORE.get_or_init(|| Mutex::new(ActiveProxyStore::default()));
    select_and_apply_with(
        store_lock,
        candidate_id,
        expected_revision,
        super::inspect_endpoint,
        super::detect,
        |candidate| {
            ProxyEnvironmentService::sync(
                &candidate.host,
                candidate.port,
                candidate.protocol,
                selected,
            )
            .map(|_| ())
        },
    )?;
    with_snapshot(|store| store.status(selected))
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
        let (started_epoch, scan_seq, _) = store.begin_scan();

        // User explicitly selects a different proxy while the earlier scan was in flight.
        store.select(candidate(10809, 2), SelectionSource::User);
        let user_revision = store.context.revision;

        // Stale scan arrives with only the old candidate; must be discarded.
        let applied = store.apply_scan_if_current(
            started_epoch,
            scan_seq,
            vec![candidate(7897, 1)],
            None,
            false,
        );
        assert!(!applied);
        assert_eq!(store.context.candidate.as_ref().unwrap().port, 10809);
        assert_eq!(store.context.revision, user_revision);
    }

    #[test]
    fn out_of_order_concurrent_scans_cannot_overwrite_newer_observation() {
        let mut store = ActiveProxyStore::default();
        let initial = known_client(1);
        store.select(initial.clone(), SelectionSource::User);

        // Scan 1 starts first (slow), scan 2 starts second (fast).
        let (epoch1, seq1, _) = store.begin_scan();
        let (epoch2, seq2, _) = store.begin_scan();
        assert!(seq2 > seq1);

        // Scan 2 finishes first observing a restarted client (pid 20).
        let newer = known_client(20);
        assert!(store.apply_scan_if_current(epoch2, seq2, vec![newer.clone()], None, false));
        let rev_after_scan2 = store.context.revision;
        assert_eq!(store.context.candidate.as_ref().unwrap().pid, Some(20));

        // Scan 1 arrives late with stale pid 1; MUST be rejected without altering state or revision.
        assert!(!store.apply_scan_if_current(epoch1, seq1, vec![initial], None, false));
        assert_eq!(store.context.candidate.as_ref().unwrap().pid, Some(20));
        assert_eq!(store.context.revision, rev_after_scan2);
    }

    #[test]
    fn multi_instance_same_client_ambiguity_refuses_auto_recovery() {
        let mut store = ActiveProxyStore::default();
        let first = known_client(1);
        store.select(first, SelectionSource::User);

        // Two distinct running instances share the exact same client_identity.
        let instance_a = known_client(10);
        let mut instance_b = known_client(20);
        instance_b.port = 7898;
        instance_b.id = "127.0.0.1:7898:20:Mixed".into();
        store.reconcile(vec![instance_a, instance_b], None);
        assert!(!store.context.available);
        assert!(store.context.recovery_candidate.is_none());
        assert_eq!(
            store.context.recovery_reason,
            Some(ProxyRecoveryReason::AmbiguousCandidates)
        );
    }

    #[test]
    fn category_name_and_icon_without_trusted_identity_never_auto_recover() {
        let mut store = ActiveProxyStore::default();
        let mut weak_prev = known_client(1);
        weak_prev.client_identity = None;
        store.select(weak_prev, SelectionSource::User);

        let mut weak_next = known_client(2);
        weak_next.client_identity = None;
        store.reconcile(vec![weak_next], None);
        assert!(!store.context.available);
    }

    #[test]
    fn select_and_apply_rechecks_target_identity_instance_and_concurrent_changes() {
        let ok_inspection = |_ep: &ProxyEndpoint| {
            Ok(super::super::ProxyEndpointInspection {
                listening: true,
                detected_protocol: ProxyProtocol::Mixed,
                protocol_matches: true,
            })
        };

        let target = known_client(10);
        let other = candidate(10809, 2);

        // 1. Candidate disappears before apply -> ActiveProxyMissing, env & selection untouched.
        let lock = Mutex::new(ActiveProxyStore::default());
        lock.lock()
            .unwrap()
            .reconcile(vec![other.clone(), target.clone()], None);
        let rev = lock.lock().unwrap().context.revision;
        let mut applied = false;
        let res = select_and_apply_with(
            &lock,
            &target.id,
            Some(rev),
            ok_inspection,
            || Ok(vec![other.clone()]),
            |_| {
                applied = true;
                Ok(())
            },
        );
        assert!(matches!(res, Err(ProxyEnvError::ActiveProxyMissing)));
        assert!(!applied);
        assert_eq!(
            lock.lock()
                .unwrap()
                .context
                .candidate
                .as_ref()
                .unwrap()
                .port,
            10809
        );

        // 2. Candidate PID/instance changed (or hijacked by another client) on same port -> ActiveProxyChanged.
        let mut hijacked = target.clone();
        hijacked.instance_id = Some("10:9999".into());
        hijacked.client_identity = Some("client:v2rayn:abcd".into());
        let res = select_and_apply_with(
            &lock,
            &target.id,
            Some(rev),
            ok_inspection,
            || Ok(vec![other.clone(), hijacked]),
            |_| {
                applied = true;
                Ok(())
            },
        );
        assert!(matches!(res, Err(ProxyEnvError::ActiveProxyChanged)));
        assert!(!applied);

        // 3. Concurrent explicit selection during pre-commit recheck -> ActiveProxyChanged.
        let res = select_and_apply_with(
            &lock,
            &target.id,
            Some(rev),
            ok_inspection,
            || {
                lock.lock()
                    .unwrap()
                    .select(other.clone(), SelectionSource::User);
                Ok(vec![other.clone(), target.clone()])
            },
            |_| {
                applied = true;
                Ok(())
            },
        );
        assert!(matches!(res, Err(ProxyEnvError::ActiveProxyChanged)));
        assert!(!applied);

        // 4. Env apply failure leaves selection unchanged.
        let rev = lock.lock().unwrap().context.revision;
        let res = select_and_apply_with(
            &lock,
            &target.id,
            Some(rev),
            ok_inspection,
            || Ok(vec![other.clone(), target.clone()]),
            |_| {
                Err(ProxyEnvError::EnvironmentApplyRolledBack(
                    "disk full".into(),
                ))
            },
        );
        assert!(matches!(
            res,
            Err(ProxyEnvError::EnvironmentApplyRolledBack(_))
        ));
        assert_eq!(
            lock.lock()
                .unwrap()
                .context
                .candidate
                .as_ref()
                .unwrap()
                .port,
            10809
        );

        // 5. Verified match commits cleanly.
        let res = select_and_apply_with(
            &lock,
            &target.id,
            Some(rev),
            ok_inspection,
            || Ok(vec![other.clone(), target.clone()]),
            |_| {
                applied = true;
                Ok(())
            },
        );
        assert!(res.is_ok());
        assert!(applied);
        assert_eq!(
            lock.lock()
                .unwrap()
                .context
                .selected_candidate_id
                .as_deref(),
            Some(target.id.as_str())
        );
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

    #[test]
    fn listener_enumeration_failure_propagates_error_and_preserves_previous_observation() {
        let lock = Mutex::new(ActiveProxyStore::default());
        let clash = known_client(10);
        lock.lock().unwrap().reconcile(vec![clash.clone()], None);
        let rev_before = lock.lock().unwrap().context.revision;

        let err = refresh_store_with(
            &lock,
            || {
                Err(ProxyEnvError::Detection(
                    "GetExtendedTcpTable failed".into(),
                ))
            },
            |_| unreachable!("inspect should not run on failed detect"),
            || false,
        );
        assert!(matches!(err, Err(ProxyEnvError::Detection(_))));

        // Previous observation and active selection remain intact (never interpreted as 0 proxies).
        let store = lock.lock().unwrap();
        assert!(store.context.available);
        assert_eq!(store.context.revision, rev_before);
        assert_eq!(store.candidates.len(), 1);
        assert_eq!(store.context.candidate.as_ref().unwrap().id, clash.id);
    }

    #[test]
    fn select_and_apply_never_overwrites_newer_scan_and_rejects_candidate_gone_in_newer_scan() {
        let lock = Mutex::new(ActiveProxyStore::default());
        let clash = known_client(10);
        let v2ray = {
            let mut c = candidate(10808, 20);
            c.client_name = Some("v2rayN".into());
            c.client_identity = Some("client:v2rayn:2222".into());
            c.instance_id = Some("20:200".into());
            c
        };
        lock.lock()
            .unwrap()
            .reconcile(vec![clash.clone(), v2ray.clone()], None);
        let rev = lock.lock().unwrap().context.revision;

        // Case 1: Newer scan adds a third candidate while select_and_apply_with is outside the lock.
        // The transaction succeeds against the newer observation and does NOT overwrite store.candidates.
        let newer_extra = {
            let mut c = candidate(10809, 30);
            c.client_name = Some("FlClash".into());
            c.client_identity = Some("client:flclash:3333".into());
            c.instance_id = Some("30:300".into());
            c
        };
        let committed = select_and_apply_with(
            &lock,
            &v2ray.id,
            Some(rev),
            |_| {
                Ok(super::super::ProxyEndpointInspection {
                    listening: true,
                    detected_protocol: ProxyProtocol::Mixed,
                    protocol_matches: true,
                })
            },
            || {
                // Simulate a newer scan committing before this transaction re-acquires the lock.
                refresh_store_with(
                    &lock,
                    || Ok(vec![clash.clone(), v2ray.clone(), newer_extra.clone()]),
                    |_| unreachable!(),
                    || false,
                )
                .unwrap();
                Ok(vec![clash.clone(), v2ray.clone()])
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(committed.id, v2ray.id);
        assert_eq!(
            lock.lock().unwrap().candidates.len(),
            3,
            "older transaction must not overwrite newer scan candidates"
        );

        // Case 2: Newer scan removes target candidate before commit; apply_env must NOT be called.
        let rev2 = lock.lock().unwrap().context.revision;
        let mut applied = false;
        let err = select_and_apply_with(
            &lock,
            &newer_extra.id,
            Some(rev2),
            |_| {
                Ok(super::super::ProxyEndpointInspection {
                    listening: true,
                    detected_protocol: ProxyProtocol::Mixed,
                    protocol_matches: true,
                })
            },
            || {
                refresh_store_with(
                    &lock,
                    || Ok(vec![clash.clone(), v2ray.clone()]),
                    |_| unreachable!(),
                    || false,
                )
                .unwrap();
                Ok(vec![clash.clone(), v2ray.clone(), newer_extra.clone()])
            },
            |_| {
                applied = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            !applied,
            "apply_env must not run when newer scan removed candidate"
        );
        assert!(matches!(err, ProxyEnvError::ActiveProxyMissing));
    }

    #[test]
    fn scan_failure_marks_observation_stale_while_preserving_diagnostic_snapshot_and_ordering() {
        let lock = Mutex::new(ActiveProxyStore::default());
        assert_eq!(
            lock.lock().unwrap().observation_freshness,
            ObservationFreshness::Historical
        );

        let clash = {
            let mut c = candidate(7897, 10);
            c.client_name = Some("Clash Verge Rev".into());
            c.client_identity = Some("client:clash-verge-rev:1111".into());
            c.instance_id = Some("10:100".into());
            c
        };
        refresh_store_with(
            &lock,
            || Ok(vec![clash.clone()]),
            |_| unreachable!(),
            || false,
        )
        .unwrap();
        {
            let store = lock.lock().unwrap();
            assert_eq!(store.observation_freshness, ObservationFreshness::Current);
            assert!(store.context.available);
        }

        // Subsequent discovery failure marks observation ScanFailed while keeping retained snapshot.
        let err = refresh_store_with(
            &lock,
            || {
                Err(ProxyEnvError::Detection(
                    "listener enumeration failed".into(),
                ))
            },
            |_| unreachable!(),
            || false,
        )
        .unwrap_err();
        assert!(matches!(err, ProxyEnvError::Detection(_)));
        {
            let store = lock.lock().unwrap();
            assert_eq!(
                store.observation_freshness,
                ObservationFreshness::ScanFailed
            );
            assert_eq!(
                store.context.candidate.as_ref().map(|c| c.port),
                Some(7897),
                "retained historical snapshot must remain available for diagnostics"
            );
        }

        // Older scan failure finishing after a newer successful scan must NOT downgrade Current.
        let (epoch_old, seq_old, _) = lock.lock().unwrap().begin_scan();
        refresh_store_with(
            &lock,
            || Ok(vec![clash.clone()]),
            |_| unreachable!(),
            || false,
        )
        .unwrap();
        {
            let mut store = lock.lock().unwrap();
            assert_eq!(store.observation_freshness, ObservationFreshness::Current);
            store.record_scan_failure(epoch_old, seq_old);
            assert_eq!(
                store.observation_freshness,
                ObservationFreshness::Current,
                "stale older scan failure must not overwrite newer Current observation"
            );
        }
    }

    /// C-F06 (R20/R21/R22/R23): Migration CAS verifies revision, applied_scan_seq,
    /// endpoint, client_identity, and instance_id atomically and supports
    /// version-checked conditional compensation without overwriting newer user edits.
    #[test]
    fn c_f06_active_proxy_store_migration_cas_and_conditional_rollback() {
        let mut store = ActiveProxyStore::default();
        let clash = known_client(100);
        let mut v2ray = candidate(10809, 200);
        v2ray.id = "127.0.0.1:10809:200:Mixed".into();
        v2ray.client_identity = Some("client:v2rayn".into());
        v2ray.instance_id = Some("200:5000".into());

        let (epoch, seq, _) = store.begin_scan();
        assert!(store.apply_scan_if_current(
            epoch,
            seq,
            vec![clash.clone(), v2ray.clone()],
            None,
            false
        ));
        store.select(clash.clone(), SelectionSource::User);
        let rev_before = store.context.revision;
        let (epoch2, seq2, _) = store.begin_scan();
        assert!(store.apply_scan_if_current(
            epoch2,
            seq2,
            vec![clash.clone(), v2ray.clone()],
            None,
            true
        ));

        let good_exp = MigrationSelectionExpectation {
            candidate_id: v2ray.id.clone(),
            expected_revision: rev_before,
            expected_scan_seq: seq2,
            expected_endpoint: endpoint(&v2ray),
            expected_client_identity: v2ray.client_identity.clone(),
            expected_instance_id: v2ray.instance_id.clone(),
        };

        // 1. Wrong revision, wrong scan_seq, wrong identity, wrong instance_id, wrong endpoint MUST reject!
        let mut bad_rev = good_exp.clone();
        bad_rev.expected_revision = rev_before + 99;
        assert!(matches!(
            commit_migration_selection_in(&mut store, &bad_rev),
            Err(ProxyEnvError::ActiveProxyChanged)
        ));

        let mut bad_seq = good_exp.clone();
        bad_seq.expected_scan_seq = seq2 - 1;
        assert!(matches!(
            commit_migration_selection_in(&mut store, &bad_seq),
            Err(ProxyEnvError::ActiveProxyChanged)
        ));

        let mut bad_id = good_exp.clone();
        bad_id.expected_client_identity = Some("client:other".into());
        assert!(matches!(
            commit_migration_selection_in(&mut store, &bad_id),
            Err(ProxyEnvError::ActiveProxyChanged)
        ));

        let mut bad_inst = good_exp.clone();
        bad_inst.expected_instance_id = Some("999:9999".into());
        assert!(matches!(
            commit_migration_selection_in(&mut store, &bad_inst),
            Err(ProxyEnvError::ActiveProxyChanged)
        ));

        let mut bad_ep = good_exp.clone();
        bad_ep.expected_endpoint.port = 10810;
        assert!(matches!(
            commit_migration_selection_in(&mut store, &bad_ep),
            Err(ProxyEnvError::ActiveProxyChanged)
        ));
        assert_eq!(
            store.context.selected_candidate_id.as_deref(),
            Some(clash.id.as_str())
        );

        // 2. Valid expectation commits cleanly & conditional rollback restores Clash when revision matches!
        let committed = commit_migration_selection_in(&mut store, &good_exp).expect("CAS commit");
        assert!(committed.mutated);
        assert_eq!(committed.candidate.id, v2ray.id);
        assert_eq!(
            store.context.selected_candidate_id.as_deref(),
            Some(v2ray.id.as_str())
        );
        assert!(rollback_migration_selection_in(
            &mut store,
            committed.context.revision,
            committed.previous_candidate.clone(),
            committed.previous_source,
        ));
        assert_eq!(
            store.context.selected_candidate_id.as_deref(),
            Some(clash.id.as_str())
        );
        assert!(store.context.available);

        // 3. Conditional rollback REFUSES to overwrite a newer explicit user selection!
        let rev_after_rb = store.context.revision;
        let (epoch3, seq3, _) = store.begin_scan();
        assert!(store.apply_scan_if_current(
            epoch3,
            seq3,
            vec![clash.clone(), v2ray.clone()],
            None,
            true
        ));
        let exp2 = MigrationSelectionExpectation {
            expected_revision: rev_after_rb,
            expected_scan_seq: seq3,
            ..good_exp
        };
        let committed2 = commit_migration_selection_in(&mut store, &exp2).expect("second commit");
        // Simulate a newer user selection arriving before compensation runs:
        let newer = candidate(19000, 300);
        store.select(newer.clone(), SelectionSource::User);
        assert!(
            !rollback_migration_selection_in(
                &mut store,
                committed2.context.revision,
                committed2.previous_candidate,
                committed2.previous_source,
            ),
            "stale rollback must never overwrite a newer user selection"
        );
        assert_eq!(
            store.context.selected_candidate_id.as_deref(),
            Some(newer.id.as_str())
        );
    }
}
