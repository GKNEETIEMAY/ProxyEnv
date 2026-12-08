//! Production Windows SSH reverse-forward transport, verification-gated network
//! relay activation, independent hard-deadline watchdog, and unified session
//! owner (C04 + C05 + C06 + C09 + C10).
//!
//! Architecture invariants:
//! - Runs ALL network I/O, OpenSSH handshake, authority queries, listener
//!   audits, and forwarded-receipt checks OUTSIDE `remote_bridge::Store` lock.
//! - Uses `AuthenticatedRelay::start_verification_gated` so ZERO connections
//!   reach the local upstream proxy until listener + forwarded-receipt + final
//!   Store-locked commit all succeed.
//! - Spawns an independent hard-deadline watchdog thread holding a lock-free
//!   `RelayRevoker` so authorization expiry, revocation, status refresh
//!   failure, or clock anomalies immediately cut off traffic without waiting on
//!   UI, `Store` lock, or blocking proxy I/O.
//! - Owns all session resources (`OwnedProcess`, `FrozenResources`,
//!   `AuthenticatedRelay`, `VerifiedRemoteEndpoint`, `RemoteTerminalSlot`) in
//!   one unified owner inside `remote_bridge::Store` — zero second global Store.

use super::{
    authority::{
        load_verified_client_auth_key, production_data_root, production_frozen_root,
        production_history_dir, unix_now, AuthorityClient, EnrolledHost, EnrollmentLookup,
        EnrollmentStore,
    },
    handshake::{
        build_production_frozen_profile, verify_and_issue_host_identity,
        verify_host_trust_equivalence, verify_production_identity_file,
    },
    remote_terminal::{
        build_remote_shell_command, RemoteTerminalSlot, RemoteWindowsShell, VerifiedRemoteEndpoint,
    },
    safety::{
        frozen::FrozenProfile,
        frozen_resources::{FrozenResources, PendingCleanup},
        owned_process::{CloseReport, OwnedProcess, ParentPipes, PROCESS_WAIT_MS},
        policy::{
            lifecycle::{
                Enrollment, Observation, OwnedPolicyLifecycle, OwnedRecord, PolicyHistory,
                State as PolicyState,
            },
            ClockSample, LeaseScope,
        },
        policy_storage::PolicyStorage,
        runtime::local::{Completion, End, COORDINATED_EXIT_BUDGET, EXIT_FALLBACK_BUDGET},
        PreparedForward, Verification,
    },
};
use crate::features::{
    proxy::{active, plan as proxy_plan, ProxyEndpoint},
    remote_bridge::{
        authenticated_relay::{
            AuthenticatedRelay, RelayClose, RelayGateState, RelayRevoker, RouteBinding,
            RouteMigrationHandle,
        },
        ssh::{self, BoundTarget, HandshakePurpose},
        target_os::{
            windows::WindowsTargetProbe, WindowsAiState, WindowsApprovalState, WindowsBridgeView,
            WindowsTerminalState, WindowsTransportState,
        },
        BridgeResult,
    },
};
use ring::signature::Ed25519KeyPair;
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(in crate::features::remote_bridge) const NORMAL_CLOSE_BUDGET: Duration =
    Duration::from_millis(PROCESS_WAIT_MS as u64);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const WATCHDOG_TICK: Duration = Duration::from_millis(200);
const REFRESH_MARGIN_SECS: u64 = 12;

fn clock_now() -> ClockSample {
    ClockSample {
        unix_seconds: unix_now(),
        monotonic: Instant::now(),
    }
}

/// Result of launching a controlled OpenSSH process and reading its local
/// verbose stderr handshake diagnostics.
pub(super) struct SpawnedSshTunnel {
    pub process: OwnedProcess,
    pub handshake_stderr: String,
}

/// Production launcher for the real Windows system OpenSSH forward process.
pub(super) fn spawn_real_windows_ssh_forward(
    forward_args: &[String; 7],
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<SpawnedSshTunnel> {
    if ssh::is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    // Prepend `-v` so local OpenSSH client stderr emits deterministic local
    // host-key and publickey authentication diagnostics (never remote stdout).
    let mut argv = Vec::with_capacity(8);
    argv.push("-v".to_owned());
    argv.extend(forward_args.iter().cloned());

    let mut process = OwnedProcess::spawn_system_ssh(&argv).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "sshMissing".to_owned()
        } else {
            "processFailed".to_owned()
        }
    })?;
    let ParentPipes {
        input,
        output,
        mut error,
    } = process.take_pipes().ok_or("processFailed")?;
    drop(input);
    drop(output);

    if ssh::is_cancelled(cancelled) {
        let _ = process.close_until(Instant::now() + Duration::from_secs(2));
        return Err("operationCancelled".into());
    }
    process.resume().map_err(|_| "processFailed")?;

    // Collect bounded local OpenSSH stderr in a reader thread until handshake
    // completes, process exits, deadline expires, or cancellation triggers.
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let reader_buf = Arc::clone(&stderr_buf);
    let reader_done = Arc::clone(&stderr_done);
    let _reader = thread::Builder::new()
        .name("routespan-win-ssh-stderr".into())
        .spawn(move || {
            let mut chunk = [0u8; 1024];
            while let Ok(n) = error.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut buf) = reader_buf.lock() {
                    if buf.len() < 32 * 1024 {
                        let take = n.min(32 * 1024 - buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                }
            }
            reader_done.store(true, Ordering::Release);
        });

    let handshake_deadline = deadline.min(Instant::now() + HANDSHAKE_TIMEOUT);
    loop {
        if ssh::is_cancelled(cancelled) {
            let _ = process.close_until(Instant::now() + Duration::from_secs(2));
            return Err("operationCancelled".into());
        }
        let snapshot = stderr_buf
            .lock()
            .map(|buf| String::from_utf8_lossy(&buf).into_owned())
            .unwrap_or_default();
        let lower = snapshot.to_ascii_lowercase();
        let auth_seen = lower.contains("authenticated to ")
            && lower.contains("using \"publickey\"")
            && (lower.contains("remote forward success")
                || lower.contains("entering interactive session")
                || lower.contains("pledge:"));
        let error_seen = lower.contains("host key verification failed")
            || lower.contains("remote host identification has changed")
            || lower.contains("permission denied")
            || lower.contains("authentication failed")
            || lower.contains("remote port forwarding failed");
        if auth_seen {
            return Ok(SpawnedSshTunnel {
                process,
                handshake_stderr: snapshot,
            });
        }
        if error_seen || !matches!(process.is_running(), Ok(true)) {
            let _ = process.close_until(Instant::now() + Duration::from_secs(2));
            if snapshot.is_empty() {
                return Err("forwardDenied".into());
            }
            return Err(ssh::classify_ssh_error(&snapshot));
        }
        if Instant::now() >= handshake_deadline {
            let _ = process.close_until(Instant::now() + Duration::from_secs(2));
            return Err("sshTimeout".into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Clone, Debug)]
pub(in crate::features::remote_bridge) struct WindowsShutdownReport {
    pub end: End,
    pub completion: Completion,
    pub transport_close: Option<CloseReport>,
    pub terminal_close: Option<CloseReport>,
    pub relay_close: Option<RelayClose>,
    pub pending_files: Vec<String>,
    pub remote_terminal_incomplete: bool,
}

impl WindowsShutdownReport {
    pub(in crate::features::remote_bridge) fn is_complete(&self) -> bool {
        self.completion == Completion::Complete
            && !self.remote_terminal_incomplete
            && self.pending_files.is_empty()
            && self.relay_close.is_none_or(RelayClose::complete)
    }
}

/// Staged, verified Windows session built completely outside `Store` lock.
/// Upstream proxy traffic stays strictly blocked until `commit_and_activate()`
/// succeeds under `Store` lock.
pub(in crate::features::remote_bridge) struct StagedWindowsSession {
    target_id: String,
    target_fingerprint: String,
    generation: u64,
    enrolled: EnrolledHost,
    client_auth_key: Arc<Ed25519KeyPair>,
    history_dir: PathBuf,
    lifecycle: OwnedPolicyLifecycle,
    lease: OwnedRecord,
    frozen: FrozenResources,
    ssh_process: OwnedProcess,
    relay: AuthenticatedRelay,
    verified_endpoint: VerifiedRemoteEndpoint,
    bound_proxy_endpoint: ProxyEndpoint,
    bound_proxy_revision: u64,
    bound_proxy_client_identity: Option<String>,
    supported_shells: Vec<RemoteWindowsShell>,
}

impl StagedWindowsSession {
    pub(in crate::features::remote_bridge) fn target_fingerprint(&self) -> &str {
        &self.target_fingerprint
    }

    pub(in crate::features::remote_bridge) fn remote_port(&self) -> u16 {
        self.verified_endpoint.remote_port()
    }

    pub(in crate::features::remote_bridge) fn bound_proxy_endpoint(&self) -> &ProxyEndpoint {
        &self.bound_proxy_endpoint
    }

    pub(in crate::features::remote_bridge) fn bound_proxy_revision(&self) -> u64 {
        self.bound_proxy_revision
    }

    pub(in crate::features::remote_bridge) fn bound_proxy_client_identity(&self) -> Option<&str> {
        self.bound_proxy_client_identity.as_deref()
    }

    /// Unlocks the verification-gated relay and starts the independent
    /// hard-deadline watchdog. Must ONLY be called after final Store-locked
    /// generation/proxy/update checks pass.
    pub(in crate::features::remote_bridge) fn activate(self) -> BridgeResult<WindowsSessionOwner> {
        let revoker = self.relay.revocation_handle();
        self.relay.unlock_verified_general_proxy()?;

        let invalidated = Arc::new(AtomicBool::new(false));
        let invalidated_reason = Arc::new(Mutex::new(None::<End>));
        let watchdog_stop = Arc::new(AtomicBool::new(false));
        let lifecycle = Arc::new(Mutex::new(self.lifecycle));

        let wd_stop = Arc::clone(&watchdog_stop);
        let wd_invalidated = Arc::clone(&invalidated);
        let wd_reason = Arc::clone(&invalidated_reason);
        let wd_lifecycle = Arc::clone(&lifecycle);
        let wd_revoker = revoker.clone();
        let wd_scope = LeaseScope {
            review: self.enrolled.review_scope(),
            host: self.enrolled.host.clone(),
            account: self.enrolled.account.clone(),
            ssh_port: self.enrolled.ssh_port,
            host_key_sha256: self.enrolled.host_key_sha256,
            config_fingerprint: self.target_fingerprint.clone(),
            generation: self.generation,
            remote_port: self.verified_endpoint.remote_port(),
        };
        let wd_history_dir = self.history_dir.clone();
        let wd_lease = self.lease.clone();
        let wd_endpoint = self.enrolled.status_endpoint;
        let wd_issuer_key = self.enrolled.issuer.key;

        let watchdog_thread = thread::Builder::new()
            .name("routespan-win-deadline-watchdog".into())
            .spawn(move || {
                let mut authority = AuthorityClient::new(wd_endpoint, wd_issuer_key);
                let mut last_clock = clock_now();
                while !wd_stop.load(Ordering::Acquire) {
                    if crate::features::remote_bridge::is_stopping() {
                        wd_revoker.revoke();
                        wd_invalidated.store(true, Ordering::Release);
                        if let Ok(mut guard) = wd_reason.lock() {
                            guard.get_or_insert(End::ApplicationExit);
                        }
                        break;
                    }
                    let now = clock_now();
                    // Detect wall-clock rollback or monotonic anomaly immediately.
                    if now.unix_seconds < last_clock.unix_seconds
                        || now.monotonic < last_clock.monotonic
                    {
                        wd_revoker.revoke();
                        wd_invalidated.store(true, Ordering::Release);
                        if let Ok(mut guard) = wd_reason.lock() {
                            guard.get_or_insert(End::AuthorizationUnavailable);
                        }
                        break;
                    }
                    last_clock = now;

                    let cut_reason = if let Ok(mut lc) = wd_lifecycle.lock() {
                        match lc.current_deadline() {
                            Some((exp_unix, exp_mono))
                                if now.unix_seconds >= exp_unix || now.monotonic >= exp_mono =>
                            {
                                lc.stop();
                                Some(End::Expired)
                            }
                            Some((exp_unix, _))
                                if exp_unix.saturating_sub(now.unix_seconds)
                                    <= REFRESH_MARGIN_SECS =>
                            {
                                // Refresh fresh status proof before expiry without
                                // holding Store lock. Failure immediately cuts off traffic!
                                match PolicyStorage::open(&wd_history_dir) {
                                    Ok(history) => {
                                        lc.refresh(
                                            wd_lease.borrow(),
                                            &history,
                                            &mut authority,
                                            || Observation {
                                                scope: &wd_scope,
                                                clock: clock_now(),
                                            },
                                        );
                                        match lc.state() {
                                            PolicyState::Active(_) => None,
                                            PolicyState::Revoked => Some(End::Revoked),
                                            PolicyState::Expired => Some(End::Expired),
                                            PolicyState::StorageFault => {
                                                Some(End::HistoryUnavailable)
                                            }
                                            _ => Some(End::AuthorizationUnavailable),
                                        }
                                    }
                                    Err(_) => {
                                        lc.stop();
                                        Some(End::HistoryUnavailable)
                                    }
                                }
                            }
                            Some(_) => None,
                            None => Some(End::AuthorizationUnavailable),
                        }
                    } else {
                        Some(End::AuthorizationUnavailable)
                    };

                    if let Some(reason) = cut_reason {
                        // Lock-free immediate traffic cutoff BEFORE any Store interaction.
                        wd_revoker.revoke();
                        wd_invalidated.store(true, Ordering::Release);
                        if let Ok(mut guard) = wd_reason.lock() {
                            guard.get_or_insert(reason);
                        }
                        break;
                    }
                    thread::sleep(WATCHDOG_TICK);
                }
            })
            .map_err(|_| "processFailed")?;

        Ok(WindowsSessionOwner {
            target_id: self.target_id,
            target_fingerprint: self.target_fingerprint,
            generation: self.generation,
            enrolled: self.enrolled,
            client_auth_key: self.client_auth_key,
            history_dir: self.history_dir,
            lifecycle,
            frozen: Some(self.frozen),
            ssh_process: Some(self.ssh_process),
            relay: Some(self.relay),
            revoker,
            verified_endpoint: Some(self.verified_endpoint),
            bound_proxy_endpoint: self.bound_proxy_endpoint,
            bound_proxy_revision: self.bound_proxy_revision,
            bound_proxy_client_identity: self.bound_proxy_client_identity,
            supported_shells: self.supported_shells,
            terminal: RemoteTerminalSlot::new_unprepared(),
            transport_state: WindowsTransportState::Connected,
            invalidated,
            invalidated_reason,
            watchdog_stop,
            watchdog_thread: Some(watchdog_thread),
            last_shutdown: None,
        })
    }

    /// Cleanly tears down staged resources if commit is aborted before activation.
    pub(in crate::features::remote_bridge) fn abort(mut self, deadline: Instant) {
        self.relay.revoke();
        let _ = self.ssh_process.close_until(deadline);
        let _ = self.relay.close_until(deadline);
        let _ = self.frozen.retire_until(deadline);
    }
}

/// Single authoritative owner for an active Windows production bridge session
/// inside `remote_bridge::Store` (C09 + C10).
pub(in crate::features::remote_bridge) struct WindowsSessionOwner {
    target_id: String,
    target_fingerprint: String,
    generation: u64,
    enrolled: EnrolledHost,
    client_auth_key: Arc<Ed25519KeyPair>,
    history_dir: PathBuf,
    lifecycle: Arc<Mutex<OwnedPolicyLifecycle>>,
    frozen: Option<FrozenResources>,
    ssh_process: Option<OwnedProcess>,
    relay: Option<AuthenticatedRelay>,
    revoker: RelayRevoker,
    verified_endpoint: Option<VerifiedRemoteEndpoint>,
    bound_proxy_endpoint: ProxyEndpoint,
    bound_proxy_revision: u64,
    bound_proxy_client_identity: Option<String>,
    supported_shells: Vec<RemoteWindowsShell>,
    terminal: RemoteTerminalSlot,
    transport_state: WindowsTransportState,
    invalidated: Arc<AtomicBool>,
    invalidated_reason: Arc<Mutex<Option<End>>>,
    watchdog_stop: Arc<AtomicBool>,
    watchdog_thread: Option<JoinHandle<()>>,
    last_shutdown: Option<WindowsShutdownReport>,
}

impl WindowsSessionOwner {
    pub(in crate::features::remote_bridge) fn target_id(&self) -> &str {
        &self.target_id
    }

    pub(in crate::features::remote_bridge) fn generation(&self) -> u64 {
        self.generation
    }

    pub(in crate::features::remote_bridge) fn remote_port(&self) -> Option<u16> {
        self.verified_endpoint
            .as_ref()
            .map(VerifiedRemoteEndpoint::remote_port)
    }

    pub(in crate::features::remote_bridge) fn ingress_port(&self) -> Option<u16> {
        self.relay.as_ref().map(AuthenticatedRelay::port)
    }

    pub(in crate::features::remote_bridge) fn is_active(&self) -> bool {
        !self.invalidated.load(Ordering::Acquire)
            && !self.revoker.is_revoked()
            && self.transport_state == WindowsTransportState::Connected
            && self
                .ssh_process
                .as_ref()
                .is_some_and(|proc| matches!(proc.is_running(), Ok(true)))
            && self
                .relay
                .as_ref()
                .is_some_and(AuthenticatedRelay::is_running)
    }

    pub(in crate::features::remote_bridge) fn verified_endpoint(
        &self,
    ) -> Option<&VerifiedRemoteEndpoint> {
        self.is_active()
            .then_some(self.verified_endpoint.as_ref())
            .flatten()
    }

    pub(in crate::features::remote_bridge) fn invalidated_reason(&self) -> Option<End> {
        self.invalidated_reason.lock().ok().and_then(|guard| *guard)
    }

    pub(in crate::features::remote_bridge) fn set_relay_enabled(&self, enabled: bool) {
        if let Some(relay) = self.relay.as_ref() {
            relay.set_enabled(enabled && !self.invalidated.load(Ordering::Acquire));
        }
    }

    pub(in crate::features::remote_bridge) fn relay_gate_state(&self) -> RelayGateState {
        if self.invalidated.load(Ordering::Acquire) || self.revoker.is_revoked() {
            return RelayGateState::Revoked;
        }
        self.relay
            .as_ref()
            .map_or(RelayGateState::Revoked, AuthenticatedRelay::gate_state)
    }

    pub(in crate::features::remote_bridge) fn recheck_relay_cleanup_drained(&self) -> bool {
        if self.invalidated.load(Ordering::Acquire) || self.revoker.is_revoked() {
            return false;
        }
        self.relay
            .as_ref()
            .is_some_and(AuthenticatedRelay::recheck_cleanup_drained)
    }

    #[cfg(test)]
    pub(in crate::features::remote_bridge) fn hold_test_relay_connection(
        &self,
    ) -> crate::features::remote_bridge::authenticated_relay::TestConnectionGuard {
        self.relay
            .as_ref()
            .expect("active relay")
            .hold_test_connection()
    }

    pub(in crate::features::remote_bridge) fn current_route_generation(&self) -> u64 {
        self.relay
            .as_ref()
            .map_or(0, AuthenticatedRelay::route_generation)
    }

    /// Verifies that this Windows production session still holds an active,
    /// non-revoked, non-expired authorization lease and verified remote endpoint
    /// before permitting any upstream migration step (DR03 + DR10 + DR-T16).
    pub(in crate::features::remote_bridge) fn ensure_migration_authorized(
        &self,
    ) -> BridgeResult<()> {
        if !self.is_active() || self.verified_endpoint.is_none() {
            return Err(match self.invalidated_reason() {
                Some(End::Revoked) => "windowsForwardPolicyRevoked".into(),
                Some(End::Expired) => "windowsForwardPolicyExpired".into(),
                _ => "bridgeUnavailable".into(),
            });
        }
        let now = clock_now();
        let lc = self.lifecycle.lock().map_err(|_| "stateUnavailable")?;
        match lc.state() {
            PolicyState::Active(_) => match lc.current_deadline() {
                Some((exp_unix, exp_mono))
                    if now.unix_seconds < exp_unix && now.monotonic < exp_mono =>
                {
                    Ok(())
                }
                _ => Err("windowsForwardPolicyExpired".into()),
            },
            PolicyState::Revoked => Err("windowsForwardPolicyRevoked".into()),
            PolicyState::Expired => Err("windowsForwardPolicyExpired".into()),
            PolicyState::StorageFault => Err("windowsHistoryUnavailable".into()),
            _ => Err("windowsForwardPolicyDenied".into()),
        }
    }

    pub(in crate::features::remote_bridge) fn migration_handle(
        &self,
    ) -> BridgeResult<RouteMigrationHandle> {
        self.ensure_migration_authorized()?;
        self.relay
            .as_ref()
            .map(AuthenticatedRelay::migration_handle)
            .ok_or_else(|| "relayUnavailable".into())
    }

    pub(in crate::features::remote_bridge) fn commit_relay_migration(
        &mut self,
        expected_staged_generation: u64,
        next_upstream: ProxyEndpoint,
        proxy_identity: Option<String>,
        active_proxy_revision: u64,
    ) -> BridgeResult<RouteBinding> {
        self.ensure_migration_authorized()?;
        let relay = self.relay.as_ref().ok_or("relayUnavailable")?;
        let binding = relay.commit_route_migration(
            expected_staged_generation,
            next_upstream.clone(),
            proxy_identity.clone(),
            active_proxy_revision,
        )?;
        self.bound_proxy_endpoint = next_upstream;
        self.bound_proxy_revision = active_proxy_revision;
        self.bound_proxy_client_identity = proxy_identity;
        Ok(binding)
    }

    pub(in crate::features::remote_bridge) fn poll_health(&mut self) -> bool {
        if self.invalidated.load(Ordering::Acquire) {
            let reason = self
                .invalidated_reason
                .lock()
                .ok()
                .and_then(|guard| *guard)
                .unwrap_or(End::AuthorizationUnavailable);
            let _ = self.close(reason, Instant::now() + NORMAL_CLOSE_BUDGET);
            return false;
        }
        let ssh_alive = self
            .ssh_process
            .as_ref()
            .is_some_and(|proc| matches!(proc.is_running(), Ok(true)));
        let relay_alive = self
            .relay
            .as_ref()
            .is_some_and(AuthenticatedRelay::is_running);
        if !ssh_alive || !relay_alive {
            let _ = self.close(End::ProcessExited, Instant::now() + NORMAL_CLOSE_BUDGET);
            return false;
        }
        let _ = self.terminal.poll_running();
        true
    }

    pub(in crate::features::remote_bridge) fn view(&self) -> WindowsBridgeView {
        let approval_state = if matches!(self.transport_state, WindowsTransportState::Revoked) {
            WindowsApprovalState::Revoked
        } else if matches!(
            self.transport_state,
            WindowsTransportState::AuthorizationExpired
        ) {
            WindowsApprovalState::Expired
        } else {
            WindowsApprovalState::Approved
        };
        WindowsBridgeView {
            transport: self.transport_state,
            terminal: self.terminal.state(),
            // Windows AI production wiring belongs strictly to Work Package D.
            ai: WindowsAiState::Unavailable,
            approval_state: Some(approval_state),
            remote_port: self.remote_port(),
            supported_shells: Some(
                self.supported_shells
                    .iter()
                    .map(|shell| shell.as_str().to_owned())
                    .collect(),
            ),
            active_shell: self
                .terminal
                .active_shell()
                .map(|shell| shell.as_str().to_owned()),
        }
    }

    /// Launches a real remote managed shell over a dedicated SSH process bound
    /// to this active session's `VerifiedRemoteEndpoint` and target-side
    /// authority supervision (C07 + C08).
    pub(in crate::features::remote_bridge) fn launch_managed_terminal(
        &mut self,
        shell: RemoteWindowsShell,
        working_dir: Option<&str>,
    ) -> BridgeResult<String> {
        if !self.is_active() {
            return Err("bridgeUnavailable".into());
        }
        if !self.terminal.can_launch() {
            return Err("windowsManagedTerminalBusy".into());
        }
        let endpoint = self.verified_endpoint.clone().ok_or("bridgeUnavailable")?;
        let deadline_unix = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|lc| lc.current_deadline().map(|(unix, _)| unix))
            .ok_or("windowsForwardPolicyDenied")?;
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
        let nonce_hex = hex::encode(nonce);
        let remote_command = build_remote_shell_command(shell, &endpoint, working_dir, &nonce_hex)?;

        // Re-validate frozen profile before spawning the terminal SSH child.
        let config_path = self
            .frozen
            .as_mut()
            .ok_or("sshConfigUnsafe")?
            .checked_profile()
            .map_err(|_| "sshConfigUnsafe")?
            .config_path
            .clone();

        let mut authority = AuthorityClient::new_authenticated(
            self.enrolled.status_endpoint,
            self.enrolled.issuer.key,
            Arc::clone(&self.client_auth_key),
        );
        let supervision = authority.register_shell_supervision(
            &self.enrolled.review_scope(),
            self.generation,
            &nonce_hex,
            shell.as_str(),
            deadline_unix,
            None,
            Instant::now() + Duration::from_secs(5),
        )?;

        let argv = vec![
            "-F".to_owned(),
            config_path,
            "-tt".to_owned(),
            "-oClearAllForwardings=yes".to_owned(),
            "routespan-forward".to_owned(),
            remote_command,
        ];
        let mut process = OwnedProcess::spawn_system_ssh(&argv).map_err(|_| {
            let _ = authority.terminate_shell_supervision(
                &self.enrolled.review_scope(),
                self.generation,
                &nonce_hex,
                Instant::now() + Duration::from_secs(2),
            );
            "processFailed".to_owned()
        })?;
        if process.resume().is_err() {
            let _ = process.close_until(Instant::now() + Duration::from_secs(2));
            let _ = authority.terminate_shell_supervision(
                &self.enrolled.review_scope(),
                self.generation,
                &nonce_hex,
                Instant::now() + Duration::from_secs(2),
            );
            return Err("processFailed".into());
        }
        self.terminal
            .begin_attempt(shell, nonce_hex.clone(), supervision, process)?;
        Ok(nonce_hex)
    }

    pub(in crate::features::remote_bridge) fn close_managed_terminal(
        &mut self,
        deadline: Instant,
    ) -> bool {
        let mut authority = AuthorityClient::new_authenticated(
            self.enrolled.status_endpoint,
            self.enrolled.issuer.key,
            Arc::clone(&self.client_auth_key),
        );
        let (_, ok) = self.terminal.close(
            Some(&mut authority),
            &self.enrolled.review_scope(),
            self.generation,
            deadline,
        );
        ok
    }

    /// Executes the 6-step ordered shutdown within a single shared absolute
    /// deadline (5s normal / 3s coordinated app exit / 200ms fallback).
    pub(in crate::features::remote_bridge) fn close(
        &mut self,
        end: End,
        deadline: Instant,
    ) -> (WindowsShutdownReport, Option<AuthenticatedRelay>) {
        let deadline = if end == End::ApplicationExit {
            deadline.min(Instant::now() + COORDINATED_EXIT_BUDGET)
        } else {
            deadline
        };

        // Step 1: Invalidate session & stop watchdog; revoke policy lifecycle.
        self.transport_state = WindowsTransportState::Closing;
        self.invalidated.store(true, Ordering::Release);
        self.watchdog_stop.store(true, Ordering::Release);
        self.verified_endpoint = None;
        if let Ok(mut lc) = self.lifecycle.lock() {
            lc.stop();
        }

        // Step 2: Immediately revoke local relay gate & abort active connections.
        self.revoker.revoke();

        // Step 3: Stop remote managed terminal first (independent of network lane).
        let mut authority = AuthorityClient::new_authenticated(
            self.enrolled.status_endpoint,
            self.enrolled.issuer.key,
            Arc::clone(&self.client_auth_key),
        );
        let (terminal_close, terminal_ok) = self.terminal.close(
            Some(&mut authority),
            &self.enrolled.review_scope(),
            self.generation,
            deadline,
        );

        // Step 4: Stop owned SSH forward process & wait for Job empty, then close relay.
        let transport_close = self
            .ssh_process
            .take()
            .map(|mut process| process.close_until(deadline));
        let mut leftover_relay = None;
        let relay_close = self.relay.take().map(|mut relay| {
            let report = relay.close_until(deadline);
            if !report.complete() {
                leftover_relay = Some(relay);
            }
            report
        });

        // Join watchdog cleanly within remaining budget (or fallback 200ms).
        if let Some(handle) = self.watchdog_thread.take() {
            let wd_deadline = deadline.max(Instant::now() + EXIT_FALLBACK_BUDGET);
            while !handle.is_finished() && Instant::now() < wd_deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }

        // Step 5: Retire FrozenResources by verified file ID/handle ONLY after process drained.
        let process_drained = transport_close
            .is_none_or(|report| report.process_exited && report.job_empty)
            && terminal_close.is_none_or(|report| report.process_exited && report.job_empty);
        let pending_cleanup: Vec<PendingCleanup> = match self.frozen.take() {
            Some(files) if process_drained => files.retire_until(deadline).0,
            Some(files) => files.retire_unclosed(std::io::ErrorKind::TimedOut),
            None => Vec::new(),
        };
        let pending_files: Vec<String> = pending_cleanup
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();

        // Step 6: Project honest final state (never claim clean disconnect if incomplete!).
        let timed_out = transport_close.is_some_and(|r| r.timed_out)
            || terminal_close.is_some_and(|r| r.timed_out)
            || pending_cleanup
                .iter()
                .any(|p| p.error.kind() == std::io::ErrorKind::TimedOut);
        let all_clean = process_drained
            && terminal_ok
            && pending_files.is_empty()
            && leftover_relay.is_none()
            && !timed_out;
        let completion = if all_clean {
            Completion::Complete
        } else if timed_out {
            Completion::TimedOut
        } else {
            Completion::Partial
        };

        self.transport_state = if !all_clean {
            WindowsTransportState::CleanupIncomplete
        } else {
            match end {
                End::Revoked => WindowsTransportState::Revoked,
                End::Expired => WindowsTransportState::AuthorizationExpired,
                End::Cancelled | End::ApplicationExit => WindowsTransportState::Disconnected,
                _ => WindowsTransportState::ClosedAbnormally,
            }
        };

        let report = WindowsShutdownReport {
            end,
            completion,
            transport_close,
            terminal_close,
            relay_close,
            pending_files,
            remote_terminal_incomplete: !terminal_ok || self.terminal.remote_cleanup_incomplete(),
        };
        self.last_shutdown = Some(report.clone());
        (report, leftover_relay)
    }
}

impl Drop for WindowsSessionOwner {
    fn drop(&mut self) {
        if self.ssh_process.is_some()
            || self.relay.is_some()
            || self.frozen.is_some()
            || self.watchdog_thread.is_some()
        {
            let _ = self.close(End::Cancelled, Instant::now() + NORMAL_CLOSE_BUDGET);
        }
    }
}

/// Inspects whether a confirmed Windows target has an owner-approved enrollment
/// in the protected local data directory (used for UI readiness projection).
pub(in crate::features::remote_bridge) fn inspect_target_windows_view(
    target_id: &str,
) -> WindowsBridgeView {
    let approval = (|| -> Option<EnrollmentLookup> {
        let store = EnrollmentStore::open_production().ok()?;
        let (bound, _effective) = BoundTarget::capture_with_effective(target_id, None).ok()?;
        let (host, account, port) = bound.endpoint_identity();
        Some(store.inspect_endpoint_approval(host, account, port, unix_now()))
    })()
    .unwrap_or(EnrollmentLookup::Unreviewed);

    let (transport, terminal, approval_state) = match approval {
        EnrollmentLookup::Approved => (
            WindowsTransportState::NotPrepared,
            WindowsTerminalState::Unprepared,
            WindowsApprovalState::Approved,
        ),
        EnrollmentLookup::Expired => (
            WindowsTransportState::AuthorizationExpired,
            WindowsTerminalState::Unavailable,
            WindowsApprovalState::Expired,
        ),
        EnrollmentLookup::Unreviewed => (
            WindowsTransportState::Unavailable,
            WindowsTerminalState::Unavailable,
            WindowsApprovalState::Unreviewed,
        ),
    };
    WindowsBridgeView {
        transport,
        terminal,
        ai: WindowsAiState::Unavailable,
        approval_state: Some(approval_state),
        remote_port: None,
        supported_shells: None,
        active_shell: None,
    }
}

/// Production Windows network bridge establishment entry point.
/// Runs completely outside `Store` lock using the real protected data root and
/// real Windows system OpenSSH binary.
pub(in crate::features::remote_bridge) fn establish_windows_network_bridge(
    target_id: &str,
    generation: u64,
    remote_port: u16,
    expected_proxy_revision: u64,
    platform: &WindowsTargetProbe,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<StagedWindowsSession> {
    let root = production_data_root()?;
    let (bound, effective) = BoundTarget::capture_with_effective(target_id, cancelled)?;
    let proxy_ctx = active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
    establish_windows_network_bridge_at(
        &root,
        &bound,
        &effective,
        generation,
        remote_port,
        expected_proxy_revision,
        &proxy_ctx,
        platform,
        cancelled,
        spawn_real_windows_ssh_forward,
    )
}

/// Full production admission & transport pipeline with injectable protected
/// root and SSH launcher so isolated tests can exercise the real enrollment
/// store, authority server, DPAPI policy storage, NTFS frozen resources,
/// verification-gated relay, listener/receipt proofs, and hard-deadline
/// watchdog without touching real remote hosts or user `%LOCALAPPDATA%`.
#[allow(clippy::too_many_arguments)]
pub(super) fn establish_windows_network_bridge_at<FSpawn>(
    data_root: &Path,
    bound: &BoundTarget,
    effective_ssh_config: &str,
    generation: u64,
    remote_port: u16,
    expected_proxy_revision: u64,
    proxy_context: &active::ActiveProxyContext,
    platform: &WindowsTargetProbe,
    cancelled: Option<&AtomicBool>,
    spawn_ssh: FSpawn,
) -> BridgeResult<StagedWindowsSession>
where
    FSpawn: FnOnce(&[String; 7], Instant, Option<&AtomicBool>) -> BridgeResult<SpawnedSshTunnel>,
{
    if ssh::is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    let WindowsTargetProbe::Confirmed { shell } = platform else {
        return Err("remoteUnsupported".into());
    };
    if proxy_context.revision != expected_proxy_revision || !proxy_context.available {
        return Err("activeChanged".into());
    }
    let candidate = proxy_context
        .available_candidate()
        .ok_or("proxyUnavailable")?;
    let upstream = proxy_plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
        .map_err(|_| "proxyUnavailable")?;
    let bound_proxy_client_identity = candidate
        .client_identity
        .clone()
        .filter(|id| !id.is_empty());

    let (host, account, ssh_port) = bound.endpoint_identity();
    let now_sample = clock_now();

    // 1. Load & verify out-of-band owner enrollment (REVIEWED_TEST_HOSTS stays empty).
    let store = EnrollmentStore::open_at(data_root.to_path_buf());
    let enrolled = store
        .find_for_endpoint(host, account, ssh_port, now_sample.unix_seconds)?
        .ok_or("windowsBridgeAwaitingAuthorization")?;
    enrolled.check_port(remote_port)?;
    enrolled.check_active_window(now_sample.unix_seconds)?;

    // 2. Verify host trust equivalence & local publickey IdentityFile boundary.
    verify_host_trust_equivalence(
        effective_ssh_config,
        &enrolled.host,
        enrolled.ssh_port,
        &enrolled.host_public_blob,
        enrolled.host_key_sha256,
    )?;
    let identity_file = verify_production_identity_file(bound)?;

    // 3. Open or initialize DPAPI + NTFS anti-rollback PolicyStorage in protected root.
    let history_dir = production_history_dir(data_root);
    let (history, enrollment_mode) = if history_dir.exists() {
        let storage = PolicyStorage::open(&history_dir).map_err(|_| "windowsHistoryUnavailable")?;
        let mode = match storage.read(&enrolled.history_key()) {
            Ok(Some(_)) => Enrollment::Existing,
            Ok(None) => Enrollment::IndependentlyApproved,
            Err(_) => return Err("windowsHistoryUnavailable".into()),
        };
        (storage, mode)
    } else {
        let storage =
            PolicyStorage::initialize(&history_dir).map_err(|_| "windowsHistoryUnavailable")?;
        (storage, Enrollment::IndependentlyApproved)
    };

    // 4. Load verified client request-signing key & request fresh signed Lease
    //    and challenge-bound Status from independent AuthorityClient (C-F03).
    let client_auth_key = load_verified_client_auth_key(data_root, &enrolled.client_public_key)?;
    let scope = LeaseScope {
        review: enrolled.review_scope(),
        host: enrolled.host.clone(),
        account: enrolled.account.clone(),
        ssh_port: enrolled.ssh_port,
        host_key_sha256: enrolled.host_key_sha256,
        config_fingerprint: bound.config_fingerprint().to_owned(),
        generation,
        remote_port,
    };
    let mut authority = AuthorityClient::new_authenticated(
        enrolled.status_endpoint,
        enrolled.issuer.key,
        Arc::clone(&client_auth_key),
    );
    let lease = authority.request_lease(&scope, 300, Instant::now() + Duration::from_secs(10))?;

    let mut lifecycle = OwnedPolicyLifecycle::new(
        enrolled.issuer,
        scope.clone(),
        enrolled.expires_at,
        enrollment_mode,
    );
    lifecycle.refresh(lease.borrow(), &history, &mut authority, || Observation {
        scope: &scope,
        clock: clock_now(),
    });
    let (verified_policy, checked_clock) = match lifecycle.check_current(&history, || Observation {
        scope: &scope,
        clock: clock_now(),
    }) {
        Some((policy, sample)) => (policy.clone(), sample),
        None => {
            return Err(match lifecycle.state() {
                PolicyState::Revoked => "windowsForwardPolicyRevoked",
                PolicyState::Expired => "windowsForwardPolicyExpired",
                PolicyState::StorageFault => "windowsHistoryUnavailable",
                _ => "windowsForwardPolicyDenied",
            }
            .into());
        }
    };

    // 5. Start verification-gated local relay (ZERO upstream traffic until unlocked!).
    let expected_receipt_len = super::safety::FRAME_PREFIX.len() + 8 + 2 + 2 + 16;
    let mut relay = AuthenticatedRelay::start_verification_gated(
        upstream.clone(),
        upstream.protocol,
        expected_receipt_len,
    )?;
    let ingress_port = relay.port();
    let ingress_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ingress_port);
    if ingress_addr.port() < 1024
        || (upstream.host == "127.0.0.1" && upstream.port == ingress_addr.port())
    {
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        return Err("unsafeBinding".into());
    }

    // 6. Materialize FrozenResources inside protected NTFS session directory.
    let mut session_nonce = [0u8; 8];
    getrandom::fill(&mut session_nonce).map_err(|_| "stateUnavailable")?;
    let frozen_parent = production_frozen_root(data_root);
    let _ = std::fs::create_dir_all(&frozen_parent);
    let frozen_dir = frozen_parent.join(format!("s-{}", hex::encode(session_nonce)));
    let profile: FrozenProfile =
        build_production_frozen_profile(&enrolled, &frozen_dir, &identity_file)?;
    let mut frozen = FrozenResources::create(&frozen_dir, profile).map_err(|_| {
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        "sshConfigUnsafe".to_owned()
    })?;

    let forward_spec = [
        "-R".to_owned(),
        ssh::reverse_forward_spec(remote_port, "127.0.0.1", ingress_port),
    ];
    let prepared = PreparedForward::from_owned_checked(
        scope.clone(),
        upstream.clone(),
        proxy_context.revision,
        ingress_port,
        &forward_spec,
        frozen
            .checked_profile()
            .map_err(|_| "sshConfigUnsafe")?
            .clone(),
        verified_policy,
    );
    let launch_args = prepared.args.clone();

    // 7. Spawn real system OpenSSH (or injected fixture launcher) & verify actual handshake identity!
    let spawned = match spawn_ssh(
        &launch_args,
        verified_policy_deadline(&lifecycle),
        cancelled,
    ) {
        Ok(spawned) => spawned,
        Err(code) => {
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
            return Err(code);
        }
    };
    let mut ssh_process = spawned.process;
    let pid = ssh_process.pid().unwrap_or(0);
    let handshake_expiry = verified_policy_deadline(&lifecycle);

    let verified_host = match verify_and_issue_host_identity(
        bound,
        &enrolled,
        effective_ssh_config,
        &mut frozen,
        &spawned.handshake_stderr,
        generation,
        HandshakePurpose::Forward,
        pid,
        handshake_expiry,
    ) {
        Ok(identity) => identity,
        Err(code) => {
            let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
            return Err(code);
        }
    };
    // Assert host identity binds exact target, generation, and Forward purpose.
    if let Err(code) = verified_host.key_for_purpose(bound, generation, HandshakePurpose::Forward) {
        let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
        return Err(code);
    }

    // 8. Run safety::Verification state machine: signed IPv4+IPv6 ListenerReport + real forwarded receipt!
    let checked_profile = frozen
        .checked_profile()
        .map_err(|_| "sshConfigUnsafe")?
        .clone();
    let mut verification = match Verification::new(
        prepared,
        checked_profile.files(),
        &launch_args,
        (),
        checked_clock,
    ) {
        Ok(v) => v,
        Err(code) => {
            let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
            return Err(code);
        }
    };

    let listener_nonce = verification.listener_nonce_hex();
    let listener_bytes = match authority.query_listener_audit(
        &enrolled.review_scope(),
        &listener_nonce,
        generation,
        remote_port,
        Instant::now() + Duration::from_secs(5),
    ) {
        Ok(bytes) => bytes,
        Err(code) => {
            verification.cancel();
            let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
            return Err(code);
        }
    };
    if let Err(code) = verification.listener_report(&listener_bytes, clock_now()) {
        let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
        return Err(code);
    }

    // Trigger remote receipt over the ACTUAL forwarded port and receive it on the gated ingress!
    let expected_receipt = verification.expected_receipt();
    if let Err(code) = authority.send_forward_receipt(
        &enrolled.review_scope(),
        generation,
        remote_port,
        &expected_receipt,
        Instant::now() + Duration::from_secs(5),
    ) {
        verification.cancel();
        let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
        return Err(code);
    }
    let (received_bytes, eof) =
        match relay.recv_verification_receipt(Instant::now() + Duration::from_secs(5), cancelled) {
            Ok(pair) => pair,
            Err(code) => {
                verification.cancel();
                let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
                let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
                let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
                return Err(code);
            }
        };
    if let Err(code) = verification.receipt(&received_bytes, eof, clock_now()) {
        let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
        return Err(code);
    }

    // 9. Final verification finish: re-verify frozen files, policy history, and launch args.
    let (final_policy, final_clock) = match lifecycle.check_current(&history, || Observation {
        scope: &scope,
        clock: clock_now(),
    }) {
        Some((p, c)) => (p.clone(), c),
        None => {
            verification.cancel();
            let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
            return Err("windowsForwardPolicyDenied".into());
        }
    };
    let final_profile = frozen
        .checked_profile()
        .map_err(|_| "sshConfigUnsafe")?
        .clone();
    let final_prepared = PreparedForward::from_owned_checked(
        scope,
        upstream.clone(),
        proxy_context.revision,
        ingress_port,
        &forward_spec,
        final_profile.clone(),
        final_policy,
    );
    if let Err(code) = verification.finish(
        &final_prepared,
        final_profile.files(),
        &launch_args,
        final_clock,
    ) {
        let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
        return Err(code);
    }

    let verified_endpoint =
        VerifiedRemoteEndpoint::issue(generation, remote_port, upstream.protocol)?;
    let supported_shells = vec![
        RemoteWindowsShell::from_detected(*shell),
        RemoteWindowsShell::Cmd,
        RemoteWindowsShell::WindowsPowerShell51,
    ]
    .into_iter()
    .fold(Vec::new(), |mut acc, item| {
        if !acc.contains(&item) {
            acc.push(item);
        }
        acc
    });

    Ok(StagedWindowsSession {
        target_id: bound.public_target().id.clone(),
        target_fingerprint: bound.config_fingerprint().to_owned(),
        generation,
        enrolled,
        client_auth_key,
        history_dir,
        lifecycle,
        lease,
        frozen,
        ssh_process,
        relay,
        verified_endpoint,
        bound_proxy_endpoint: upstream,
        bound_proxy_revision: proxy_context.revision,
        bound_proxy_client_identity,
        supported_shells,
    })
}

fn verified_policy_deadline(lifecycle: &OwnedPolicyLifecycle) -> Instant {
    lifecycle
        .current_deadline()
        .map(|(_, mono)| mono)
        .unwrap_or_else(Instant::now)
}
