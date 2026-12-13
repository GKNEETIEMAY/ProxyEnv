//! Unified transactional restore engine (D-F11 – D-F19).
//!
//! ONE restore engine serves all three exit strategies (`FullRestore`,
//! `PartialRestore`, `RetainConfiguration`) as well as post-disconnect
//! recovery of retained or pending resources.

use super::{
    journal::RecoveryJournal,
    model::{
        compute_change_set_digest, validate_retention_dependencies, DeviceRecoveryProfile,
        ExitRestoreMode, ManagedResourceRecord, OriginalValue, PreviewItemAction,
        ResourceOwnership, ResourceState, RestoreItemResult, RestorePreview, RestorePreviewItem,
        RestoreReport, TargetPlatformKind, UndoAction,
    },
};
use crate::features::remote_bridge::BridgeResult;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedResource {
    pub reachable: bool,
    pub privileged: bool,
    pub authorization_active: bool,
    pub in_use_by_others: bool,
    /// `Some(value)` if resource currently exists with that canonical value,
    /// `None` if resource is currently absent.
    pub current_value: Option<String>,
}

impl ObservedResource {
    pub fn matches_original(&self, original: &OriginalValue) -> bool {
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

pub struct RestoreEngine;

impl RestoreEngine {
    /// Builds a deterministic preview bound to `(device_id, generation, change_set_digest)`.
    pub fn build_preview(
        profile: &DeviceRecoveryProfile,
        generation: u64,
        mode: &ExitRestoreMode,
    ) -> RestorePreview {
        let change_set_digest = compute_change_set_digest(&profile.device_id, &profile.records);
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

        let items = visible_records
            .into_iter()
            .map(|record| {
                let auto_restorable = record.can_auto_restore();
                let non_restorable_reason = if record.ownership == ResourceOwnership::ExternalManual
                {
                    Some("externalManualChange".to_owned())
                } else if matches!(record.original_value, OriginalValue::Unknown) {
                    Some("unknownOriginalSnapshot".to_owned())
                } else if record.undo_action == UndoAction::ManualOnly {
                    Some("manualOnlyResource".to_owned())
                } else {
                    None
                };
                let default_retain = if profile.default_retain_kinds.is_empty() {
                    record.kind.default_partial_retain()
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
                RestorePreviewItem {
                    resource_id: record.resource_id.clone(),
                    kind: record.kind,
                    scope: record.scope.clone(),
                    ownership: record.ownership,
                    privilege: record.privilege,
                    state: record.state,
                    auto_restorable,
                    retainable: record.retainable && auto_restorable,
                    default_retain: default_retain && record.retainable && auto_restorable,
                    selected_action,
                    non_restorable_reason,
                    dependencies: record.dependencies.clone(),
                    manual_guidance: record.manual_guidance.clone(),
                }
            })
            .collect();

        let can_execute =
            conflicts.is_empty() && profile.platform != TargetPlatformKind::MacOsReserved;

        RestorePreview {
            device_id: profile.device_id.clone(),
            platform: profile.platform,
            generation,
            change_set_digest,
            mode: mode.kind(),
            data_plane_cutoff_always: true,
            items,
            conflicts,
            can_execute,
        }
    }

    /// Executes an exit or post-disconnect recovery transaction across any of
    /// the three modes with strict preview-digest validation, mandatory
    /// data-plane cutoff first, inverse dependency ordering, CAS checks,
    /// crash-idempotent reconciliation, and mid-restore revocation stops.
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
        if platform == TargetPlatformKind::MacOsReserved {
            return Err("platformReserved".into());
        }
        let mut profile = journal.load_profile(device_id, platform, now)?;
        let actual_digest = compute_change_set_digest(device_id, &profile.records);
        if actual_digest != expected_digest {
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

        // Phase 0 (D-F11 / T21 / T30): ALWAYS shut down active tunnels, tokens,
        // relays, managed processes, and ephemeral credentials FIRST in all
        // three modes before touching any configuration state.
        cutoff_data_plane();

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

            // T22 & T26: Unknown original snapshot or external manual change is NEVER guessed or overwritten.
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
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::ManualOnly,
                    reason: Some(reason.to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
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
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Retained,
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
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Pending,
                    reason: Some("authorizationRevoked".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // Persist `Restoring` intent atomically BEFORE invoking the adapter (crash durability — T28).
            profile.records[idx].state = ResourceState::Restoring;
            profile.records[idx].updated_at = now;
            profile.revision = profile.revision.saturating_add(1);
            profile.updated_at = now;
            journal.save_profile(&profile)?;

            let observed = adapter.inspect(&profile.records[idx]);

            // 1. Authorization revoked check (T32)
            if !observed.authorization_active {
                halted_by_revocation = true;
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Pending,
                    reason: Some("authorizationRevoked".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 2. Unreachable / offline or insufficient privilege -> honest Pending with manual steps (T29)
            if !observed.reachable {
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Pending,
                    reason: Some("targetUnreachable".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }
            if !observed.privileged {
                profile.records[idx].state = ResourceState::Pending;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Pending,
                    reason: Some("privilegeRequired".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 3. Multi-user / external session occupancy protection (T23)
            if observed.in_use_by_others {
                profile.records[idx].state = ResourceState::Conflict;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Conflict,
                    reason: Some("inUseByOtherSession".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 4. Crash reconciliation / idempotency (T28): if actual value already matches
            // original pre-session baseline (e.g. crashed before write or crashed after undo),
            // mark Restored cleanly without performing a redundant write.
            if observed.matches_original(&record_snapshot.original_value) {
                profile.records[idx].state = ResourceState::Restored;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Restored,
                    reason: Some("alreadyAtOriginalBaseline".to_owned()),
                    manual_guidance: None,
                });
                continue;
            }

            // 5. CAS guard (T23): current value MUST still match our recorded written value!
            if observed.current_value.as_deref() != Some(record_snapshot.written_value.as_str()) {
                profile.records[idx].state = ResourceState::Conflict;
                profile.records[idx].updated_at = now;
                results.push(RestoreItemResult {
                    resource_id: record_snapshot.resource_id,
                    kind: record_snapshot.kind,
                    scope: record_snapshot.scope,
                    final_state: ResourceState::Conflict,
                    reason: Some("externalModification".to_owned()),
                    manual_guidance: record_snapshot.manual_guidance,
                });
                continue;
            }

            // 6. Execute rollback and require verified receipt before marking Restored (T30).
            match adapter.apply_undo(&profile.records[idx]) {
                UndoReceipt::Verified => {
                    profile.records[idx].state = ResourceState::Restored;
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: record_snapshot.scope,
                        final_state: ResourceState::Restored,
                        reason: None,
                        manual_guidance: None,
                    });
                }
                UndoReceipt::UnverifiedPending { guidance } => {
                    profile.records[idx].state = ResourceState::Pending;
                    profile.records[idx].manual_guidance = Some(guidance.clone());
                    profile.records[idx].updated_at = now;
                    results.push(RestoreItemResult {
                        resource_id: record_snapshot.resource_id,
                        kind: record_snapshot.kind,
                        scope: record_snapshot.scope,
                        final_state: ResourceState::Pending,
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
                        scope: record_snapshot.scope,
                        final_state: ResourceState::Pending,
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
                        scope: record_snapshot.scope,
                        final_state: ResourceState::Conflict,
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
                        scope: record_snapshot.scope,
                        final_state: ResourceState::Failed,
                        reason: Some(reason),
                        manual_guidance: record_snapshot.manual_guidance,
                    });
                }
            }
        }

        profile.revision = profile.revision.saturating_add(1);
        profile.updated_at = now;
        journal.save_profile(&profile)?;

        Ok(RestoreReport {
            device_id: device_id.to_owned(),
            generation,
            mode: mode.kind(),
            data_plane_closed: true,
            halted_by_revocation,
            items: results,
        })
    }
}
