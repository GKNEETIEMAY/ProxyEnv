//! Unified configuration snapshot, change journal, ownership, and three-mode
//! exit restore subsystem (D-F11 – D-F19).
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

pub use engine::RestoreEngine;
use engine::{ObservedResource, ResourceAdapter, UndoReceipt};
pub use journal::RecoveryJournal;
pub use model::{
    DeviceRecoveryProfile, DisconnectWithModeRequest, DisconnectWithModeResult, ExitRestoreMode,
    ExitRestoreModeKind, ManagedResourceKind, ManagedResourceRecord, RestorePreview, RestoreReport,
    RestoreRetainedRequest, TargetPlatformKind,
};

use crate::features::remote_bridge::TargetPlatform;
use std::path::PathBuf;

pub fn platform_kind_from_target(platform: Option<TargetPlatform>) -> TargetPlatformKind {
    match platform {
        Some(TargetPlatform::Linux) => TargetPlatformKind::Linux,
        Some(TargetPlatform::Windows) => TargetPlatformKind::Windows,
        Some(TargetPlatform::Unsupported) | Some(TargetPlatform::Unknown) | None => {
            TargetPlatformKind::Windows
        }
    }
}

/// Live local-first adapter used by desktop disconnect & post-disconnect
/// recovery commands:
/// - `KnownHostsEntry` executes real surgical line-level CAS removal via
///   `known_hosts::remove_managed_known_host_cas` (never `ssh-keygen -R`, never
///   removes pre-existing entries or system host keys).
/// - Remote privileged Windows resources (`FirewallRule`, `SshdServiceState`,
///   `SshdStartupType`, `NetworkProfileCategory`, `OpenSshServerInstall`) and
///   offline remote files honestly report `UnverifiedPending` with explicit
///   owner-verified manual commands unless a verified local privileged recovery
///   receipt channel is present (never fabricates `Restored` receipts!).
pub struct LiveRecoveryAdapter {
    known_hosts_path: Option<PathBuf>,
    target_reachable: bool,
}

impl LiveRecoveryAdapter {
    pub fn new(known_hosts_path: Option<PathBuf>, target_reachable: bool) -> Self {
        Self {
            known_hosts_path,
            target_reachable,
        }
    }

    fn default_known_hosts_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.known_hosts_path {
            return Some(path.clone());
        }
        #[cfg(windows)]
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
        #[cfg(not(windows))]
        let home = std::env::var_os("HOME").map(PathBuf::from);
        home.map(|dir| dir.join(".ssh").join("known_hosts"))
    }
}

impl ResourceAdapter for LiveRecoveryAdapter {
    fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        match record.kind {
            ManagedResourceKind::KnownHostsEntry => {
                let Some(path) = self.default_known_hosts_path() else {
                    return ObservedResource {
                        reachable: false,
                        privileged: true,
                        authorization_active: true,
                        in_use_by_others: false,
                        current_value: None,
                    };
                };
                match known_hosts::inspect_managed_known_host(
                    &path,
                    &record.written_value,
                    &record.written_checksum,
                ) {
                    Ok(current) => ObservedResource {
                        reachable: true,
                        privileged: true,
                        authorization_active: true,
                        in_use_by_others: false,
                        current_value: current,
                    },
                    Err(_) => ObservedResource {
                        reachable: true,
                        privileged: true,
                        authorization_active: true,
                        in_use_by_others: false,
                        current_value: Some("invalid-known-hosts-state".to_owned()),
                    },
                }
            }
            _ => {
                // Privileged target resources require verified remote receipt;
                // never guess or silently mark Restored without target confirmation.
                ObservedResource {
                    reachable: self.target_reachable,
                    privileged: !record.kind.requires_elevated_privilege(),
                    authorization_active: true,
                    in_use_by_others: false,
                    current_value: Some(record.written_value.clone()),
                }
            }
        }
    }

    fn apply_undo(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        match record.kind {
            ManagedResourceKind::KnownHostsEntry => {
                let Some(path) = self.default_known_hosts_path() else {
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
                        record.scope, record.kind
                    )
                }),
            },
        }
    }
}
