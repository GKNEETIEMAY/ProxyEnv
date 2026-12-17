//! Priority & single-flight background task scheduler owned by `StateStore`
//! (DF-CLOSE-04 / R-08 & DF-CLOSE-07 / R-12).
//!
//! Coordinates high-priority control/disconnect paths against low-priority
//! background SSH reads (tool discovery, extension inspection, VS Code refresh,
//! session observation refresh) with:
//! - Single-flight deduplication keyed by `(target_id, op_kind)`
//! - Bounded low-priority concurrency (`MAX_CONCURRENT_LOW_TASKS = 2`)
//! - Immediate yield/skip when a generation is frozen or shutdown is in progress
//! - Zero nested locking against `Store` (never locks `Store` internally).

use super::session_ops::SessionOperationRegistry;
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_CONCURRENT_LOW_TASKS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TaskPriority {
    /// Disconnect, cutoff, revocation: never throttled by background work.
    High,
    /// Explicit user action: connect, capability toggle, config apply.
    Normal,
    /// Background polling: tool discovery, extension scan, VS Code refresh, observation.
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleSkipReason {
    FrozenOrStopping,
    DuplicateInFlight,
    RateLimited,
    BackgroundSaturated,
}

#[derive(Default)]
struct SchedulerInner {
    inflight_keys: HashSet<String>,
    last_completed: HashMap<String, Instant>,
    active_low_count: usize,
}

#[derive(Default)]
pub struct TaskScheduler {
    inner: Mutex<SchedulerInner>,
}

pub struct ScheduledTaskGuard<'a> {
    scheduler: &'a TaskScheduler,
    key: String,
    priority: TaskPriority,
    record_completion: bool,
}

impl<'a> ScheduledTaskGuard<'a> {
    /// Marks that this task completed usefully so `min_interval` rate-limiting
    /// applies to subsequent redundant background triggers.
    pub fn mark_completed(&mut self) {
        self.record_completion = true;
    }
}

impl Drop for ScheduledTaskGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.scheduler.inner.lock() {
            guard.inflight_keys.remove(&self.key);
            if self.priority == TaskPriority::Low {
                guard.active_low_count = guard.active_low_count.saturating_sub(1);
            }
            if self.record_completion {
                guard
                    .last_completed
                    .insert(self.key.clone(), Instant::now());
            }
        }
    }
}

impl TaskScheduler {
    /// Attempts to claim a single-flight execution slot for `key`.
    /// - `Low` priority tasks immediately yield when `generation` is frozen,
    ///   when an identical `key` is already in-flight, when `min_interval` has
    ///   not elapsed since last completion, or when `MAX_CONCURRENT_LOW_TASKS`
    ///   are already running.
    /// - `High` and `Normal` priority tasks are NEVER throttled by `active_low_count`.
    pub fn try_acquire(
        &self,
        key: impl Into<String>,
        priority: TaskPriority,
        generation: Option<u64>,
        min_interval: Option<Duration>,
        ops: &SessionOperationRegistry,
    ) -> Result<ScheduledTaskGuard<'_>, ScheduleSkipReason> {
        if priority == TaskPriority::Low {
            if let Some(gen_id) = generation {
                if ops.is_generation_frozen(gen_id) {
                    return Err(ScheduleSkipReason::FrozenOrStopping);
                }
            }
        }
        let key = key.into();
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ScheduleSkipReason::FrozenOrStopping)?;
        if guard.inflight_keys.contains(&key) {
            return Err(ScheduleSkipReason::DuplicateInFlight);
        }
        if priority == TaskPriority::Low {
            if let Some(interval) = min_interval {
                if guard
                    .last_completed
                    .get(&key)
                    .is_some_and(|ts| ts.elapsed() < interval)
                {
                    return Err(ScheduleSkipReason::RateLimited);
                }
            }
            if guard.active_low_count >= MAX_CONCURRENT_LOW_TASKS {
                return Err(ScheduleSkipReason::BackgroundSaturated);
            }
            guard.active_low_count += 1;
        }
        guard.inflight_keys.insert(key.clone());
        Ok(ScheduledTaskGuard {
            scheduler: self,
            key,
            priority,
            record_completion: false,
        })
    }

    pub fn clear_rate_limits(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.last_completed.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn df_close_04_scheduler_dedupes_caps_low_concurrency_and_yields_to_high_priority_freeze() {
        let ops = Arc::new(SessionOperationRegistry::default());
        let sched = Arc::new(TaskScheduler::default());

        // Single-flight deduplication for same key:
        let mut g1 = sched
            .try_acquire("discover:dev1", TaskPriority::Low, Some(1), None, &ops)
            .expect("first acquire succeeds");
        assert_eq!(
            sched
                .try_acquire("discover:dev1", TaskPriority::Low, Some(1), None, &ops)
                .err(),
            Some(ScheduleSkipReason::DuplicateInFlight)
        );

        // Concurrency cap for low-priority tasks (max 2):
        let g2 = sched
            .try_acquire("ext:dev1", TaskPriority::Low, Some(1), None, &ops)
            .expect("second low task succeeds");
        assert_eq!(
            sched
                .try_acquire("vscode:dev1", TaskPriority::Low, Some(1), None, &ops)
                .err(),
            Some(ScheduleSkipReason::BackgroundSaturated)
        );

        // High-priority task is NEVER blocked by saturated low-priority slots:
        let high = sched
            .try_acquire("disconnect:dev1", TaskPriority::High, Some(1), None, &ops)
            .expect("high priority never starved by low tasks");
        drop(high);

        // Rate limiting after marked completion:
        g1.mark_completed();
        drop(g1);
        drop(g2);
        assert_eq!(
            sched
                .try_acquire(
                    "discover:dev1",
                    TaskPriority::Low,
                    Some(1),
                    Some(Duration::from_secs(10)),
                    &ops
                )
                .err(),
            Some(ScheduleSkipReason::RateLimited)
        );

        // Freezing generation immediately blocks low-priority tasks:
        ops.freeze_generation(1);
        assert_eq!(
            sched
                .try_acquire("obs:dev1", TaskPriority::Low, Some(1), None, &ops)
                .err(),
            Some(ScheduleSkipReason::FrozenOrStopping)
        );
    }
}
