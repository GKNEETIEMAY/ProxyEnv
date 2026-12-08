//! Real Win32 Job-owned process supervision for the Windows owner authority
//! (C-F01 + C-F03).
//!
//! Security & ownership invariants:
//! - NEVER terminates an arbitrary caller-supplied PID. Every supervised shell
//!   or process is launched directly inside an authority-owned Win32 Job Object
//!   (`OwnedProcess` with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), so termination
//!   always operates on verified OS Job/process handles and cannot be tricked
//!   by PID reuse or kill unrelated processes.
//! - NEVER signs or marks `terminated = true` before `OwnedProcess::close_until`
//!   confirms `process_exited && job_empty && termination_error.is_none() &&
//!   !timed_out`. Incomplete or failed terminations stay in `CleanupPending`
//!   retaining the live `OwnedProcess` handle for bounded background retry.

use super::super::{
    remote_terminal::{validate_remote_working_directory, RemoteWindowsShell},
    safety::{owned_process::OwnedProcess, policy::ReviewScope},
};
use super::protocol::ShellSupervisionReceipt;
use crate::features::{
    proxy::{ProxyEndpoint, ProxyProtocol},
    remote_bridge::{target_os::windows::process_environment::ProcessEnvironment, BridgeResult},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const TERMINATION_BUDGET: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminationOutcome {
    Terminated { pid: Option<u32> },
    Pending { pid: Option<u32>, reason: String },
    Failed { pid: Option<u32>, reason: String },
}

impl TerminationOutcome {
    pub fn is_terminated(&self) -> bool {
        matches!(self, Self::Terminated { .. })
    }

    pub fn status_label(&self) -> &'static str {
        match self {
            Self::Terminated { .. } => "terminated",
            Self::Pending { .. } => "pending",
            Self::Failed { .. } => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    Running,
    CleanupPending,
    Terminated,
}

struct SupervisedEntry {
    review: ReviewScope,
    generation: u64,
    attempt_hex: String,
    shell: String,
    deadline_unix: u64,
    pid: Option<u32>,
    process: Option<OwnedProcess>,
    state: EntryState,
    #[cfg(test)]
    fail_close_for_test: bool,
}

#[derive(Default)]
pub(in super::super) struct SupervisionManager {
    entries: Mutex<HashMap<(String, u64, String), SupervisedEntry>>,
}

impl SupervisionManager {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Spawns a fixed allowlisted Windows shell (`cmd`, `powershell51`, `pwsh7`)
    /// directly inside an authority-owned Win32 Job Object with child-only proxy
    /// environment variables (ZERO `setx`, registry, WinHTTP, or profile writes).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_owned_shell(
        &self,
        review: ReviewScope,
        generation: u64,
        attempt_hex: String,
        shell: RemoteWindowsShell,
        remote_port: u16,
        protocol: ProxyProtocol,
        working_dir: Option<&str>,
        deadline_unix: u64,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        if attempt_hex.len() != 32 || !attempt_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalidRequest".into());
        }
        let validated_cwd = match working_dir {
            Some(dir) => Some(PathBuf::from(validate_remote_working_directory(dir)?)),
            None => None,
        };
        let endpoint = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: remote_port,
            protocol,
        };
        let env = ProcessEnvironment::prepare(&endpoint, std::env::vars_os())
            .map_err(|_| "windowsManagedTerminalUnavailable")?;
        let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let (exe, args): (PathBuf, Vec<String>) = match shell {
            RemoteWindowsShell::Cmd => (
                PathBuf::from(&system_root).join("System32\\cmd.exe"),
                vec!["/d".into(), "/k".into()],
            ),
            RemoteWindowsShell::WindowsPowerShell51 => (
                PathBuf::from(&system_root)
                    .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
                vec!["-NoLogo".into(), "-NoProfile".into(), "-NoExit".into()],
            ),
            RemoteWindowsShell::PowerShell7 => (
                PathBuf::from("pwsh.exe"),
                vec!["-NoLogo".into(), "-NoProfile".into(), "-NoExit".into()],
            ),
        };
        self.spawn_owned_process_inner(
            review,
            generation,
            attempt_hex,
            shell.as_str().to_owned(),
            &exe,
            &args,
            validated_cwd.as_deref(),
            Some(env.block()),
            deadline_unix,
            false,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn spawn_owned_process_for_test(
        &self,
        review: ReviewScope,
        generation: u64,
        attempt_hex: String,
        shell_label: String,
        exe: &Path,
        args: &[String],
        cwd: Option<&Path>,
        env_block: Option<&[u16]>,
        deadline_unix: u64,
        fail_close_for_test: bool,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        self.spawn_owned_process_inner(
            review,
            generation,
            attempt_hex,
            shell_label,
            exe,
            args,
            cwd,
            env_block,
            deadline_unix,
            fail_close_for_test,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_owned_process_inner(
        &self,
        review: ReviewScope,
        generation: u64,
        attempt_hex: String,
        shell_label: String,
        exe: &Path,
        args: &[String],
        cwd: Option<&Path>,
        env_block: Option<&[u16]>,
        deadline_unix: u64,
        fail_close_for_test: bool,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        let key = (review.review.clone(), generation, attempt_hex.clone());
        // Reserve key slot BEFORE spawning so duplicate attempts never race or
        // create an unsupervised running window.
        {
            let map = self.entries.lock().map_err(|_| "stateUnavailable")?;
            if map.contains_key(&key) {
                return Err("windowsManagedTerminalBusy".into());
            }
        }
        let mut process = OwnedProcess::spawn_managed_process(exe, args, cwd, env_block)
            .map_err(|_| "windowsManagedTerminalUnavailable")?;
        let pid = process.pid();
        process.resume().map_err(|_| {
            let _ = process.close_until(Instant::now() + Duration::from_secs(2));
            "windowsManagedTerminalUnavailable".to_owned()
        })?;

        let receipt = ShellSupervisionReceipt {
            version: 1,
            review: review.clone(),
            generation,
            attempt_hex: attempt_hex.clone(),
            shell: shell_label.clone(),
            deadline_unix,
            supervised_pid: pid,
            terminated: false,
        };
        let mut map = self.entries.lock().map_err(|_| "stateUnavailable")?;
        if map.contains_key(&key) {
            let _ = process.close_until(Instant::now() + Duration::from_secs(2));
            return Err("windowsManagedTerminalBusy".into());
        }
        map.insert(
            key,
            SupervisedEntry {
                review,
                generation,
                attempt_hex,
                shell: shell_label,
                deadline_unix,
                pid,
                process: Some(process),
                state: EntryState::Running,
                #[cfg(test)]
                fail_close_for_test,
            },
        );
        #[cfg(not(test))]
        let _ = fail_close_for_test;
        Ok(receipt)
    }

    /// Executes real Win32 Job termination FIRST, verifies `process_exited &&
    /// job_empty`, and ONLY THEN marks `Terminated` and returns a receipt with
    /// `terminated = true`. Incomplete or failed termination preserves ownership
    /// in `CleanupPending` and returns `Pending` / `Failed` (NEVER `terminated = true`).
    pub(super) fn terminate_attempt(
        &self,
        review: &ReviewScope,
        generation: u64,
        attempt_hex: &str,
        deadline: Instant,
    ) -> BridgeResult<(Option<ShellSupervisionReceipt>, TerminationOutcome)> {
        let key = (review.review.clone(), generation, attempt_hex.to_owned());
        let mut map = self.entries.lock().map_err(|_| "stateUnavailable")?;
        let entry = map
            .get_mut(&key)
            .ok_or("windowsManagedTerminalCleanupIncomplete")?;
        if entry.review != *review {
            return Err("windowsAuthorityUnauthorized".into());
        }
        if entry.state == EntryState::Terminated {
            let receipt = ShellSupervisionReceipt {
                version: 1,
                review: entry.review.clone(),
                generation: entry.generation,
                attempt_hex: entry.attempt_hex.clone(),
                shell: entry.shell.clone(),
                deadline_unix: entry.deadline_unix,
                supervised_pid: entry.pid,
                terminated: true,
            };
            return Ok((
                Some(receipt),
                TerminationOutcome::Terminated { pid: entry.pid },
            ));
        }

        let outcome = close_entry_process(entry, deadline);
        if outcome.is_terminated() {
            entry.state = EntryState::Terminated;
            entry.process = None;
            let receipt = ShellSupervisionReceipt {
                version: 1,
                review: entry.review.clone(),
                generation: entry.generation,
                attempt_hex: entry.attempt_hex.clone(),
                shell: entry.shell.clone(),
                deadline_unix: entry.deadline_unix,
                supervised_pid: entry.pid,
                terminated: true,
            };
            Ok((Some(receipt), outcome))
        } else {
            entry.state = EntryState::CleanupPending;
            Ok((None, outcome))
        }
    }

    pub(super) fn terminate_all_for_review(
        &self,
        review: &ReviewScope,
        deadline: Instant,
    ) -> TerminationOutcome {
        let Ok(mut map) = self.entries.lock() else {
            return TerminationOutcome::Failed {
                pid: None,
                reason: "stateUnavailable".into(),
            };
        };
        let mut last_pid = None;
        let mut any_pending = false;
        let mut pending_reason = String::new();
        for entry in map.values_mut() {
            if entry.review != *review || entry.state == EntryState::Terminated {
                continue;
            }
            last_pid = entry.pid;
            let outcome = close_entry_process(entry, deadline);
            if outcome.is_terminated() {
                entry.state = EntryState::Terminated;
                entry.process = None;
            } else {
                entry.state = EntryState::CleanupPending;
                any_pending = true;
                pending_reason = match outcome {
                    TerminationOutcome::Pending { reason, .. }
                    | TerminationOutcome::Failed { reason, .. } => reason,
                    TerminationOutcome::Terminated { .. } => String::new(),
                };
            }
        }
        if any_pending {
            TerminationOutcome::Pending {
                pid: last_pid,
                reason: pending_reason,
            }
        } else {
            TerminationOutcome::Terminated { pid: last_pid }
        }
    }

    pub(super) fn sweep_expired_deadlines(&self, now_unix: u64) -> usize {
        let Ok(mut map) = self.entries.lock() else {
            return 0;
        };
        let deadline = Instant::now() + TERMINATION_BUDGET;
        let mut count = 0usize;
        for entry in map.values_mut() {
            let should_close = match entry.state {
                EntryState::Running => now_unix >= entry.deadline_unix,
                EntryState::CleanupPending => true,
                EntryState::Terminated => false,
            };
            if !should_close {
                continue;
            }
            count += 1;
            let outcome = close_entry_process(entry, deadline);
            if outcome.is_terminated() {
                entry.state = EntryState::Terminated;
                entry.process = None;
            } else {
                entry.state = EntryState::CleanupPending;
            }
        }
        count
    }

    pub(super) fn terminate_all_on_shutdown(&self, deadline: Instant) {
        if let Ok(mut map) = self.entries.lock() {
            for entry in map.values_mut() {
                if entry.state != EntryState::Terminated {
                    let outcome = close_entry_process(entry, deadline);
                    if outcome.is_terminated() {
                        entry.state = EntryState::Terminated;
                        entry.process = None;
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(in super::super) fn entry_is_pending(
        &self,
        review_id: &str,
        generation: u64,
        attempt: &str,
    ) -> bool {
        self.entries
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&(review_id.to_owned(), generation, attempt.to_owned()))
                    .map(|e| e.state == EntryState::CleanupPending && e.process.is_some())
            })
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(in super::super) fn clear_test_fault(
        &self,
        review_id: &str,
        generation: u64,
        attempt: &str,
    ) {
        if let Ok(mut map) = self.entries.lock() {
            if let Some(entry) =
                map.get_mut(&(review_id.to_owned(), generation, attempt.to_owned()))
            {
                entry.fail_close_for_test = false;
            }
        }
    }
}

fn close_entry_process(entry: &mut SupervisedEntry, deadline: Instant) -> TerminationOutcome {
    #[cfg(test)]
    if entry.fail_close_for_test {
        return TerminationOutcome::Pending {
            pid: entry.pid,
            reason: "injectedTerminationPending".into(),
        };
    }
    let Some(proc) = entry.process.as_mut() else {
        return TerminationOutcome::Failed {
            pid: entry.pid,
            reason: "missingOwnedProcessHandle".into(),
        };
    };
    let report = proc.close_until(deadline);
    if report.process_exited
        && report.job_empty
        && report.termination_error.is_none()
        && !report.timed_out
    {
        TerminationOutcome::Terminated { pid: entry.pid }
    } else if report.timed_out {
        TerminationOutcome::Pending {
            pid: entry.pid,
            reason: "terminationTimedOut".into(),
        }
    } else {
        TerminationOutcome::Failed {
            pid: entry.pid,
            reason: "jobCleanupIncomplete".into(),
        }
    }
}
