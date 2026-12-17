//! Unified configuration snapshot, change journal, ownership, typed Config Diff,
//! live production adapter, and three-mode exit restore subsystem (DF-A – DF-F).
//!
//! Lives inside existing `remote_bridge::configuration` and integrates with
//! the single existing `remote_bridge::Store` — zero parallel global Store and
//! zero duplicate restore pipelines.

pub mod adapter;
pub mod engine;
pub mod journal;
pub mod known_hosts;
pub mod model;
pub mod observation_cache;
pub mod platform_policy;
pub mod target_finalize;

#[cfg(test)]
mod tests;

pub use adapter::{LiveRecoveryAdapter, RecoveryTargetContext};
pub use engine::{CachedObservationAdapter, ObservedResource, RestoreEngine};
pub use journal::RecoveryJournal;
pub use model::{
    compute_change_set_digest, DeviceRecoverySummary, DisconnectWithModeRequest,
    DisconnectWithModeResult, ExitRestoreMode, ExitRestoreModeKind, ManagedResourceKind,
    OriginalValue, ResourceOwnership, RestorePreview, RestoreReport, RestoreRetainedRequest,
    TargetPlatformKind, UndoAction,
};

use crate::features::remote_bridge::TargetPlatform;
use std::{collections::HashMap, path::PathBuf};

/// Short-lived authoritative preview plan entry held inside existing
/// `remote_bridge::Store` so confirmation validates exact plan ID, digest,
/// identity (`host_fingerprint`), authorization state, risks, generation/revision,
/// and TTL without creating a parallel store (DF-CLOSE-03 / R-05).
#[derive(Debug, Clone)]
pub struct CachedRestorePlan {
    pub plan_id: String,
    pub device_id: String,
    pub host_fingerprint: String,
    pub platform: TargetPlatformKind,
    pub generation: u64,
    pub journal_revision: u64,
    pub is_live_session: bool,
    pub authorization_active: bool,
    pub mode: ExitRestoreMode,
    pub plan_digest: String,
    pub record_set_digest: String,
    pub preview_risks: Vec<model::RecoveryRisk>,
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
