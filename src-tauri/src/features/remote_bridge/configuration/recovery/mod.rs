//! Unified configuration snapshot, change journal, ownership, typed Config Diff,
//! and three-mode exit restore subsystem (DF-A – DF-F).
//!
//! Lives inside existing `remote_bridge::configuration` and integrates with
//! the single existing `remote_bridge::Store` — zero parallel global Store and
//! zero duplicate restore pipelines.

pub mod engine;
pub mod journal;
pub mod known_hosts;
pub mod model;

#[cfg(test)]
mod tests;

pub use engine::{
    CachedObservationAdapter, ObservedResource, ResourceAdapter, RestoreEngine, UndoReceipt,
};
pub use journal::RecoveryJournal;
pub use model::{
    compute_change_set_digest, DeviceRecoverySummary, DisconnectWithModeRequest,
    DisconnectWithModeResult, ExitRestoreMode, ExitRestoreModeKind, ManagedResourceKind,
    ManagedResourceRecord, ObservationStatus, OriginalValue, ReadReason, ResourceOwnership,
    RestorePreview, RestoreReport, RestoreRetainedRequest, TargetPlatformKind, UndoAction,
};

use crate::features::remote_bridge::TargetPlatform;
use std::{collections::HashMap, path::PathBuf};

/// Short-lived authoritative preview plan entry held inside existing
/// `remote_bridge::Store` so confirmation validates exact plan ID, digest,
/// identity, generation/revision, and TTL without creating a parallel store.
#[derive(Debug, Clone)]
pub struct CachedRestorePlan {
    pub plan_id: String,
    pub device_id: String,
    pub platform: TargetPlatformKind,
    pub generation: u64,
    pub journal_revision: u64,
    pub is_live_session: bool,
    pub mode: ExitRestoreMode,
    pub plan_digest: String,
    pub record_set_digest: String,
    pub observed_at: u64,
    pub expires_at: u64,
    pub observations: HashMap<String, ObservedResource>,
}

pub fn platform_kind_from_target(platform: Option<TargetPlatform>) -> TargetPlatformKind {
    match platform {
        Some(TargetPlatform::Linux) => TargetPlatformKind::Linux,
        Some(TargetPlatform::Windows) => TargetPlatformKind::Windows,
        Some(TargetPlatform::Unsupported) | Some(TargetPlatform::Unknown) | None => {
            TargetPlatformKind::Unknown
        }
    }
}

pub fn default_known_hosts_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.map(|dir| dir.join(".ssh").join("known_hosts"))
}

/// Live adapter used by desktop disconnect & post-disconnect recovery commands.
/// NEVER spoofs `written_value` as `current_value` and NEVER fabricates
/// `Restored` receipts without verified live readback or signed target receipts.
pub struct LiveRecoveryAdapter {
    known_hosts_path: Option<PathBuf>,
    target_reachable: bool,
    authorization_active: bool,
    now: u64,
}

impl LiveRecoveryAdapter {
    pub fn new(known_hosts_path: Option<PathBuf>, target_reachable: bool, now: u64) -> Self {
        Self {
            known_hosts_path,
            target_reachable,
            authorization_active: true,
            now,
        }
    }

    pub fn with_authorization(mut self, authorization_active: bool) -> Self {
        self.authorization_active = authorization_active;
        self
    }

    fn resolved_known_hosts_path(&self) -> Option<PathBuf> {
        self.known_hosts_path
            .clone()
            .or_else(default_known_hosts_path)
    }
}

impl ResourceAdapter for LiveRecoveryAdapter {
    fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        match record.kind {
            ManagedResourceKind::KnownHostsEntry => {
                let Some(path) = self.resolved_known_hosts_path() else {
                    return ObservedResource::unverified(
                        false,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        self.now,
                    );
                };
                match known_hosts::inspect_managed_known_host(
                    &path,
                    &record.written_value,
                    &record.written_checksum,
                ) {
                    Ok(current) => ObservedResource::live(
                        true,
                        self.authorization_active,
                        false,
                        current,
                        self.now,
                    ),
                    Err(_) => ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::ReadFailed,
                        ReadReason::CorruptState,
                        self.now,
                    ),
                }
            }
            _ => {
                // Honest unverified observation: NEVER use `record.written_value`
                // as `current_value` when no live target reader has verified it!
                if !self.target_reachable {
                    ObservedResource::unverified(
                        false,
                        !record.kind.requires_elevated_privilege(),
                        self.authorization_active,
                        ObservationStatus::Offline,
                        ReadReason::Offline,
                        self.now,
                    )
                } else if record.kind.requires_elevated_privilege() {
                    ObservedResource::unverified(
                        true,
                        false,
                        self.authorization_active,
                        ObservationStatus::PermissionDenied,
                        ReadReason::PermissionDenied,
                        self.now,
                    )
                } else {
                    ObservedResource::unverified(
                        true,
                        true,
                        self.authorization_active,
                        ObservationStatus::Unsupported,
                        ReadReason::Unsupported,
                        self.now,
                    )
                }
            }
        }
    }

    fn apply_undo(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        match record.kind {
            ManagedResourceKind::KnownHostsEntry => {
                let Some(path) = self.resolved_known_hosts_path() else {
                    return UndoReceipt::Failed {
                        reason: "sshConfigMissing".to_owned(),
                    };
                };
                match known_hosts::remove_managed_known_host_cas(
                    &path,
                    &record.written_value,
                    &record.written_checksum,
                ) {
                    Ok(
                        known_hosts::KnownHostsRemovalOutcome::Removed
                        | known_hosts::KnownHostsRemovalOutcome::AlreadyAbsent,
                    ) => UndoReceipt::Verified,
                    Ok(known_hosts::KnownHostsRemovalOutcome::ConflictModified) => {
                        UndoReceipt::Conflict {
                            reason: "externalModification".to_owned(),
                        }
                    }
                    Err(reason) => UndoReceipt::Failed { reason },
                }
            }
            _ => UndoReceipt::UnverifiedPending {
                guidance: record.manual_guidance.clone().unwrap_or_else(|| {
                    format!(
                        "Verify and revert managed resource '{}' ({:?}) on target device.",
                        model::safe_display_scope(record.kind, &record.scope),
                        record.kind
                    )
                }),
            },
        }
    }
}
