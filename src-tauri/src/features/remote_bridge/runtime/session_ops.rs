//! Unified session operation boundary, generation freeze/fencing, per-device
//! historical recovery isolation, and per-target settings resource locks
//! (DF-CLOSE-01 / R-06 / R-07).
//!
//! Lock hierarchy (strict, deadlock-free):
//! 1. `remote_bridge::Store` (`StateStore::inner`) — <1ms snapshots & state transitions ONLY.
//! 2. `SessionOperationRegistry` (`StateStore::ops`) — <1ms permit register / freeze / release.
//!    `Store` may call `ops` briefly; `ops` NEVER locks `Store`.
//!    `wait_for_generation_drain` is ALWAYS called OUTSIDE `Store` lock.
//! 3. Resource-level locks (`remote_settings_mutex`, owner-file lock, per-device
//!    `RecoveryJournal` lock, `skills::OPERATIONS`) — ALWAYS acquired OUTSIDE `Store` & `ops`.
//! 4. Network / SSH / subprocess / slow disk I/O — NEVER executed under `Store` or `ops`.

use super::BridgeResult;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Instant,
};

const MAX_FROZEN_GENERATIONS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::features::remote_bridge) enum SessionOpKind {
    ConfigApply,
    ConfigRestore,
    ExtensionApply,
    ExtensionRestore,
    SkillEnable,
    SkillDisable,
    VscodeNetworkApply,
    SessionEnvApply,
    ProfileSync,
    CapabilityChange,
    NetworkMigration,
    AiMigration,
}

impl SessionOpKind {
    pub(in crate::features::remote_bridge) fn as_str(self) -> &'static str {
        match self {
            Self::ConfigApply => "configApply",
            Self::ConfigRestore => "configRestore",
            Self::ExtensionApply => "extensionApply",
            Self::ExtensionRestore => "extensionRestore",
            Self::SkillEnable => "skillEnable",
            Self::SkillDisable => "skillDisable",
            Self::VscodeNetworkApply => "vscodeNetworkApply",
            Self::SessionEnvApply => "sessionEnvApply",
            Self::ProfileSync => "profileSync",
            Self::CapabilityChange => "capabilityChange",
            Self::NetworkMigration => "networkMigration",
            Self::AiMigration => "aiMigration",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct WritePermitBinding {
    pub device_id: String,
    pub account: String,
    pub host_fingerprint: String,
    pub generation: u64,
    pub kind: SessionOpKind,
}

struct ActiveOpEntry {
    binding: WritePermitBinding,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct RegistryState {
    next_ticket: u64,
    all_frozen: bool,
    frozen_generations: HashSet<u64>,
    frozen_order: VecDeque<u64>,
    active_ops: HashMap<u64, ActiveOpEntry>,
    active_device_recoveries: HashSet<String>,
    resource_locks: HashMap<String, Arc<Mutex<()>>>,
}

#[derive(Default)]
struct RegistryInner {
    state: Mutex<RegistryState>,
    drained: Condvar,
}

/// Owned directly by `StateStore` (single Store ownership, zero parallel Store).
#[derive(Default)]
pub(in crate::features::remote_bridge) struct SessionOperationRegistry {
    inner: Arc<RegistryInner>,
}

/// RAII fencing permit for a single remote write / mutation bound to one
/// `(device_id, account, host_fingerprint, generation, kind)`.
pub(in crate::features::remote_bridge) struct SessionWritePermit {
    ticket: u64,
    binding: WritePermitBinding,
    cancelled: Arc<AtomicBool>,
    inner: Arc<RegistryInner>,
}

impl SessionWritePermit {
    pub(in crate::features::remote_bridge) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || super::is_stopping()
    }

    pub(in crate::features::remote_bridge) fn check_active(&self) -> BridgeResult<()> {
        if self.is_cancelled() {
            return Err("operationCancelled".into());
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn binding(&self) -> &WritePermitBinding {
        &self.binding
    }
}

impl Drop for SessionWritePermit {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.active_ops.remove(&self.ticket);
            self.inner.drained.notify_all();
        }
    }
}

/// RAII per-device historical recovery slot so restoring historical device B
/// never blocks or touches active connected device A or historical device C.
pub(in crate::features::remote_bridge) struct HistoricalRecoveryGuard {
    device_id: String,
    inner: Arc<RegistryInner>,
}

impl Drop for HistoricalRecoveryGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.active_device_recoveries.remove(&self.device_id);
        }
    }
}

impl SessionOperationRegistry {
    /// Atomically checks whether `binding.generation` is unfrozen and registers
    /// an active write permit. Safe to call while holding `Store` lock (<1ms).
    pub(in crate::features::remote_bridge) fn try_acquire_write_permit(
        &self,
        binding: WritePermitBinding,
    ) -> BridgeResult<SessionWritePermit> {
        if super::is_stopping() {
            return Err("bridgeUnavailable".into());
        }
        let mut state = self.inner.state.lock().map_err(|_| "stateUnavailable")?;
        if state.all_frozen || state.frozen_generations.contains(&binding.generation) {
            return Err("restoreInProgress".into());
        }
        state.next_ticket = state.next_ticket.wrapping_add(1).max(1);
        let ticket = state.next_ticket;
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active_ops.insert(
            ticket,
            ActiveOpEntry {
                binding: binding.clone(),
                cancelled: Arc::clone(&cancelled),
            },
        );
        Ok(SessionWritePermit {
            ticket,
            binding,
            cancelled,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Freezes `generation` so ZERO new write permits may start for it, and
    /// signals cancellation to all currently active permits of `generation`.
    /// Returns the number of currently in-flight permits for `generation`.
    pub(in crate::features::remote_bridge) fn freeze_generation(&self, generation: u64) -> usize {
        let Ok(mut state) = self.inner.state.lock() else {
            return 0;
        };
        if state.frozen_generations.insert(generation) {
            state.frozen_order.push_back(generation);
            while state.frozen_order.len() > MAX_FROZEN_GENERATIONS {
                if let Some(evicted) = state.frozen_order.pop_front() {
                    state.frozen_generations.remove(&evicted);
                }
            }
        }
        let mut active = 0usize;
        for entry in state.active_ops.values() {
            if entry.binding.generation == generation {
                entry.cancelled.store(true, Ordering::Release);
                active += 1;
            }
        }
        active
    }

    /// Freezes all generations permanently for application shutdown and cancels
    /// every active write permit across all generations.
    pub(in crate::features::remote_bridge) fn freeze_all(&self) -> usize {
        let Ok(mut state) = self.inner.state.lock() else {
            return 0;
        };
        state.all_frozen = true;
        let mut active = 0usize;
        for entry in state.active_ops.values() {
            entry.cancelled.store(true, Ordering::Release);
            active += 1;
        }
        active
    }

    /// Clears a specific generation from the frozen set only if needed (e.g.
    /// when advancing cleanly to a brand-new generation on fresh connect).
    pub(in crate::features::remote_bridge) fn is_generation_frozen(&self, generation: u64) -> bool {
        self.inner
            .state
            .lock()
            .map(|state| state.all_frozen || state.frozen_generations.contains(&generation))
            .unwrap_or(true)
    }

    /// Bounded condvar wait OUTSIDE `Store` lock until all active write permits
    /// of `generation` complete or `deadline` expires. Returns any still-active
    /// operation kinds so callers can honestly report delivery-unknown cleanup.
    pub(in crate::features::remote_bridge) fn wait_for_generation_drain(
        &self,
        generation: u64,
        deadline: Instant,
    ) -> Vec<SessionOpKind> {
        let Ok(mut state) = self.inner.state.lock() else {
            return Vec::new();
        };
        loop {
            let remaining: Vec<SessionOpKind> = state
                .active_ops
                .values()
                .filter(|entry| entry.binding.generation == generation)
                .map(|entry| entry.binding.kind)
                .collect();
            if remaining.is_empty() {
                return Vec::new();
            }
            let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                return remaining;
            };
            if wait.is_zero() {
                return remaining;
            }
            let Ok((next, _)) = self.inner.drained.wait_timeout(state, wait) else {
                return remaining;
            };
            state = next;
        }
    }

    /// Bounded condvar wait for ALL active write permits across all generations
    /// (used during coordinated application exit with shared 3s/200ms deadline).
    pub(in crate::features::remote_bridge) fn wait_for_all_drain(
        &self,
        deadline: Instant,
    ) -> Vec<SessionOpKind> {
        let Ok(mut state) = self.inner.state.lock() else {
            return Vec::new();
        };
        loop {
            let remaining: Vec<SessionOpKind> = state
                .active_ops
                .values()
                .map(|entry| entry.binding.kind)
                .collect();
            if remaining.is_empty() {
                return Vec::new();
            }
            let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                return remaining;
            };
            if wait.is_zero() {
                return remaining;
            }
            let Ok((next, _)) = self.inner.drained.wait_timeout(state, wait) else {
                return remaining;
            };
            state = next;
        }
    }

    /// Claims an exclusive per-device historical recovery slot without touching
    /// global active-session `recovery_in_flight` or other devices.
    pub(in crate::features::remote_bridge) fn try_acquire_device_recovery(
        &self,
        device_id: &str,
    ) -> BridgeResult<HistoricalRecoveryGuard> {
        let mut state = self.inner.state.lock().map_err(|_| "stateUnavailable")?;
        if !state.active_device_recoveries.insert(device_id.to_owned()) {
            return Err("restoreInProgress".into());
        }
        Ok(HistoricalRecoveryGuard {
            device_id: device_id.to_owned(),
            inner: Arc::clone(&self.inner),
        })
    }

    #[cfg(test)]
    pub(in crate::features::remote_bridge) fn active_ops_count(&self, generation: u64) -> usize {
        self.inner
            .state
            .lock()
            .map(|state| {
                state
                    .active_ops
                    .values()
                    .filter(|entry| entry.binding.generation == generation)
                    .count()
            })
            .unwrap_or(0)
    }

    /// Returns a per-resource mutex keyed strictly by normalized
    /// `(target_id, account, resource_scope)` so VS Code network setup and
    /// Claude extension updates targeting the same remote `Machine/settings.json`
    /// serialize cleanly without holding `Store` lock.
    pub(in crate::features::remote_bridge) fn remote_resource_mutex(
        &self,
        target_id: &str,
        account: &str,
        resource_scope: &str,
    ) -> BridgeResult<Arc<Mutex<()>>> {
        let key = format!(
            "{}|{}|{}",
            target_id.trim(),
            account.trim().to_ascii_lowercase(),
            resource_scope.trim()
        );
        let mut state = self.inner.state.lock().map_err(|_| "stateUnavailable")?;
        Ok(state
            .resource_locks
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_bridge::{
        credential_cache, ssh::ManagedSsh, StateStore, Status, Store,
    };
    use std::{sync::Barrier, thread, time::Duration};

    fn binding(device: &str, generation: u64, kind: SessionOpKind) -> WritePermitBinding {
        WritePermitBinding {
            device_id: device.into(),
            account: "alice".into(),
            host_fingerprint: "f".repeat(64),
            generation,
            kind,
        }
    }

    #[test]
    fn df_close_01_freeze_blocks_old_generation_before_remote_write_and_drains_inflight() {
        let reg = SessionOperationRegistry::default();

        // 1. Acquire permit on generation 10 before freeze.
        let permit = reg
            .try_acquire_write_permit(binding("dev-a", 10, SessionOpKind::VscodeNetworkApply))
            .unwrap();
        assert_eq!(reg.active_ops_count(10), 1);

        // 2. Freeze generation 10: cancels in-flight permit & blocks any new permit on gen 10.
        assert_eq!(reg.freeze_generation(10), 1);
        assert!(permit.is_cancelled());
        assert_eq!(permit.check_active().unwrap_err(), "operationCancelled");
        assert_eq!(
            reg.try_acquire_write_permit(binding("dev-a", 10, SessionOpKind::ConfigApply))
                .err()
                .as_deref(),
            Some("restoreInProgress")
        );

        // 3. New generation 11 is unfrozen and accepts permits immediately.
        let next_permit = reg
            .try_acquire_write_permit(binding("dev-a", 11, SessionOpKind::ConfigApply))
            .unwrap();
        assert!(!next_permit.is_cancelled());
        drop(next_permit);

        // 4. Bounded drain wakes up as soon as permit drops.
        let started = Instant::now();
        let dropper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            drop(permit);
        });
        let undrained = reg.wait_for_generation_drain(10, Instant::now() + Duration::from_secs(2));
        dropper.join().unwrap();
        assert!(undrained.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn df_close_01_inflight_hung_write_reports_uncertain_delivery_at_deadline_without_hanging() {
        let reg = SessionOperationRegistry::default();
        let _hung_permit = reg
            .try_acquire_write_permit(binding("dev-a", 21, SessionOpKind::ConfigApply))
            .unwrap();
        assert_eq!(reg.freeze_generation(21), 1);

        let started = Instant::now();
        let undrained =
            reg.wait_for_generation_drain(21, Instant::now() + Duration::from_millis(80));
        assert_eq!(undrained, vec![SessionOpKind::ConfigApply]);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "bounded drain must honor shared absolute deadline"
        );
    }

    #[test]
    fn df_close_01_historical_recovery_isolates_devices_without_blocking_active_session() {
        let reg = SessionOperationRegistry::default();
        // Active session on dev-A holds write permit on gen 5.
        let active_a = reg
            .try_acquire_write_permit(binding("dev-a", 5, SessionOpKind::SkillEnable))
            .unwrap();

        // Two distinct historical devices (dev-B, dev-C) acquire recovery slots concurrently.
        let hist_b = reg.try_acquire_device_recovery("dev-b").unwrap();
        let hist_c = reg.try_acquire_device_recovery("dev-c").unwrap();
        // Duplicate concurrent recovery on dev-B fails closed with restoreInProgress.
        assert_eq!(
            reg.try_acquire_device_recovery("dev-b").err().as_deref(),
            Some("restoreInProgress")
        );
        // Active session dev-A is completely unaffected!
        assert!(!active_a.is_cancelled());

        drop(hist_b);
        // After dev-B releases, dev-B can recover again.
        let _hist_b_again = reg.try_acquire_device_recovery("dev-b").unwrap();
        drop(hist_c);
        drop(active_a);
    }

    #[test]
    fn df_close_01_blocking_fake_ssh_outside_store_lock_keeps_ui_and_store_readable() {
        struct DummySsh;
        impl ManagedSsh for DummySsh {
            fn is_running(&mut self) -> BridgeResult<bool> {
                Ok(true)
            }
        }

        let state_store = Arc::new(StateStore::default());
        {
            let mut guard = state_store.lock().unwrap();
            guard.connection_generation = 42;
            guard.child = Some(Box::new(DummySsh));
            guard.summary.status = Status::Connected;
        }

        let entered_io = Arc::new(Barrier::new(2));
        let release_io = Arc::new(Barrier::new(2));
        let s_bg = Arc::clone(&state_store);
        let entered_bg = Arc::clone(&entered_io);
        let release_bg = Arc::clone(&release_io);

        // Simulate a write path acquiring Store briefly -> permit -> dropping Store -> blocking fake SSH.
        let worker = thread::spawn(move || {
            let permit = {
                let state = s_bg.lock().unwrap();
                assert_eq!(state.connection_generation, 42);
                s_bg.ops
                    .try_acquire_write_permit(binding("dev-a", 42, SessionOpKind::ConfigApply))
                    .unwrap()
            };
            // Store lock is now DROPPED before blocking fake SSH!
            entered_bg.wait();
            release_bg.wait();
            assert!(permit.is_cancelled(), "freeze must cancel in-flight write");
        });

        entered_io.wait();
        // While fake SSH is blocked, BOTH Store::try_lock AND cached_summary MUST succeed immediately!
        let started = Instant::now();
        assert!(state_store.try_lock().is_ok());
        assert_eq!(state_store.cached_summary().status, Status::Connected);
        assert!(started.elapsed() < Duration::from_millis(50));

        // Freeze generation 42 cleanly while fake SSH is blocked.
        assert_eq!(state_store.ops.freeze_generation(42), 1);
        release_io.wait();
        worker.join().unwrap();
        assert!(state_store
            .ops
            .wait_for_generation_drain(42, Instant::now() + Duration::from_secs(1))
            .is_empty());
    }

    #[test]
    fn df_close_01_old_session_teardown_guard_never_wipes_new_session_credentials() {
        let fp_old = "1".repeat(64);
        let fp_new = "2".repeat(64);
        let protected_old = credential_cache::protect(b"old-secret", &fp_old).unwrap();
        let protected_new = credential_cache::protect(b"new-secret", &fp_new).unwrap();
        credential_cache::store(fp_old.clone(), protected_old).unwrap();
        credential_cache::store(fp_new.clone(), protected_new).unwrap();

        // Simulate global Store having ALREADY moved on to a newer active generation.
        {
            let mut state = super::super::lock().unwrap();
            state.connection_generation = state.connection_generation.wrapping_add(10);
            state.target_fingerprint = Some(fp_new.clone());
        }
        let stale_disconnect_gen = {
            let state = super::super::lock().unwrap();
            state.connection_generation.wrapping_sub(1)
        };
        {
            let _guard = super::super::RecoveryControlTeardownGuard {
                clear_control: true,
                disconnect_generation: Some(stale_disconnect_gen),
                target_fingerprint: Some(fp_old.clone()),
            };
        }

        // New session's credential MUST survive; only old unused fingerprint may be cleared.
        assert!(
            credential_cache::contains(&fp_new),
            "stale session teardown MUST NEVER wipe a newer session's credential"
        );
        // Clean up test credentials & Store state.
        credential_cache::clear_if_matches(&fp_old);
        credential_cache::clear_if_matches(&fp_new);
        if let Ok(mut state) = super::super::lock() {
            state.target_fingerprint = None;
        }
    }

    #[test]
    fn df_close_01_state_store_retire_for_shutdown_freezes_all_generations_atomically() {
        let state_store = StateStore::default();
        let permit = state_store
            .ops
            .try_acquire_write_permit(binding("dev-a", 0, SessionOpKind::VscodeNetworkApply))
            .unwrap();
        let retired: Store = state_store.retire_for_shutdown();
        let _ = retired;
        assert!(permit.is_cancelled());
        assert!(state_store.ops.is_generation_frozen(0));
        assert!(state_store.ops.is_generation_frozen(999));
        assert_eq!(
            state_store
                .ops
                .try_acquire_write_permit(binding("dev-a", 1, SessionOpKind::ConfigApply))
                .err()
                .as_deref(),
            Some("restoreInProgress")
        );
    }
}
