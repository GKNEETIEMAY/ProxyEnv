//! Unified transactional restore engine (DF-A – DF-F).
//!
//! ONE restore engine serves:
//! - Live disconnect preview & execution (`FullRestore`, `PartialRestore`, `RetainConfiguration`)
//! - Historical retained-settings preview & execution (same builder + same executor)
//! - Typed Config Diff (`original`, `session_before`, `written`, `current`, `desired`)
//! - Fallible data-plane cutoff (never falsely reports `data_plane_closed = true`)
//! - Authoritative plan binding (`plan_id`, `change_set_digest`, TTL, generation/revision)

use super::{
    journal::RecoveryJournal,
    model::{
        compute_change_set_digest, compute_plan_digest, diff_value_from_canonical,
        diff_value_from_original, safe_display_scope, validate_retention_dependencies,
        CompareState, DeviceRecoveryProfile, DiffValue, ExecutionClass, ExecutionOutcome,
        ExitRestoreMode, ManagedResourceKind, ManagedResourceRecord, ObservationStatus,
        OriginalValue, PreviewExecutableStatus, PreviewItemAction, ReadReason, RecoveryRisk,
        ResourceOwnership, ResourceState, RestoreItemResult, RestorePreview, RestorePreviewItem,
        RestoreReport, TargetPlatformKind,
    },
    platform_policy::{
        can_interrupt_remote_desktop, can_interrupt_ssh, is_kind_applicable_for_execution,
        manual_guidance_for_record,
    },
};
use crate::features::remote_bridge::BridgeResult;
use std::collections::{BTreeSet, HashMap, HashSet};

pub const PREVIEW_PLAN_TTL_SECS: u64 = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedResource {
    pub reachable: bool,
    pub privileged: bool,
    pub authorization_active: bool,
    pub in_use_by_others: bool,
    /// `Some(value)` if resource currently exists with that canonical value,
    /// `None` if resource is currently absent (only valid when `observation_status == LiveVerified`).
    pub current_value: Option<String>,
    pub observation_status: ObservationStatus,
    pub read_reason: Option<ReadReason>,
    pub observed_at: Option<u64>,
}

impl ObservedResource {
    pub fn live(
        privileged: bool,
        authorization_active: bool,
        in_use_by_others: bool,
        current_value: Option<String>,
        observed_at: u64,
    ) -> Self {
        Self {
            reachable: true,
            privileged,
            authorization_active,
            in_use_by_others,
            current_value,
            observation_status: ObservationStatus::LiveVerified,
            read_reason: None,
            observed_at: Some(observed_at),
        }
    }

    pub fn unverified(
        reachable: bool,
        privileged: bool,
        authorization_active: bool,
        status: ObservationStatus,
        reason: ReadReason,
        observed_at: u64,
    ) -> Self {
        Self {
            reachable,
            privileged,
            authorization_active,
            in_use_by_others: false,
            current_value: None,
            observation_status: status,
            read_reason: Some(reason),
            observed_at: Some(observed_at),
        }
    }

    pub fn is_live_verified(&self) -> bool {
        self.reachable
            && matches!(
                self.observation_status,
                ObservationStatus::LiveVerified | ObservationStatus::StaleCached
            )
            && self.read_reason.is_none()
    }

    pub fn matches_original(&self, original: &OriginalValue) -> bool {
        if !self.is_live_verified() {
            return false;
        }
        match original {
            OriginalValue::Known(expected) => {
                self.current_value.as_deref() == Some(expected.as_str())
            }
            OriginalValue::Absent => self.current_value.is_none(),
            OriginalValue::Unknown => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoReceipt {
    Verified,
    #[allow(dead_code)]
    DispatchedUnverified {
        task_id: String,
        guidance: String,
    },
    #[allow(dead_code)]
    DeliveryUnknown {
        reason: String,
        guidance: String,
    },
    UnverifiedPending {
        guidance: String,
    },
    #[allow(dead_code)]
    AuthorizationRevoked,
    Conflict {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

/// Platform / test adapter invoked by the single `RestoreEngine` to inspect
/// live resource state (CAS) and execute verified rollbacks.
pub trait ResourceAdapter {
    fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource;
    fn apply_undo(&mut self, record: &ManagedResourceRecord) -> UndoReceipt;
}

/// Adapter backed by a short-lived observation snapshot (used when recomputing
/// mode / checkbox selections in the dialog without re-running slow SSH probes).
pub struct CachedObservationAdapter {
    observations: HashMap<String, ObservedResource>,
    now: u64,
}

impl CachedObservationAdapter {
    pub fn new(observations: HashMap<String, ObservedResource>, now: u64) -> Self {
        Self { observations, now }
    }
}

impl ResourceAdapter for CachedObservationAdapter {
    fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        if let Some(obs) = self.observations.get(&record.resource_id) {
            let mut cloned = obs.clone();
            if cloned.observation_status == ObservationStatus::LiveVerified {
                cloned.observation_status = ObservationStatus::StaleCached;
            }
            cloned
        } else {
            ObservedResource::unverified(
                false,
                !record.kind.requires_elevated_privilege(),
                false,
                ObservationStatus::Offline,
                ReadReason::Offline,
                self.now,
            )
        }
    }

    fn apply_undo(&mut self, _record: &ManagedResourceRecord) -> UndoReceipt {
        UndoReceipt::Failed {
            reason: "previewAdapterReadOnly".to_owned(),
        }
    }
}

fn new_plan_id() -> String {
    let mut nonce = [0u8; 16];
    if getrandom::fill(&mut nonce).is_ok() {
        format!("plan-{}", hex::encode(nonce))
    } else {
        "plan-fallback".to_owned()
    }
}

fn classify_execution_class(
    record: &ManagedResourceRecord,
    platform: TargetPlatformKind,
    auto_restorable: bool,
) -> ExecutionClass {
    if !auto_restorable {
        return ExecutionClass::ManualOnly;
    }
    match record.kind {
        ManagedResourceKind::KnownHostsEntry => ExecutionClass::LocalDirect,
        ManagedResourceKind::OpenSshServerInstall
        | ManagedResourceKind::SshdServiceState
        | ManagedResourceKind::SshdStartupType
        | ManagedResourceKind::FirewallRule
        | ManagedResourceKind::NetworkProfileCategory => {
            if platform == TargetPlatformKind::Windows {
                ExecutionClass::TargetOneShot
            } else {
                ExecutionClass::RemoteElevated
            }
        }
        ManagedResourceKind::DedicatedAuthorizedKey
        | ManagedResourceKind::HelperStaticFiles
        | ManagedResourceKind::AiToolConfig
        | ManagedResourceKind::AiToolTemplate
        | ManagedResourceKind::ProjectedSkill => ExecutionClass::RemoteUser,
    }
}

fn compute_item_risks(
    platform: TargetPlatformKind,
    record: &ManagedResourceRecord,
    selected_action: PreviewItemAction,
    executable_status: PreviewExecutableStatus,
    observed: &ObservedResource,
) -> Vec<RecoveryRisk> {
    if selected_action != PreviewItemAction::Restore
        || matches!(
            executable_status,
            PreviewExecutableStatus::PlatformBlocked
                | PreviewExecutableStatus::AlreadyRestored
                | PreviewExecutableStatus::ConflictSkipped
                | PreviewExecutableStatus::ManualOnly
                | PreviewExecutableStatus::WillRetain
        )
    {
        return Vec::new();
    }
    let mut risks = BTreeSet::new();
    if can_interrupt_ssh(platform, record.kind) {
        risks.insert(RecoveryRisk::MayInterruptSsh);
    }
    if can_interrupt_remote_desktop(platform, record.kind) {
        risks.insert(RecoveryRisk::MayInterruptRemoteDesktop);
    }
    if record.kind.requires_elevated_privilege() && !observed.privileged {
        risks.insert(RecoveryRisk::RequiresAdminPrivilege);
    }
    if !observed.reachable {
        risks.insert(RecoveryRisk::OfflinePending);
    }
    risks.into_iter().collect()
}

pub struct RestoreEngine;

impl RestoreEngine {
    /// Offline deterministic preview wrapper preserved for unit tests.
    /// Does NOT fabricate live values — reports `Unknown { Offline }` when
    /// no live adapter is supplied.
    #[cfg(test)]
    pub fn build_preview(
        profile: &DeviceRecoveryProfile,
        generation: u64,
        mode: &ExitRestoreMode,
    ) -> RestorePreview {
        struct UnobservedOfflineAdapter(u64);
        impl ResourceAdapter for UnobservedOfflineAdapter {
            fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
                ObservedResource::unverified(
                    false,
                    !record.kind.requires_elevated_privilege(),
                    true,
                    ObservationStatus::Offline,
                    ReadReason::Offline,
                    self.0,
                )
            }
            fn apply_undo(&mut self, _record: &ManagedResourceRecord) -> UndoReceipt {
                UndoReceipt::Failed {
                    reason: "previewAdapterReadOnly".to_owned(),
                }
            }
        }
        let mut adapter = UnobservedOfflineAdapter(profile.updated_at);
        let (mut preview, _) = Self::build_live_preview(
            profile,
            generation,
            mode,
            false,
            profile.updated_at,
            &mut adapter,
        );
        // Keep exact record-set digest for legacy unit tests that call `build_preview` -> `execute`.
        preview.change_set_digest = compute_change_set_digest(&profile.device_id, &profile.records);
        preview
    }

    /// Unified authoritative preview builder shared by BOTH live disconnect
    /// (`disconnect_preview`) AND historical device recovery (`restore_retained_preview`).
    ///
    /// Performs live per-item inspection via `adapter` (outside `Store` lock),
    /// computes typed four-value Config Diff, dependency conflicts, conditional
    /// risks, cryptographic `plan_id` & full `change_set_digest`, and returns the
    /// collected observation snapshot for bounded UI recalculation.
    pub fn build_live_preview<A: ResourceAdapter>(
        profile: &DeviceRecoveryProfile,
        generation: u64,
        mode: &ExitRestoreMode,
        is_live_session: bool,
        now: u64,
        adapter: &mut A,
    ) -> (RestorePreview, HashMap<String, ObservedResource>) {
        let retain_set: HashSet<String> = match mode {
            ExitRestoreMode::FullRestore => HashSet::new(),
            ExitRestoreMode::PartialRestore {
                retain_resource_ids,
            } => retain_resource_ids.iter().cloned().collect(),
            ExitRestoreMode::RetainConfiguration => profile
                .records
                .iter()
                .filter(|r| r.retainable && r.can_auto_restore())
                .map(|r| r.resource_id.clone())
                .collect(),
        };

        let conflicts = match mode {
            ExitRestoreMode::PartialRestore { .. } => {
                validate_retention_dependencies(&profile.records, &retain_set)
            }
            _ => Vec::new(),
        };

        let mut visible_records: Vec<&ManagedResourceRecord> = profile
            .records
            .iter()
            .filter(|r| r.state != ResourceState::Restored)
            .collect();
        visible_records.sort_by(|a, b| {
            a.kind
                .restore_phase_rank()
                .cmp(&b.kind.restore_phase_rank())
                .then_with(|| a.resource_id.cmp(&b.resource_id))
        });

        let mut observations = HashMap::with_capacity(visible_records.len());
        let mut any_reachable = is_live_session;
        let mut aggregated_risks = BTreeSet::new();
        let mut items = Vec::with_capacity(visible_records.len());

        for record in visible_records {
            // FINAL-10: Strict target-platform applicability gate — Windows-only
            // resources MUST NEVER enter a Linux/macOS/Unknown auto-restore queue!
            let platform_applicable =
                is_kind_applicable_for_execution(profile.platform, record.kind)
                    && (record.platform == TargetPlatformKind::Unknown
                        || record.platform == profile.platform);

            let observed = if platform_applicable {
                adapter.inspect(record)
            } else {
                ObservedResource::unverified(
                    is_live_session,
                    !record.kind.requires_elevated_privilege(),
                    true,
                    ObservationStatus::Unsupported,
                    ReadReason::Unsupported,
                    now,
                )
            };
            if platform_applicable && observed.reachable {
                any_reachable = true;
            }
            observations.insert(record.resource_id.clone(), observed.clone());

            let original_diff = diff_value_from_original(record.kind, &record.original_value);
            let session_before_diff = record
                .session_before_value
                .as_ref()
                .filter(|sb| *sb != &record.original_value)
                .map(|sb| diff_value_from_original(record.kind, sb));
            let written_diff =
                diff_value_from_canonical(record.kind, Some(record.written_value.as_str()), false);

            let static_eligible = platform_applicable && record.can_auto_restore();
            let (compare_state, current_diff, conflict_reason) = if !platform_applicable {
                let code = if profile.platform == TargetPlatformKind::MacOsReserved {
                    "platformReserved"
                } else if profile.platform == TargetPlatformKind::Unknown {
                    "targetPlatformUnknown"
                } else {
                    "resourcePlatformMismatch"
                };
                (
                    CompareState::UnmanagedOrUnknown,
                    DiffValue::Unknown {
                        reason: ReadReason::Unsupported,
                    },
                    Some(code.to_owned()),
                )
            } else if !static_eligible {
                let current = if observed.is_live_verified() {
                    diff_value_from_canonical(record.kind, observed.current_value.as_deref(), false)
                } else {
                    DiffValue::Unknown {
                        reason: observed.read_reason.unwrap_or(ReadReason::Offline),
                    }
                };
                let reason = if record.ownership == ResourceOwnership::ExternalManual {
                    Some("externalManualChange".to_owned())
                } else if matches!(record.original_value, OriginalValue::Unknown) {
                    Some("unknownOriginalSnapshot".to_owned())
                } else {
                    Some("manualOnlyResource".to_owned())
                };
                (CompareState::UnmanagedOrUnknown, current, reason)
            } else if !observed.is_live_verified() {
                let reason = observed.read_reason.unwrap_or(if !observed.reachable {
                    ReadReason::Offline
                } else {
                    ReadReason::ReadFailed
                });
                let code = match reason {
                    ReadReason::Offline => Some("targetUnreachable".to_owned()),
                    ReadReason::PermissionDenied => Some("privilegeRequired".to_owned()),
                    ReadReason::Unsupported => Some("targetUnsupported".to_owned()),
                    ReadReason::ReadFailed
                    | ReadReason::MissingBaseline
                    | ReadReason::CorruptState => Some("readVerificationFailed".to_owned()),
                };
                (
                    CompareState::Unverified,
                    DiffValue::Unknown { reason },
                    code,
                )
            } else if observed.in_use_by_others {
                let current =
                    diff_value_from_canonical(record.kind, observed.current_value.as_deref(), true);
                (
                    CompareState::ExternalConflict,
                    current,
                    Some("inUseByOtherSession".to_owned()),
                )
            } else if observed.matches_original(&record.original_value) {
                (CompareState::AlreadyRestored, original_diff.clone(), None)
            } else if observed.current_value.as_deref() == Some(record.written_value.as_str()) {
                (CompareState::MatchesWritten, written_diff.clone(), None)
            } else {
                let current =
                    diff_value_from_canonical(record.kind, observed.current_value.as_deref(), true);
                (
                    CompareState::ExternalConflict,
                    current,
                    Some("externalModification".to_owned()),
                )
            };

            let auto_restorable = static_eligible
                && !matches!(
                    compare_state,
                    CompareState::ExternalConflict | CompareState::UnmanagedOrUnknown
                );

            let default_retain = if !platform_applicable {
                false
            } else if profile.default_retain_kinds.is_empty() {
                record.kind.default_partial_retain_for(profile.platform)
            } else {
                profile.default_retain_kinds.contains(&record.kind)
            };

            let selected_action = if !auto_restorable {
                PreviewItemAction::ManualOnly
            } else if retain_set.contains(&record.resource_id) && record.retainable {
                PreviewItemAction::Retain
            } else {
                PreviewItemAction::Restore
            };

            // FINAL-11 (Requirement 5): Strictly separate user choice (`selected_action`),
            // observed state (`compare_state` / `current_diff`), and executable status!
            // When actual current value is unknown/unverified, NEVER display `WillRestore`
            // ("将恢复") — display `NeedsReadVerification` ("待读取核验") instead!
            let executable_status = if !platform_applicable {
                PreviewExecutableStatus::PlatformBlocked
            } else if compare_state == CompareState::ExternalConflict {
                PreviewExecutableStatus::ConflictSkipped
            } else if compare_state == CompareState::UnmanagedOrUnknown || !auto_restorable {
                PreviewExecutableStatus::ManualOnly
            } else if compare_state == CompareState::AlreadyRestored {
                PreviewExecutableStatus::AlreadyRestored
            } else if selected_action == PreviewItemAction::Retain {
                PreviewExecutableStatus::WillRetain
            } else if compare_state == CompareState::Unverified
                || matches!(current_diff, DiffValue::Unknown { .. })
            {
                PreviewExecutableStatus::NeedsReadVerification
            } else {
                PreviewExecutableStatus::WillRestore
            };

            let desired_diff = match (executable_status, selected_action) {
                (PreviewExecutableStatus::PlatformBlocked, _) => current_diff.clone(),
                (PreviewExecutableStatus::AlreadyRestored, _) => original_diff.clone(),
                (PreviewExecutableStatus::ConflictSkipped, _) => current_diff.clone(),
                (PreviewExecutableStatus::ManualOnly, _) => current_diff.clone(),
                (PreviewExecutableStatus::WillRetain, _) => {
                    if observed.is_live_verified() {
                        current_diff.clone()
                    } else {
                        written_diff.clone()
                    }
                }
                (PreviewExecutableStatus::NeedsReadVerification, _) => original_diff.clone(),
                (PreviewExecutableStatus::WillRestore, _) => original_diff.clone(),
            };

            let execution_class =
                classify_execution_class(record, profile.platform, auto_restorable);
            let item_risks = compute_item_risks(
                profile.platform,
                record,
                selected_action,
                executable_status,
                &observed,
            );
            for risk in &item_risks {
                aggregated_risks.insert(*risk);
            }

            let unmodified_preexisting = record.ownership == ResourceOwnership::ExternalManual
                && matches!(compare_state, CompareState::AlreadyRestored);

            let effective_guidance = record.manual_guidance.clone().or_else(|| {
                matches!(
                    executable_status,
                    PreviewExecutableStatus::ManualOnly
                        | PreviewExecutableStatus::ConflictSkipped
                        | PreviewExecutableStatus::NeedsReadVerification
                )
                .then(|| manual_guidance_for_record(profile.platform, record))
            });

            items.push(RestorePreviewItem {
                resource_id: record.resource_id.clone(),
                kind: record.kind,
                scope: safe_display_scope(record.kind, &record.scope),
                ownership: record.ownership,
                privilege: record.privilege,
                state: record.state,
                auto_restorable,
                retainable: record.retainable && auto_restorable,
                default_retain: default_retain && record.retainable && auto_restorable,
                selected_action,
                executable_status,
                non_restorable_reason: conflict_reason,
                dependencies: record.dependencies.clone(),
                manual_guidance: effective_guidance,
                original: original_diff,
                session_before: session_before_diff,
                written: written_diff,
                current: current_diff,
                desired: desired_diff,
                observed_at: observed.observed_at.or(Some(now)),
                observation_status: observed.observation_status,
                compare_state,
                execution_class,
                risks: item_risks,
                unmodified_preexisting,
            });
        }

        let risks: Vec<RecoveryRisk> = aggregated_risks.into_iter().collect();
        let change_set_digest = compute_plan_digest(
            &profile.device_id,
            profile.platform,
            generation,
            profile.revision,
            mode,
            &profile.records,
            &items,
            &risks,
        );

        let can_execute =
            conflicts.is_empty() && profile.platform != TargetPlatformKind::MacOsReserved;

        let preview = RestorePreview {
            plan_id: new_plan_id(),
            device_id: profile.device_id.clone(),
            target_display_name: None,
            target_address: None,
            platform: profile.platform,
            generation,
            journal_revision: profile.revision,
            change_set_digest,
            mode: mode.kind(),
            observed_at: now,
            expires_at: now.saturating_add(PREVIEW_PLAN_TTL_SECS),
            is_live_session,
            target_reachable: any_reachable,
            data_plane_cutoff_always: true,
            items,
            conflicts,
            risks,
            can_execute,
        };

        (preview, observations)
    }

    /// Backwards-compatible wrapper for existing unit tests with infallible cutoff.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn execute<F, A>(
        journal: &RecoveryJournal,
        device_id: &str,
        platform: TargetPlatformKind,
        generation: u64,
        expected_digest: &str,
        mode: &ExitRestoreMode,
        now: u64,
        mut cutoff_data_plane: F,
        adapter: &mut A,
    ) -> BridgeResult<RestoreReport>
    where
        F: FnMut(),
        A: ResourceAdapter,
    {
        Self::execute_fallible(
            journal,
            device_id,
            platform,
            generation,
            None,
            expected_digest,
            None,
            mode,
            now,
            || {
                cutoff_data_plane();
                Ok(())
            },
            adapter,
        )
    }

    /// Executes an exit or post-disconnect recovery transaction across any of
    /// the three modes with:
    /// - Strict preview plan & digest validation (accepts either plan-bound digest
    ///   validated via `verified_plan_digest` OR record-set digest).
    /// - Fallible data-plane cutoff FIRST: if cutoff fails, reports honest
    ///   `data_plane_closed = false`, `cleanup_incomplete = true`, and refuses
    ///   destructive target-side mutations that could sever cleanup paths (F19).
    /// - Live per-item re-inspection, CAS conflict protection, multi-user
    ///   occupancy protection, crash-idempotent reconciliation, and mid-restore
    ///   revocation halt.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_fallible<F, A>(
        journal: &RecoveryJournal,
        device_id: &str,
        platform: TargetPlatformKind,
        generation: u64,
        plan_id: Option<String>,
        expected_digest: &str,
        verified_plan_record_digest: Option<&str>,
        mode: &ExitRestoreMode,
        now: u64,
        mut cutoff_data_plane: F,
        adapter: &mut A,
    ) -> BridgeResult<RestoreReport>
    where
        F: FnMut() -> BridgeResult<()>,
        A: ResourceAdapter,
    {
        if platform == TargetPlatformKind::MacOsReserved {
            return Err("platformReserved".into());
        }
        let mut profile = journal.load_profile(device_id, platform, now)?;
        let actual_record_digest = compute_change_set_digest(device_id, &profile.records);
        let digest_ok = if let Some(plan_record_digest) = verified_plan_record_digest {
            plan_record_digest == actual_record_digest
        } else {
            actual_record_digest == expected_digest
        };
        if !digest_ok {
            return Err("restorePreviewStale".into());
        }

        let retain_set: HashSet<String> = match mode {
            ExitRestoreMode::FullRestore => HashSet::new(),
            ExitRestoreMode::PartialRestore {
                retain_resource_ids,
            } => retain_resource_ids.iter().cloned().collect(),
            ExitRestoreMode::RetainConfiguration => profile
                .records
                .iter()
                .filter(|r| r.retainable && r.can_auto_restore())
                .map(|r| r.resource_id.clone())
                .collect(),
        };

        if matches!(mode, ExitRestoreMode::PartialRestore { .. }) {
            let conflicts = validate_retention_dependencies(&profile.records, &retain_set);
            if !conflicts.is_empty() {
                return Err("restoreDependencyConflict".into());
            }
        }

        // Phase 0 (F17 / F19 / T30): ALWAYS shut down active data-plane tunnels,
        // relays, tokens, and managed processes FIRST in all three modes.
        // If cutoff fails, report honest `CleanupIncomplete` and DO NOT run
        // target system mutations that could break recovery paths!
        let cutoff_result = cutoff_data_plane();
        let data_plane_closed = cutoff_result.is_ok();
        let cleanup_incomplete = cutoff_result.is_err();

        // Determine deterministic inverse-dependency execution order (T30).
        let mut execution_indices: Vec<usize> = profile
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| r.state != ResourceState::Restored)
            .map(|(idx, _)| idx)
            .collect();
        execution_indices.sort_by(|&a, &b| {
            let ra = &profile.records[a];
            let rb = &profile.records[b];
            ra.kind
                .restore_phase_rank()
                .cmp(&rb.kind.restore_phase_rank())
                .then_with(|| ra.resource_id.cmp(&rb.resource_id))
        });

        let mut results = Vec::with_capacity(execution_indices.len());
        let mut halted_by_revocation = false;

        for idx in execution_indices {
            let record_snapshot = profile.records[idx].clone();
            let safe_scope = safe_display_scope(record_snapshot.kind, &record_snapshot.scope);
            let original_diff =
                diff_value_from_original(record_snapshot.kind, &record_snapshot.original_value);
            let written_diff = diff_value_from_canonical(
                record_snapshot.kind,
                Some(record_snapshot.written_value.as_str()),
                false,
            );

            // F19: If local data-plane cutoff failed, do not execute destructive
            // system/remote mutations — mark active items Pending with `cleanupIncomplete`.
            if cleanup_incomplete {
                let can_auto = record_snapshot.can_auto_restore();
                let desired = if retain_set.contains(&record_snapshot.resource_id)
                    && record_snapshot.retainable
                {
                    written_diff.clone()
                } else {
                    original_diff.clone()
                };
                if can_auto {
                    profile.records[idx].state = ResourceState::Pending;
                    profile.records[idx].updated_at = now;
                }
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: if can_auto {
                        ResourceState::Pending
                    } else {
                        ResourceState::ManualOnly
                    },
                    outcome: if can_auto {
                        ExecutionOutcome::Pending
                    } else {
                        ExecutionOutcome::ManualRequired
                    },
                    verified: false,
                    original: original_diff,
                    current: DiffValue::Unknown {
                        reason: ReadReason::ReadFailed,
                    },
                    desired,
                    reason: Some("cleanupIncomplete".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // FINAL-10: Never execute a resource that does not apply to the target's
            // verified platform (blocks tampered/injected Windows resources on Linux,
            // unknown target platform mutations, and reserved macOS boundaries).
            let platform_applicable =
                is_kind_applicable_for_execution(profile.platform, record_snapshot.kind)
                    && (record_snapshot.platform == TargetPlatformKind::Unknown
                        || record_snapshot.platform == profile.platform);
            if !platform_applicable {
                let code = if profile.platform == TargetPlatformKind::MacOsReserved {
                    "platformReserved"
                } else if profile.platform == TargetPlatformKind::Unknown {
                    "targetPlatformUnknown"
                } else {
                    "resourcePlatformMismatch"
                };
                profile.records[idx].state = ResourceState::ManualOnly;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::ManualOnly,
                    outcome: ExecutionOutcome::ManualRequired,
                    verified: false,
                    original: original_diff,
                    current: DiffValue::Unknown {
                        reason: ReadReason::Unsupported,
                    },
                    desired: DiffValue::Unknown {
                        reason: ReadReason::Unsupported,
                    },
                    reason: Some(code.to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // T22 & T26 / F05: Unknown original snapshot or external manual change is NEVER guessed or overwritten.
            if !record_snapshot.can_auto_restore() {
                let reason = if record_snapshot.ownership == ResourceOwnership::ExternalManual {
                    "externalManualChange"
                } else if matches!(record_snapshot.original_value, OriginalValue::Unknown) {
                    "unknownOriginalSnapshot"
                } else {
                    "manualOnlyResource"
                };
                profile.records[idx].state = ResourceState::ManualOnly;
                profile.records[idx].updated_at = now;
                let guidance = record_snapshot.manual_guidance.clone().or_else(|| {
                    Some(manual_guidance_for_record(
                        profile.platform,
                        &record_snapshot,
                    ))
                });
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::ManualOnly,
                    outcome: ExecutionOutcome::ManualRequired,
                    verified: false,
                    original: original_diff,
                    current: DiffValue::Unknown {
                        reason: ReadReason::MissingBaseline,
                    },
                    desired: DiffValue::Unknown {
                        reason: ReadReason::MissingBaseline,
                    },
                    reason: Some(reason.to_owned()),
                    manual_guidance: guidance,
                });
                continue;
            }

            // Retain chosen or approved static configurations while preserving original baseline (T20, T21, T27).
            if retain_set.contains(&record_snapshot.resource_id) && record_snapshot.retainable {
                profile.records[idx].state = ResourceState::Retained;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Retained,
                    outcome: ExecutionOutcome::Retained,
                    verified: false,
                    original: original_diff,
                    current: written_diff.clone(),
                    desired: written_diff,
                    reason: Some("retainedByUserChoice".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // T32: If owner authorization was revoked mid-restore, stop all further mutations immediately!
            if halted_by_revocation {
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Pending,
                    outcome: ExecutionOutcome::Pending,
                    verified: false,
                    original: original_diff.clone(),
                    current: DiffValue::Unknown {
                        reason: ReadReason::PermissionDenied,
                    },
                    desired: original_diff,
                    reason: Some("authorizationRevoked".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // Persist `Restoring` intent atomically with revision CAS BEFORE invoking the adapter (T28 / F02).
            let prev_rev = profile.revision;
            profile.records[idx].state = ResourceState::Restoring;
            profile.records[idx].updated_at = now;
            profile.revision = profile.revision.saturating_add(1);
            profile.updated_at = now;
            journal.save_profile_cas(prev_rev, &profile)?;

            let observed = adapter.inspect(&profile.records[idx]);

            // 1. Authorization revoked check (T32)
            if !observed.authorization_active {
                halted_by_revocation = true;
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Pending,
                    outcome: ExecutionOutcome::Pending,
                    verified: false,
                    original: original_diff.clone(),
                    current: DiffValue::Unknown {
                        reason: ReadReason::PermissionDenied,
                    },
                    desired: original_diff,
                    reason: Some("authorizationRevoked".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 2. Unreachable / offline or read failure -> honest Pending (F07: never falsely claim AlreadyRestored!)
            if !observed.reachable {
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Pending,
                    outcome: ExecutionOutcome::Pending,
                    verified: false,
                    original: original_diff.clone(),
                    current: DiffValue::Unknown {
                        reason: ReadReason::Offline,
                    },
                    desired: original_diff,
                    reason: Some("targetUnreachable".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }
            if !observed.privileged {
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                let guidance = record_snapshot.manual_guidance.clone().or_else(|| {
                    Some(manual_guidance_for_record(
                        profile.platform,
                        &record_snapshot,
                    ))
                });
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Pending,
                    outcome: ExecutionOutcome::ManualRequired,
                    verified: false,
                    original: original_diff.clone(),
                    current: DiffValue::Unknown {
                        reason: ReadReason::PermissionDenied,
                    },
                    desired: original_diff,
                    reason: Some("privilegeRequired".to_owned()),
                    manual_guidance: guidance,
                });
                continue;
            }
            if !observed.is_live_verified() {
                let reason = observed.read_reason.unwrap_or(ReadReason::ReadFailed);
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Pending,
                    outcome: ExecutionOutcome::Pending,
                    verified: false,
                    original: original_diff.clone(),
                    current: DiffValue::Unknown { reason },
                    desired: original_diff,
                    reason: Some("readVerificationFailed".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 3. Multi-user / external session occupancy protection (T23 / F20)
            if observed.in_use_by_others {
                let current_diff = diff_value_from_canonical(
                    record_snapshot.kind,
                    observed.current_value.as_deref(),
                    true,
                );
                profile.records[idx].state = ResourceState::Conflict;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Conflict,
                    outcome: ExecutionOutcome::ConflictSkipped,
                    verified: true,
                    original: original_diff.clone(),
                    current: current_diff.clone(),
                    desired: current_diff,
                    reason: Some("inUseByOtherSession".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 4. Crash reconciliation / idempotency (T28 / F07): ONLY when live-verified
            // current value already matches original pre-session baseline, mark Restored
            // without performing a redundant write.
            if observed.matches_original(&record_snapshot.original_value) {
                profile.records[idx].state = ResourceState::Restored;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Restored,
                    outcome: ExecutionOutcome::AlreadyRestored,
                    verified: true,
                    original: original_diff.clone(),
                    current: original_diff.clone(),
                    desired: original_diff,
                    reason: Some("alreadyAtOriginalBaseline".to_owned()),
                    manual_guidance: None,
                });
                continue;
            }

            // 5. CAS guard (T23 / F06): current value MUST still match our recorded written value!
            if observed.current_value.as_deref() != Some(record_snapshot.written_value.as_str()) {
                let current_diff = diff_value_from_canonical(
                    record_snapshot.kind,
                    observed.current_value.as_deref(),
                    true,
                );
                profile.records[idx].state = ResourceState::Conflict;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: safe_scope,
                    final_state: ResourceState::Conflict,
                    outcome: ExecutionOutcome::ConflictSkipped,
                    verified: true,
                    original: original_diff,
                    current: current_diff.clone(),
                    desired: current_diff,
                    reason: Some("externalModification".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 6. Execute rollback and require verified receipt before marking Restored (T30 / F22).
            match adapter.apply_undo(&profile.records[idx]) {
                UndoReceipt::Verified => {
                    profile.records[idx].state = ResourceState::Restored;
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Restored,
                        outcome: ExecutionOutcome::VerifiedRestored,
                        verified: true,
                        original: original_diff.clone(),
                        current: original_diff.clone(),
                        desired: original_diff,
                        reason: None,
                        manual_guidance: None,
                    });
                }
                UndoReceipt::DispatchedUnverified { task_id, guidance } => {
                    profile.records[idx].state = ResourceState::Pending;
                    profile.records[idx].manual_guidance = Some(guidance.clone());
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Pending,
                        outcome: ExecutionOutcome::DispatchedUnverified,
                        verified: false,
                        original: original_diff.clone(),
                        current: DiffValue::Unknown {
                            reason: ReadReason::Offline,
                        },
                        desired: original_diff,
                        reason: Some(format!("dispatchedTask:{task_id}")),
                        manual_guidance: Some(guidance),
                    });
                }
                UndoReceipt::DeliveryUnknown { reason, guidance } => {
                    profile.records[idx].state = ResourceState::Pending;
                    profile.records[idx].manual_guidance = Some(guidance.clone());
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Pending,
                        outcome: ExecutionOutcome::DeliveryUnknown,
                        verified: false,
                        original: original_diff.clone(),
                        current: DiffValue::Unknown {
                            reason: ReadReason::Offline,
                        },
                        desired: original_diff,
                        reason: Some(reason),
                        manual_guidance: Some(guidance),
                    });
                }
                UndoReceipt::UnverifiedPending { guidance } => {
                    profile.records[idx].state = ResourceState::Pending;
                    profile.records[idx].manual_guidance = Some(guidance.clone());
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Pending,
                        outcome: ExecutionOutcome::Pending,
                        verified: false,
                        original: original_diff.clone(),
                        current: DiffValue::Unknown {
                            reason: ReadReason::ReadFailed,
                        },
                        desired: original_diff,
                        reason: Some("receiptUnverified".to_owned()),
                        manual_guidance: Some(guidance),
                    });
                }
                UndoReceipt::AuthorizationRevoked => {
                    halted_by_revocation = true;
                    profile.records[idx].state = ResourceState::Pending;
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Pending,
                        outcome: ExecutionOutcome::Pending,
                        verified: false,
                        original: original_diff.clone(),
                        current: DiffValue::Unknown {
                            reason: ReadReason::PermissionDenied,
                        },
                        desired: original_diff,
                        reason: Some("authorizationRevoked".to_owned()),
                        manual_guidance: record_snapshot.manual_guidance,
                    });
                }
                UndoReceipt::Conflict { reason } => {
                    profile.records[idx].state = ResourceState::Conflict;
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Conflict,
                        outcome: ExecutionOutcome::ConflictSkipped,
                        verified: false,
                        original: original_diff,
                        current: written_diff.clone(),
                        desired: written_diff,
                        reason: Some(reason),
                        manual_guidance: record_snapshot.manual_guidance,
                    });
                }
                UndoReceipt::Failed { reason } => {
                    profile.records[idx].state = ResourceState::Failed;
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: safe_scope,
                        final_state: ResourceState::Failed,
                        outcome: ExecutionOutcome::Failed,
                        verified: false,
                        original: original_diff.clone(),
                        current: DiffValue::Unknown {
                            reason: ReadReason::ReadFailed,
                        },
                        desired: original_diff,
                        reason: Some(reason),
                        manual_guidance: record_snapshot.manual_guidance,
                    });
                }
            }
        }

        let final_prev_rev = profile.revision;
        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        journal.save_profile_cas(final_prev_rev, &profile)?;

        let mut verified_count = 0u32;
        let mut dispatched_unverified_count = 0u32;
        let mut delivery_unknown_count = 0u32;
        let mut retained_count = 0u32;
        let mut attention_count = 0u32;
        for item in &results {
            match item.outcome {
                ExecutionOutcome::VerifiedRestored | ExecutionOutcome::AlreadyRestored => {
                    verified_count = verified_count.saturating_add(1);
                }
                ExecutionOutcome::DispatchedUnverified => {
                    dispatched_unverified_count = dispatched_unverified_count.saturating_add(1);
                }
                ExecutionOutcome::DeliveryUnknown => {
                    delivery_unknown_count = delivery_unknown_count.saturating_add(1);
                }
                ExecutionOutcome::Retained => {
                    retained_count = retained_count.saturating_add(1);
                }
                ExecutionOutcome::ManualRequired
                | ExecutionOutcome::Pending
                | ExecutionOutcome::ConflictSkipped
                | ExecutionOutcome::Failed => {
                    attention_count = attention_count.saturating_add(1);
                }
            }
        }

        Ok(RestoreReport {
            plan_id,
            device_id: device_id.to_owned(),
            generation,
            mode: mode.kind(),
            data_plane_closed,
            cleanup_incomplete,
            halted_by_revocation,
            cleanup_warnings: Vec::new(),
            uncertain_inflight_ops: Vec::new(),
            verified_count,
            dispatched_unverified_count,
            delivery_unknown_count,
            retained_count,
            attention_count,
            items: results,
        })
    }
}
