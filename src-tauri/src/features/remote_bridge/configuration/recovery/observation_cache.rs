//! Whole-session resource observation snapshot cache owned by `remote_bridge::Store`
//! (DF-CLOSE-04 / R-08).
//!
//! Strictly separates three layers without creating any parallel Store:
//! 1. Persistent `RecoveryJournal`: true pre-RouteSpan original baselines & transactions.
//! 2. `SessionObservationCache` (this module): short-lived per-session last-verified
//!    resource values + TRUE `observed_at` timestamps + dirty/invalidation flags.
//! 3. `CachedRestorePlan`: short-lived user mode/selection snapshot for confirmation.
//!
//! Security & correctness invariants:
//! - Keyed strictly by `(device_id, host_fingerprint, account, platform, generation,
//!   resource_id, journal_revision)` — cross-device, cross-account, cross-fingerprint,
//!   or cross-generation reuse is structurally impossible.
//! - Incremental updates from verified write readbacks avoid redundant SSH probes.
//! - Recomputing preview from cache preserves EVERY item's TRUE `observed_at` and
//!   NEVER promotes `StaleCached` back to `LiveVerified`.
//! - Invalidates cleanly on disconnect, reconnect, drift/conflict, or identity change.

use super::{
    engine::ObservedResource,
    model::{ManagedResourceRecord, ObservationStatus, ResourceState, TargetPlatformKind},
};
use std::collections::HashMap;

/// Maximum age (seconds) for reusing a live-verified session observation during
/// interactive preview/toggle recalculations before requiring a fresh read.
pub const SESSION_OBSERVATION_TTL_SECS: u64 = 120;
const MAX_CACHED_OBSERVATIONS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationSource {
    LiveInspection,
    WriteReadback,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObservationCacheKey {
    pub device_id: String,
    pub host_fingerprint: String,
    pub account: String,
    pub platform: TargetPlatformKind,
    pub generation: u64,
    pub resource_id: String,
    pub journal_revision: u64,
}

#[derive(Debug, Clone)]
pub struct CachedResourceObservation {
    pub observed: ObservedResource,
    pub observed_at: u64,
    pub dirty: bool,
    #[allow(dead_code)]
    pub source: ObservationSource,
}

#[derive(Debug, Default)]
pub struct SessionObservationCache {
    entries: HashMap<ObservationCacheKey, CachedResourceObservation>,
}

impl SessionObservationCache {
    fn evict_if_full(&mut self, now: u64) {
        self.entries.retain(|_, v| {
            !v.dirty && now.saturating_sub(v.observed_at) <= SESSION_OBSERVATION_TTL_SECS
        });
        while self.entries.len() >= MAX_CACHED_OBSERVATIONS {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.observed_at)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Stores a batch of freshly inspected live observations for a device/session.
    /// Does NOT cache unverified/offline failures as valid live hits and NEVER
    /// upgrades a `StaleCached` entry into `LiveVerified`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_live_batch(
        &mut self,
        device_id: &str,
        host_fingerprint: &str,
        account: &str,
        platform: TargetPlatformKind,
        generation: u64,
        journal_revision: u64,
        observations: &HashMap<String, ObservedResource>,
        now: u64,
    ) {
        self.evict_if_full(now);
        for (resource_id, obs) in observations {
            if obs.observation_status != ObservationStatus::LiveVerified {
                continue;
            }
            let true_ts = obs.observed_at.unwrap_or(now);
            let key = ObservationCacheKey {
                device_id: device_id.to_owned(),
                host_fingerprint: host_fingerprint.to_owned(),
                account: account.to_owned(),
                platform,
                generation,
                resource_id: resource_id.clone(),
                journal_revision,
            };
            self.entries.insert(
                key,
                CachedResourceObservation {
                    observed: obs.clone(),
                    observed_at: true_ts,
                    dirty: false,
                    source: ObservationSource::LiveInspection,
                },
            );
        }
    }

    /// Incrementally records a single resource's verified post-write readback
    /// inside the active session cache so opening the restore dialog later needs
    /// zero redundant SSH probes (DF-CLOSE-04 / R-08).
    #[allow(clippy::too_many_arguments)]
    pub fn record_verified_write(
        &mut self,
        device_id: &str,
        host_fingerprint: &str,
        account: &str,
        platform: TargetPlatformKind,
        generation: u64,
        journal_revision: u64,
        resource_id: &str,
        written_value: Option<String>,
        privileged: bool,
        authorization_active: bool,
        now: u64,
    ) {
        self.evict_if_full(now);
        let key = ObservationCacheKey {
            device_id: device_id.to_owned(),
            host_fingerprint: host_fingerprint.to_owned(),
            account: account.to_owned(),
            platform,
            generation,
            resource_id: resource_id.to_owned(),
            journal_revision,
        };
        let observed =
            ObservedResource::live(privileged, authorization_active, false, written_value, now);
        self.entries.insert(
            key,
            CachedResourceObservation {
                observed,
                observed_at: now,
                dirty: false,
                source: ObservationSource::WriteReadback,
            },
        );
    }

    /// Looks up cached observations for ALL active visible records of a profile.
    /// Returns `Some((map, earliest_observed_at))` ONLY if EVERY active visible
    /// record has a fresh, clean entry bound to the exact identity tuple
    /// `(device_id, host_fingerprint, account, platform, generation, journal_revision)`.
    /// Preserves each resource's TRUE `observed_at` (never overwrites with `now`).
    #[allow(clippy::too_many_arguments)]
    pub fn lookup_profile_snapshot(
        &self,
        device_id: &str,
        host_fingerprint: &str,
        account: &str,
        platform: TargetPlatformKind,
        generation: u64,
        journal_revision: u64,
        records: &[ManagedResourceRecord],
        authorization_active: bool,
        now: u64,
    ) -> Option<(HashMap<String, ObservedResource>, u64)> {
        let visible: Vec<&ManagedResourceRecord> = records
            .iter()
            .filter(|r| r.state != ResourceState::Restored)
            .collect();
        if visible.is_empty() {
            return Some((HashMap::new(), now));
        }
        let mut out = HashMap::with_capacity(visible.len());
        let mut earliest_ts = u64::MAX;
        for rec in visible {
            let key = ObservationCacheKey {
                device_id: device_id.to_owned(),
                host_fingerprint: host_fingerprint.to_owned(),
                account: account.to_owned(),
                platform,
                generation,
                resource_id: rec.resource_id.clone(),
                journal_revision,
            };
            let entry = self.entries.get(&key)?;
            if entry.dirty
                || now.saturating_sub(entry.observed_at) > SESSION_OBSERVATION_TTL_SECS
                || entry.observed.authorization_active != authorization_active
            {
                return None;
            }
            let mut obs = entry.observed.clone();
            obs.observed_at = Some(entry.observed_at);
            earliest_ts = earliest_ts.min(entry.observed_at);
            out.insert(rec.resource_id.clone(), obs);
        }
        Some((
            out,
            if earliest_ts == u64::MAX {
                now
            } else {
                earliest_ts
            },
        ))
    }

    #[allow(dead_code)]
    pub fn mark_resource_dirty(&mut self, device_id: &str, resource_id: &str) {
        for (k, v) in self.entries.iter_mut() {
            if k.device_id == device_id && k.resource_id == resource_id {
                v.dirty = true;
            }
        }
    }

    pub fn invalidate_device(&mut self, device_id: &str) {
        self.entries.retain(|k, _| k.device_id != device_id);
    }

    pub fn invalidate_generation(&mut self, generation: u64) {
        self.entries.retain(|k, _| k.generation != generation);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_bridge::recovery::{
        engine::{CachedObservationAdapter, RestoreEngine},
        model::{
            checksum_value, DeviceRecoveryProfile, ExitRestoreMode, ManagedResourceKind,
            OriginalValue, PrivilegeLevel, ResourceOwnership, UndoAction,
        },
    };
    use std::time::Instant;

    fn sample_record(device_id: &str, resource_id: &str, val: &str) -> ManagedResourceRecord {
        ManagedResourceRecord {
            device_id: device_id.into(),
            host_fingerprint: "fp-a".into(),
            account: "alice".into(),
            platform: TargetPlatformKind::Linux,
            session_id: "s1".into(),
            generation: 7,
            resource_id: resource_id.into(),
            kind: ManagedResourceKind::AiToolConfig,
            scope: "claude:~/.claude/settings.json".into(),
            original_value: OriginalValue::Known("original:v0".into()),
            session_before_value: None,
            written_value: val.into(),
            written_checksum: checksum_value(val),
            ownership: ResourceOwnership::ManagedBySession,
            privilege: PrivilegeLevel::User,
            dependencies: Vec::new(),
            retainable: true,
            undo_action: UndoAction::RestoreValue,
            state: ResourceState::Applied,
            approved_scope: Some("claude".into()),
            backup_ref: None,
            operation_id: None,
            updated_at: 1000,
            manual_guidance: None,
        }
    }

    #[test]
    fn df_close_04_session_cache_preserves_true_observed_at_isolates_devices_and_toggles_sub_50ms()
    {
        let mut cache = SessionObservationCache::default();
        let rec = sample_record("dev-a", "cfg:claude", "managedRoute:h1");
        let mut profile =
            DeviceRecoveryProfile::new("dev-a".into(), TargetPlatformKind::Linux, 1000);
        profile.revision = 3;
        profile.records.push(rec.clone());

        // 1. Incremental write readback seeds cache at t=1010 with ZERO extra SSH.
        cache.record_verified_write(
            "dev-a",
            "fp-a",
            "alice",
            TargetPlatformKind::Linux,
            7,
            3,
            "cfg:claude",
            Some("managedRoute:h1".into()),
            true,
            true,
            1010,
        );

        // 2. Cross-device / cross-fingerprint / cross-generation / cross-revision MUST miss!
        assert!(cache
            .lookup_profile_snapshot(
                "dev-b",
                "fp-a",
                "alice",
                TargetPlatformKind::Linux,
                7,
                3,
                &profile.records,
                true,
                1020
            )
            .is_none());
        assert!(cache
            .lookup_profile_snapshot(
                "dev-a",
                "fp-OTHER",
                "alice",
                TargetPlatformKind::Linux,
                7,
                3,
                &profile.records,
                true,
                1020
            )
            .is_none());
        assert!(cache
            .lookup_profile_snapshot(
                "dev-a",
                "fp-a",
                "alice",
                TargetPlatformKind::Linux,
                8,
                3,
                &profile.records,
                true,
                1020
            )
            .is_none());
        assert!(cache
            .lookup_profile_snapshot(
                "dev-a",
                "fp-a",
                "alice",
                TargetPlatformKind::Linux,
                7,
                4,
                &profile.records,
                true,
                1020
            )
            .is_none());

        // 3. Exact match hits at t=1050, preserves TRUE observed_at=1010, keeps StaleCached,
        //    and toggles modes in <50ms with ZERO live adapter calls!
        let t0 = Instant::now();
        let (obs, true_ts) = cache
            .lookup_profile_snapshot(
                "dev-a",
                "fp-a",
                "alice",
                TargetPlatformKind::Linux,
                7,
                3,
                &profile.records,
                true,
                1050,
            )
            .expect("exact session cache hit");
        assert_eq!(
            true_ts, 1010,
            "must preserve true observed_at, NOT now=1050"
        );

        let mut cached_adapter = CachedObservationAdapter::new(obs.clone(), true_ts);
        let (preview_partial, _) = RestoreEngine::build_live_preview(
            &profile,
            7,
            &ExitRestoreMode::PartialRestore {
                retain_resource_ids: vec!["cfg:claude".into()],
            },
            true,
            1050,
            &mut cached_adapter,
        );
        let mut cached_adapter2 = CachedObservationAdapter::new(obs, true_ts);
        let (preview_full, _) = RestoreEngine::build_live_preview(
            &profile,
            7,
            &ExitRestoreMode::FullRestore,
            true,
            1050,
            &mut cached_adapter2,
        );
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(
            elapsed_ms < 50,
            "cached toggle recomputation must be <50ms, got {elapsed_ms}ms"
        );
        assert_eq!(preview_partial.items[0].observed_at, Some(1010));
        assert_eq!(
            preview_partial.items[0].observation_status,
            ObservationStatus::StaleCached,
            "cached observation must NEVER promote StaleCached back to LiveVerified"
        );
        assert_eq!(preview_full.items[0].observed_at, Some(1010));
        assert_eq!(
            preview_full.items[0].observation_status,
            ObservationStatus::StaleCached
        );

        // 4. Marking dirty or invalidating generation clears cache immediately.
        cache.mark_resource_dirty("dev-a", "cfg:claude");
        assert!(cache
            .lookup_profile_snapshot(
                "dev-a",
                "fp-a",
                "alice",
                TargetPlatformKind::Linux,
                7,
                3,
                &profile.records,
                true,
                1055
            )
            .is_none());
    }
}
