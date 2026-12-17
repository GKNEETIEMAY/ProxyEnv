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
    deadline::{clock_now, WindowsDeadlineController},
    handshake::{
        build_production_frozen_profile, verify_and_issue_host_identity,
        verify_host_trust_equivalence, verify_production_identity_file,
    },
    remote_terminal::{
        RemoteTerminalSlot, RemoteWindowsShell, VerifiedRemoteEndpoint,
        WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE,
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
            LeaseScope, MAX_LEASE_SECONDS,
        },
        policy_storage::PolicyStorage,
        runtime::local::{Completion, End, COORDINATED_EXIT_BUDGET},
        PreparedForward, Verification,
    },
};
use crate::features::{
    proxy::{active, plan as proxy_plan, ProxyEndpoint, ProxyProtocol},
    remote_bridge::{
        authenticated_relay::{
            AiRouteMetadata, AuthenticatedRelay, RelayClose, RelayGateState, RelayRevoker,
            RouteBinding, RouteMigrationHandle,
        },
        route_state::AuthorizationCutoff,
        ssh::{self, BoundTarget, HandshakePurpose},
        target_os::{
            windows::WindowsTargetProbe, WindowsAiState, WindowsApprovalState, WindowsBridgeView,
            WindowsTerminalState, WindowsTransportState,
        },
        tool_adapter::VerifiedRemoteAiEndpoint,
        BridgeResult,
    },
};
use ring::signature::Ed25519KeyPair;
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

pub(in crate::features::remote_bridge) const NORMAL_CLOSE_BUDGET: Duration =
    Duration::from_millis(PROCESS_WAIT_MS as u64);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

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
            reader_done.store(true, std::sync::atomic::Ordering::Release);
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

/// Unverified candidate AI remote port & local CC Switch upstream input
/// passed to the Windows production bridge planner (DF-E R01 / F31 / F32).
/// `VerifiedRemoteAiEndpoint` is ONLY produced after full SSH forward,
/// listener audit, and end-to-end receipt verification succeed.
#[derive(Clone, Debug)]
pub(in crate::features::remote_bridge) struct WindowsAiPlanInput {
    pub remote_ai_port: u16,
    pub local_cc_upstream: ProxyEndpoint,
    pub metadata: AiRouteMetadata,
}

/// Authorized capability plan for establishing a Windows production bridge
/// (`NetworkOnly`, `AiOnly` without requiring a general proxy, or `Both`).
#[derive(Clone, Debug)]
pub(in crate::features::remote_bridge) enum WindowsCapabilityPlan {
    NetworkOnly {
        remote_proxy_port: u16,
        expected_proxy_revision: u64,
    },
    AiOnly {
        ai: WindowsAiPlanInput,
    },
    Both {
        remote_proxy_port: u16,
        expected_proxy_revision: u64,
        ai: WindowsAiPlanInput,
    },
}

pub(in crate::features::remote_bridge) struct StagedAiLane {
    frozen: FrozenResources,
    ssh_process: OwnedProcess,
    relay: AuthenticatedRelay,
    verified_remote: VerifiedRemoteAiEndpoint,
    install_identity: Option<String>,
}

impl StagedAiLane {
    pub(in crate::features::remote_bridge) fn remote_port(&self) -> u16 {
        self.verified_remote.remote_port()
    }

    pub(in crate::features::remote_bridge) fn abort(mut self, deadline: Instant) {
        self.relay.revoke();
        let _ = self.ssh_process.close_until(deadline);
        let _ = self.relay.close_until(deadline);
        let _ = self.frozen.retire_until(deadline);
    }
}

pub(in crate::features::remote_bridge) struct StagedNetworkLane {
    frozen: FrozenResources,
    ssh_process: OwnedProcess,
    relay: AuthenticatedRelay,
    verified_endpoint: VerifiedRemoteEndpoint,
    bound_proxy_endpoint: ProxyEndpoint,
    bound_proxy_revision: u64,
    bound_proxy_client_identity: Option<String>,
}

impl StagedNetworkLane {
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

    pub(in crate::features::remote_bridge) fn abort(mut self, deadline: Instant) {
        self.relay.revoke();
        let _ = self.ssh_process.close_until(deadline);
        let _ = self.relay.close_until(deadline);
        let _ = self.frozen.retire_until(deadline);
    }
}

/// Snapshot captured under a short `Store` lock so a newly enabled Windows
/// Network or AI lane can be staged and verified (SSH `-R` + signed IPv4/IPv6
/// listener audit + forwarded receipt) completely OUTSIDE `Store` lock
/// (DF-CLOSE-06 / R-11).
pub(in crate::features::remote_bridge) struct WindowsLaneAttachContext {
    target_id: String,
    target_fingerprint: String,
    generation: u64,
    enrolled: EnrolledHost,
    client_auth_key: Arc<Ed25519KeyPair>,
    history_dir: PathBuf,
    existing_network_port: Option<u16>,
    existing_ai_port: Option<u16>,
}

impl WindowsLaneAttachContext {
    pub(in crate::features::remote_bridge) fn generation(&self) -> u64 {
        self.generation
    }

    pub(in crate::features::remote_bridge) fn target_fingerprint(&self) -> &str {
        &self.target_fingerprint
    }

    pub(in crate::features::remote_bridge) fn allows_ai(&self) -> bool {
        self.enrolled.allows_ai()
    }

    pub(in crate::features::remote_bridge) fn choose_available_port(
        &self,
        preferred: Option<u16>,
        avoid: Option<u16>,
    ) -> BridgeResult<u16> {
        if let Some(p) = preferred {
            if Some(p) != avoid && self.enrolled.check_port(p).is_ok() {
                return Ok(p);
            }
        }
        for port in self.enrolled.remote_port_min..=self.enrolled.remote_port_max {
            if Some(port) != avoid && self.enrolled.check_port(port).is_ok() {
                return Ok(port);
            }
        }
        Err("portInUse".into())
    }
}

/// Detached single Windows lane (SSH forward process + relay + frozen files)
/// extracted under `Store` lock so blocking shutdown/cleanup runs completely
/// OUTSIDE `Store` lock while the sibling lane keeps serving (DF-CLOSE-06 / R-11).
pub(in crate::features::remote_bridge) struct DetachedWindowsLane {
    frozen: Option<FrozenResources>,
    ssh_process: Option<OwnedProcess>,
    relay: Option<AuthenticatedRelay>,
}

impl DetachedWindowsLane {
    pub(in crate::features::remote_bridge) fn close_until(
        mut self,
        deadline: Instant,
    ) -> (bool, Option<AuthenticatedRelay>) {
        if let Some(relay) = self.relay.as_ref() {
            relay.revoke();
        }
        let proc_ok = self
            .ssh_process
            .take()
            .map(|mut proc| {
                let report = proc.close_until(deadline);
                report.process_exited && report.job_empty
            })
            .unwrap_or(true);
        let mut leftover_relay = None;
        let relay_ok = self
            .relay
            .take()
            .map(|mut relay| {
                let report = relay.close_until(deadline);
                let complete = report.complete();
                if !complete {
                    leftover_relay = Some(relay);
                }
                complete
            })
            .unwrap_or(true);
        let files_ok = match self.frozen.take() {
            Some(frozen) if proc_ok => frozen.retire_until(deadline).0.is_empty(),
            Some(frozen) => {
                let _ = frozen.retire_unclosed(std::io::ErrorKind::TimedOut);
                false
            }
            None => true,
        };
        (proc_ok && relay_ok && files_ok, leftover_relay)
    }
}

impl Drop for DetachedWindowsLane {
    fn drop(&mut self) {
        if self.relay.is_some() || self.ssh_process.is_some() || self.frozen.is_some() {
            let taken = DetachedWindowsLane {
                frozen: self.frozen.take(),
                ssh_process: self.ssh_process.take(),
                relay: self.relay.take(),
            };
            let _ = taken.close_until(Instant::now() + NORMAL_CLOSE_BUDGET);
        }
    }
}

/// Staged, verified Windows session built completely outside `Store` lock.
/// Upstream proxy & AI traffic stay strictly blocked until `activate()`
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
    frozen: Option<FrozenResources>,
    ssh_process: Option<OwnedProcess>,
    relay: Option<AuthenticatedRelay>,
    verified_endpoint: Option<VerifiedRemoteEndpoint>,
    bound_proxy_endpoint: Option<ProxyEndpoint>,
    bound_proxy_revision: Option<u64>,
    bound_proxy_client_identity: Option<String>,
    staged_ai: Option<StagedAiLane>,
    supported_shells: Vec<RemoteWindowsShell>,
}

impl StagedWindowsSession {
    pub(in crate::features::remote_bridge) fn target_fingerprint(&self) -> &str {
        &self.target_fingerprint
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn remote_port(&self) -> Option<u16> {
        self.verified_endpoint
            .as_ref()
            .map(VerifiedRemoteEndpoint::remote_port)
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn ai_remote_port(&self) -> Option<u16> {
        self.staged_ai
            .as_ref()
            .map(|lane| lane.verified_remote.remote_port())
    }

    pub(in crate::features::remote_bridge) fn bound_proxy_endpoint(
        &self,
    ) -> Option<&ProxyEndpoint> {
        self.bound_proxy_endpoint.as_ref()
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn bound_proxy_revision(&self) -> Option<u64> {
        self.bound_proxy_revision
    }

    pub(in crate::features::remote_bridge) fn bound_proxy_client_identity(&self) -> Option<&str> {
        self.bound_proxy_client_identity.as_deref()
    }

    /// Attaches the shared lock-free `AuthorizationCutoff` to whichever verified
    /// lane(s) were staged, unlocks their verification gates, and starts the
    /// decoupled hard-deadline enforcer + status refresh controller (C-F08 / DF-E).
    pub(in crate::features::remote_bridge) fn activate(
        mut self,
    ) -> BridgeResult<WindowsSessionOwner> {
        let now = clock_now();
        let (initial_exp_unix, initial_exp_mono) = self
            .lifecycle
            .current_deadline()
            .ok_or("windowsForwardPolicyDenied")?;
        if now.unix_seconds >= initial_exp_unix || now.monotonic >= initial_exp_mono {
            return Err("windowsForwardPolicyExpired".into());
        }
        let max_unix_cap = self
            .enrolled
            .expires_at
            .min(now.unix_seconds.saturating_add(MAX_LEASE_SECONDS));
        let max_mono_cap = now.monotonic
            + Duration::from_secs(max_unix_cap.saturating_sub(now.unix_seconds).max(1));
        let cutoff = Arc::new(AuthorizationCutoff::new(
            now.unix_seconds,
            now.monotonic,
            initial_exp_unix,
            initial_exp_mono,
            max_unix_cap,
            max_mono_cap,
        ));

        // DF-CLOSE-06 / R-11: ALWAYS attach the shared session AuthorizationCutoff
        // in observer mode on every lane so dynamically transitioning
        // Network-only -> Both -> AI-only (or AI-only -> Both -> Network-only)
        // and stopping one lane NEVER revokes the shared cutoff or kills the
        // sibling lane! Parent close() and WindowsDeadlineController revoke the
        // shared cutoff + every registered lane RelayRevoker directly.
        if let Some(relay) = self.relay.as_ref() {
            relay.attach_observed_authorization_cutoff(Arc::clone(&cutoff))?;
            relay.unlock_verified_general_proxy()?;
        }
        let ai_lane = if let Some(staged_ai) = self.staged_ai.take() {
            staged_ai
                .relay
                .attach_observed_authorization_cutoff(Arc::clone(&cutoff))?;
            staged_ai.relay.unlock_verified_general_proxy()?;
            Some(WindowsAiLane {
                relay: staged_ai.relay,
                ssh_process: Some(staged_ai.ssh_process),
                frozen: Some(staged_ai.frozen),
                remote_endpoint: staged_ai.verified_remote,
                install_identity: staged_ai.install_identity,
                state: WindowsAiState::Prepared,
            })
        } else {
            None
        };

        let revoker = self
            .relay
            .as_ref()
            .map(AuthenticatedRelay::revocation_handle)
            .or_else(|| ai_lane.as_ref().map(|lane| lane.relay.revocation_handle()))
            .ok_or("noCapability")?;
        let secondary_revoker = if self.relay.is_some() {
            ai_lane.as_ref().map(|lane| lane.relay.revocation_handle())
        } else {
            None
        };

        let primary_remote_port = self
            .verified_endpoint
            .as_ref()
            .map(VerifiedRemoteEndpoint::remote_port)
            .or_else(|| ai_lane.as_ref().map(WindowsAiLane::remote_port))
            .ok_or("noCapability")?;

        let lifecycle = Arc::new(Mutex::new(self.lifecycle));
        let wd_scope = LeaseScope {
            review: self.enrolled.review_scope(),
            host: self.enrolled.host.clone(),
            account: self.enrolled.account.clone(),
            ssh_port: self.enrolled.ssh_port,
            host_key_sha256: self.enrolled.host_key_sha256,
            config_fingerprint: self.target_fingerprint.clone(),
            generation: self.generation,
            remote_port: primary_remote_port,
        };
        let deadline_controller = WindowsDeadlineController::start(
            Arc::clone(&cutoff),
            revoker.clone(),
            Arc::clone(&lifecycle),
            self.lease,
            wd_scope,
            self.history_dir.clone(),
            self.enrolled.status_endpoint,
            self.enrolled.issuer.key,
        )?;
        if let Some(extra) = secondary_revoker {
            deadline_controller.register_revoker(extra);
        }

        Ok(WindowsSessionOwner {
            target_id: self.target_id,
            target_fingerprint: self.target_fingerprint,
            generation: self.generation,
            enrolled: self.enrolled,
            client_auth_key: self.client_auth_key,
            history_dir: self.history_dir,
            lifecycle,
            cutoff,
            frozen: self.frozen,
            ssh_process: self.ssh_process,
            relay: self.relay,
            revoker,
            verified_endpoint: self.verified_endpoint,
            bound_proxy_endpoint: self.bound_proxy_endpoint.unwrap_or(ProxyEndpoint {
                host: "127.0.0.1".to_owned(),
                port: 0,
                protocol: ProxyProtocol::Unknown,
            }),
            bound_proxy_revision: self.bound_proxy_revision.unwrap_or(0),
            bound_proxy_client_identity: self.bound_proxy_client_identity,
            supported_shells: self.supported_shells,
            terminal: RemoteTerminalSlot::new_unavailable(),
            ai_lane,
            idle_without_lanes: false,
            transport_state: WindowsTransportState::Connected,
            deadline_controller,
            last_shutdown: None,
        })
    }

    /// Cleanly tears down staged resources if commit is aborted before activation.
    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn abort(mut self, deadline: Instant) {
        if let Some(mut relay) = self.relay.take() {
            relay.revoke();
            let _ = relay.close_until(deadline);
        }
        if let Some(mut proc) = self.ssh_process.take() {
            let _ = proc.close_until(deadline);
        }
        if let Some(frozen) = self.frozen.take() {
            let _ = frozen.retire_until(deadline);
        }
        if let Some(mut ai) = self.staged_ai.take() {
            ai.relay.revoke();
            let _ = ai.ssh_process.close_until(deadline);
            let _ = ai.relay.close_until(deadline);
            let _ = ai.frozen.retire_until(deadline);
        }
    }
}

/// Independent Windows AI lane owned directly inside `WindowsSessionOwner`
/// (D-F07 + D-F09 + DF-E): owns its own verified SSH forward, frozen files,
/// and `AuthenticatedRelay` (`RelayMode::AiHttp`), observes the shared
/// lock-free `AuthorizationCutoff`, keeps `VerifiedRemoteAiEndpoint` isolated
/// from local relay ports, and hot-plugs independently of the network lane.
pub(in crate::features::remote_bridge) struct WindowsAiLane {
    relay: AuthenticatedRelay,
    ssh_process: Option<OwnedProcess>,
    frozen: Option<FrozenResources>,
    remote_endpoint: VerifiedRemoteAiEndpoint,
    install_identity: Option<String>,
    state: WindowsAiState,
}

impl WindowsAiLane {
    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn local_ingress_port(&self) -> u16 {
        self.relay.port()
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn remote_port(&self) -> u16 {
        self.remote_endpoint.remote_port()
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn token(&self) -> zeroize::Zeroizing<String> {
        self.relay.token()
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn route_generation(&self) -> u64 {
        self.relay.route_generation()
    }
}

/// Single authoritative owner for an active Windows production bridge session
/// inside `remote_bridge::Store` (C09 + C10 + D-F07 + D-F09).
pub(in crate::features::remote_bridge) struct WindowsSessionOwner {
    target_id: String,
    target_fingerprint: String,
    generation: u64,
    enrolled: EnrolledHost,
    client_auth_key: Arc<Ed25519KeyPair>,
    history_dir: PathBuf,
    lifecycle: Arc<Mutex<OwnedPolicyLifecycle>>,
    cutoff: Arc<AuthorizationCutoff>,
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
    ai_lane: Option<WindowsAiLane>,
    idle_without_lanes: bool,
    transport_state: WindowsTransportState,
    deadline_controller: WindowsDeadlineController,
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

    pub(in crate::features::remote_bridge) fn has_network_lane(&self) -> bool {
        self.ssh_process
            .as_ref()
            .is_some_and(|proc| matches!(proc.is_running(), Ok(true)))
            && self
                .relay
                .as_ref()
                .is_some_and(AuthenticatedRelay::is_running)
    }

    pub(in crate::features::remote_bridge) fn has_ai_lane(&self) -> bool {
        self.ai_lane.as_ref().is_some_and(|lane| {
            lane.relay.is_running()
                && lane
                    .ssh_process
                    .as_ref()
                    .is_none_or(|proc| matches!(proc.is_running(), Ok(true)))
        })
    }

    pub(in crate::features::remote_bridge) fn is_active(&self) -> bool {
        self.deadline_controller.is_allowed_now()
            && !self.cutoff.is_revoked()
            && self.transport_state == WindowsTransportState::Connected
            && (self.has_network_lane()
                || self.has_ai_lane()
                || (self.idle_without_lanes && self.relay.is_none() && self.ai_lane.is_none()))
    }

    pub(in crate::features::remote_bridge) fn verified_endpoint(
        &self,
    ) -> Option<&VerifiedRemoteEndpoint> {
        self.is_active()
            .then_some(self.verified_endpoint.as_ref())
            .flatten()
    }

    pub(in crate::features::remote_bridge) fn invalidated_reason(&self) -> Option<End> {
        self.deadline_controller.invalidated_reason()
    }

    pub(in crate::features::remote_bridge) fn set_relay_enabled(&self, enabled: bool) {
        if let Some(relay) = self.relay.as_ref() {
            relay.set_enabled(enabled && self.deadline_controller.is_allowed_now());
        }
    }

    pub(in crate::features::remote_bridge) fn relay_gate_state(&self) -> RelayGateState {
        if self.deadline_controller.is_invalidated() || self.cutoff.is_revoked() {
            return RelayGateState::Revoked;
        }
        self.relay
            .as_ref()
            .map_or(RelayGateState::Revoked, AuthenticatedRelay::gate_state)
    }

    pub(in crate::features::remote_bridge) fn recheck_relay_cleanup_drained(&self) -> bool {
        if self.deadline_controller.is_invalidated() || self.cutoff.is_revoked() {
            return false;
        }
        self.relay
            .as_ref()
            .is_some_and(AuthenticatedRelay::recheck_cleanup_drained)
    }

    pub(in crate::features::remote_bridge) fn ai_relay_gate_state(&self) -> RelayGateState {
        if self.deadline_controller.is_invalidated() || self.cutoff.is_revoked() {
            return RelayGateState::Revoked;
        }
        self.ai_lane
            .as_ref()
            .map_or(RelayGateState::Revoked, |lane| lane.relay.gate_state())
    }

    pub(in crate::features::remote_bridge) fn recheck_ai_relay_cleanup_drained(&self) -> bool {
        if self.deadline_controller.is_invalidated() || self.cutoff.is_revoked() {
            return false;
        }
        self.ai_lane
            .as_ref()
            .is_some_and(|lane| lane.relay.recheck_cleanup_drained())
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

    pub(in crate::features::remote_bridge) fn ai_route_generation(&self) -> Option<u64> {
        self.ai_lane
            .as_ref()
            .map(|lane| lane.relay.route_generation())
    }

    pub(in crate::features::remote_bridge) fn ai_remote_port(&self) -> Option<u16> {
        self.ai_lane.as_ref().map(WindowsAiLane::remote_port)
    }

    pub(in crate::features::remote_bridge) fn ai_migration_handle(
        &self,
    ) -> BridgeResult<RouteMigrationHandle> {
        if !self.enrolled.allows_ai() {
            return Err("windowsAiUnsupported".into());
        }
        self.ensure_migration_authorized()?;
        self.ai_lane
            .as_ref()
            .filter(|lane| lane.relay.is_running())
            .map(|lane| lane.relay.migration_handle())
            .ok_or_else(|| "relayUnavailable".into())
    }

    pub(in crate::features::remote_bridge) fn commit_ai_relay_migration(
        &mut self,
        expected_staged_generation: u64,
        next_upstream: ProxyEndpoint,
        next_metadata: AiRouteMetadata,
    ) -> BridgeResult<RouteBinding> {
        if !self.enrolled.allows_ai() {
            return Err("windowsAiUnsupported".into());
        }
        self.ensure_migration_authorized()?;
        let lane = self.ai_lane.as_mut().ok_or("relayUnavailable")?;
        let next_install = next_metadata.install_identity.clone();
        let binding = lane.relay.commit_ai_route_migration(
            expected_staged_generation,
            next_upstream,
            next_metadata,
        )?;
        lane.install_identity = next_install;
        lane.state = WindowsAiState::Prepared;
        Ok(binding)
    }

    /// Verifies that this Windows production session still holds an active,
    /// non-revoked, non-expired authorization lease and verified remote endpoint
    /// before permitting any upstream migration step (DR03 + DR10 + DR-T16 + C-R06).
    ///
    /// Lock-order & responsiveness invariant (C-R06):
    /// - Evaluates the lock-free `AuthorizationCutoff` FIRST so expiry, revocation,
    ///   or clock rollback ALWAYS fails closed immediately even when a background
    ///   status refresh holds `self.lifecycle`.
    /// - Uses non-blocking `self.lifecycle.try_lock()` so `remote_bridge::Store`
    ///   NEVER blocks waiting on status-refresh network I/O; if `lifecycle` is
    ///   currently held by refresh, returns retryable `windowsAuthorizationRefreshBusy`.
    pub(in crate::features::remote_bridge) fn ensure_migration_authorized(
        &self,
    ) -> BridgeResult<()> {
        self.deadline_controller.check_allowed_now()?;
        if !self.is_active() {
            return Err(match self.invalidated_reason() {
                Some(End::Revoked) => "windowsForwardPolicyRevoked".into(),
                Some(End::Expired) => "windowsForwardPolicyExpired".into(),
                _ => "bridgeUnavailable".into(),
            });
        }
        let now = clock_now();
        match self.lifecycle.try_lock() {
            Ok(lc) => match lc.state() {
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
            },
            Err(std::sync::TryLockError::WouldBlock) => {
                // Re-check lock-free cutoff in case hard expiry/revocation fired concurrently.
                self.deadline_controller.check_allowed_now()?;
                Err("windowsAuthorizationRefreshBusy".into())
            }
            Err(std::sync::TryLockError::Poisoned(_)) => Err("stateUnavailable".into()),
        }
    }

    #[cfg(test)]
    pub(super) fn test_lifecycle_handle(&self) -> Arc<Mutex<OwnedPolicyLifecycle>> {
        Arc::clone(&self.lifecycle)
    }

    #[cfg(test)]
    pub(super) fn force_cutoff_expired_for_test(&self) {
        self.deadline_controller.force_cutoff_expired_for_test();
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

    /// Captures a read-only attachment context under short `Store` lock so a
    /// new verified Network or AI lane can be staged completely outside `Store`
    /// lock (DF-CLOSE-06 / R-11).
    pub(in crate::features::remote_bridge) fn prepare_lane_attach_context(
        &self,
    ) -> BridgeResult<WindowsLaneAttachContext> {
        self.ensure_migration_authorized()?;
        Ok(WindowsLaneAttachContext {
            target_id: self.target_id.clone(),
            target_fingerprint: self.target_fingerprint.clone(),
            generation: self.generation,
            enrolled: self.enrolled.clone(),
            client_auth_key: Arc::clone(&self.client_auth_key),
            history_dir: self.history_dir.clone(),
            existing_network_port: self.remote_port(),
            existing_ai_port: self.ai_remote_port(),
        })
    }

    /// Commits a freshly verified Network lane (SSH `-R` + signed IPv4/IPv6
    /// listener audit + real forwarded receipt) onto this live session,
    /// observing the shared `AuthorizationCutoff` and registering its
    /// `RelayRevoker` with `WindowsDeadlineController` (DF-CLOSE-06 / R-11).
    pub(in crate::features::remote_bridge) fn attach_staged_network_lane(
        &mut self,
        staged: StagedNetworkLane,
    ) -> BridgeResult<()> {
        if let Err(err) = self.ensure_migration_authorized() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err(err);
        }
        if self.has_network_lane() || Some(staged.remote_port()) == self.ai_remote_port() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err("portInUse".into());
        }
        if let Err(err) = staged
            .relay
            .attach_observed_authorization_cutoff(Arc::clone(&self.cutoff))
        {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err(err);
        }
        if let Err(err) = staged.relay.unlock_verified_general_proxy() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err(err);
        }
        self.deadline_controller
            .register_revoker(staged.relay.revocation_handle());
        self.frozen = Some(staged.frozen);
        self.ssh_process = Some(staged.ssh_process);
        self.relay = Some(staged.relay);
        self.verified_endpoint = Some(staged.verified_endpoint);
        self.bound_proxy_endpoint = staged.bound_proxy_endpoint;
        self.bound_proxy_revision = staged.bound_proxy_revision;
        self.bound_proxy_client_identity = staged.bound_proxy_client_identity;
        self.idle_without_lanes = false;
        Ok(())
    }

    /// Commits a freshly verified AI lane (SSH `-R` + signed IPv4/IPv6
    /// listener audit + real forwarded receipt) onto this live session,
    /// observing the shared `AuthorizationCutoff` and registering its
    /// `RelayRevoker` with `WindowsDeadlineController` (DF-CLOSE-06 / R-11).
    pub(in crate::features::remote_bridge) fn attach_staged_ai_lane(
        &mut self,
        staged: StagedAiLane,
    ) -> BridgeResult<VerifiedRemoteAiEndpoint> {
        if !self.enrolled.allows_ai() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err("windowsAiUnsupported".into());
        }
        if let Err(err) = self.ensure_migration_authorized() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err(err);
        }
        if self.has_ai_lane() || Some(staged.remote_port()) == self.remote_port() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err("portInUse".into());
        }
        if let Err(err) = staged
            .relay
            .attach_observed_authorization_cutoff(Arc::clone(&self.cutoff))
        {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err(err);
        }
        if let Err(err) = staged.relay.unlock_verified_general_proxy() {
            staged.abort(Instant::now() + NORMAL_CLOSE_BUDGET);
            return Err(err);
        }
        self.deadline_controller
            .register_revoker(staged.relay.revocation_handle());
        let verified_remote = staged.verified_remote;
        self.ai_lane = Some(WindowsAiLane {
            relay: staged.relay,
            ssh_process: Some(staged.ssh_process),
            frozen: Some(staged.frozen),
            remote_endpoint: verified_remote,
            install_identity: staged.install_identity,
            state: WindowsAiState::Prepared,
        });
        self.idle_without_lanes = false;
        Ok(verified_remote)
    }

    /// Extracts ONLY the Windows network lane so blocking process/relay
    /// teardown runs outside `Store` lock while keeping the AI lane alive.
    pub(in crate::features::remote_bridge) fn take_network_lane(
        &mut self,
    ) -> Option<DetachedWindowsLane> {
        if self.relay.is_none() && self.ssh_process.is_none() && self.frozen.is_none() {
            return None;
        }
        self.verified_endpoint = None;
        let detached = DetachedWindowsLane {
            frozen: self.frozen.take(),
            ssh_process: self.ssh_process.take(),
            relay: self.relay.take(),
        };
        if self.relay.is_none() && self.ai_lane.is_none() {
            self.idle_without_lanes = true;
        }
        Some(detached)
    }

    /// Extracts ONLY the Windows AI lane so blocking process/relay teardown
    /// runs outside `Store` lock while keeping the network lane alive.
    pub(in crate::features::remote_bridge) fn take_ai_lane(
        &mut self,
    ) -> Option<DetachedWindowsLane> {
        let mut lane = self.ai_lane.take()?;
        let detached = DetachedWindowsLane {
            frozen: lane.frozen.take(),
            ssh_process: lane.ssh_process.take(),
            relay: Some(lane.relay),
        };
        if self.relay.is_none() && self.ai_lane.is_none() {
            self.idle_without_lanes = true;
        }
        Some(detached)
    }

    #[cfg(test)]
    pub(super) fn terminate_network_ssh_for_test(&mut self) {
        if let Some(proc) = self.ssh_process.as_mut() {
            let _ = proc.close_until(Instant::now() + Duration::from_secs(2));
        }
    }

    #[cfg(test)]
    pub(super) fn terminate_ai_ssh_for_test(&mut self) {
        if let Some(lane) = self.ai_lane.as_mut() {
            if let Some(proc) = lane.ssh_process.as_mut() {
                let _ = proc.close_until(Instant::now() + Duration::from_secs(2));
            }
        }
    }

    pub(in crate::features::remote_bridge) fn poll_health(&mut self) -> bool {
        if self.deadline_controller.is_invalidated() || self.cutoff.is_revoked() {
            let reason = self
                .deadline_controller
                .invalidated_reason()
                .unwrap_or(End::AuthorizationUnavailable);
            let _ = self.close(reason, Instant::now() + NORMAL_CLOSE_BUDGET);
            return false;
        }
        // DF-CLOSE-06 / R-11 fault isolation: if one lane's SSH forward or
        // relay dies unexpectedly while the sibling lane is healthy, reap ONLY
        // the failed lane so the healthy lane continues serving uninterrupted.
        if (self.relay.is_some() || self.ssh_process.is_some()) && !self.has_network_lane() {
            self.verified_endpoint = None;
            let dead = DetachedWindowsLane {
                frozen: self.frozen.take(),
                ssh_process: self.ssh_process.take(),
                relay: self.relay.take(),
            };
            let _ = dead.close_until(Instant::now() + Duration::from_secs(2));
        }
        if self.ai_lane.is_some() && !self.has_ai_lane() {
            if let Some(mut dead_ai) = self.ai_lane.take() {
                let dead = DetachedWindowsLane {
                    frozen: dead_ai.frozen.take(),
                    ssh_process: dead_ai.ssh_process.take(),
                    relay: Some(dead_ai.relay),
                };
                let _ = dead.close_until(Instant::now() + Duration::from_secs(2));
            }
        }
        if !self.has_network_lane() && !self.has_ai_lane() && !self.idle_without_lanes {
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
        let terminal_available = WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE
            && self.is_active()
            && !self.terminal.remote_cleanup_incomplete();
        WindowsBridgeView {
            transport: self.transport_state,
            terminal: if WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE {
                self.terminal.state()
            } else {
                WindowsTerminalState::Unavailable
            },
            ai: if !self.enrolled.allows_ai() {
                WindowsAiState::Unavailable
            } else if !self.deadline_controller.is_allowed_now() || self.cutoff.is_revoked() {
                WindowsAiState::Invalidated
            } else if let Some(lane) = self.ai_lane.as_ref() {
                lane.state
            } else {
                WindowsAiState::NotEnabled
            },
            approval_state: Some(approval_state),
            remote_port: self.remote_port(),
            // Static shell enumeration never implies managed terminal availability (C-R04).
            supported_shells: terminal_available.then(|| {
                self.supported_shells
                    .iter()
                    .map(|shell| shell.as_str().to_owned())
                    .collect()
            }),
            active_shell: WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE
                .then(|| {
                    self.terminal
                        .active_shell()
                        .map(|shell| shell.as_str().to_owned())
                })
                .flatten(),
        }
    }

    /// Test-only helper kept for historical C/D unit tests; production code
    /// MUST ALWAYS use `stage_additional_windows_ai_lane` + `attach_staged_ai_lane`
    /// so every AI lane executes real SSH `-R`, listener audit, and receipt
    /// verification before serving traffic (DF-CLOSE-06 / R-11).
    #[cfg(test)]
    pub(in crate::features::remote_bridge) fn enable_ai_lane(
        &mut self,
        remote_ai_port: u16,
        local_cc_upstream: ProxyEndpoint,
        metadata: AiRouteMetadata,
    ) -> BridgeResult<VerifiedRemoteAiEndpoint> {
        if !self.enrolled.allows_ai() {
            return Err("windowsAiUnsupported".into());
        }
        self.ensure_migration_authorized()?;
        self.enrolled.check_port(remote_ai_port)?;
        if Some(remote_ai_port) == self.remote_port() {
            return Err("portInUse".into());
        }
        if !local_cc_upstream
            .host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
        {
            return Err("ccNonLoopbackUnsupported".into());
        }
        let verified_remote = VerifiedRemoteAiEndpoint::new(remote_ai_port)?;
        let install_identity = metadata.install_identity.clone();
        let relay = AuthenticatedRelay::start_ai_with_metadata(local_cc_upstream, metadata)?;
        relay.attach_observed_authorization_cutoff(Arc::clone(&self.cutoff))?;
        self.deadline_controller
            .register_revoker(relay.revocation_handle());
        self.ai_lane = Some(WindowsAiLane {
            relay,
            ssh_process: None,
            frozen: None,
            remote_endpoint: verified_remote,
            install_identity,
            state: WindowsAiState::Prepared,
        });
        self.idle_without_lanes = false;
        Ok(verified_remote)
    }

    /// Independently tears down ONLY the Windows network lane while keeping an
    /// active Windows AI lane alive and uninterrupted (DF-E / F32 / DF-CLOSE-06).
    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn disable_network_lane(
        &mut self,
        deadline: Instant,
    ) -> BridgeResult<()> {
        if let Some(detached) = self.take_network_lane() {
            let (ok, _) = detached.close_until(deadline);
            if !ok {
                return Err("relayCleanupFailed".into());
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn ai_lane(&self) -> Option<&WindowsAiLane> {
        self.ai_lane.as_ref()
    }

    /// Independently pauses or resumes the Windows AI lane without touching
    /// the network forwarding lane or device session (D-F09 / T16).
    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn set_ai_lane_enabled(
        &mut self,
        enabled: bool,
    ) -> BridgeResult<()> {
        if !self.enrolled.allows_ai() {
            return Err("windowsAiUnsupported".into());
        }
        let lane = self.ai_lane.as_mut().ok_or("ccUnavailable")?;
        let allowed = enabled && self.deadline_controller.is_allowed_now();
        lane.relay.set_enabled(allowed);
        lane.state = if allowed {
            WindowsAiState::Prepared
        } else {
            WindowsAiState::NotEnabled
        };
        Ok(())
    }

    /// Independently tears down ONLY the Windows AI lane while leaving the
    /// network forwarding lane running uninterrupted (D-F09 / T16).
    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn disable_ai_lane(
        &mut self,
        deadline: Instant,
    ) -> BridgeResult<()> {
        if let Some(mut lane) = self.ai_lane.take() {
            lane.relay.revoke();
            let proc_ok = lane
                .ssh_process
                .take()
                .map(|mut p| {
                    let r = p.close_until(deadline);
                    r.process_exited && r.job_empty
                })
                .unwrap_or(true);
            let report = lane.relay.close_until(deadline);
            if let Some(frozen) = lane.frozen.take() {
                if proc_ok {
                    let _ = frozen.retire_until(deadline);
                } else {
                    let _ = frozen.retire_unclosed(std::io::ErrorKind::TimedOut);
                }
            }
            if !report.complete() || !proc_ok {
                lane.state = WindowsAiState::CleanupIncomplete;
                self.ai_lane = Some(lane);
                return Err("relayCleanupFailed".into());
            }
        }
        Ok(())
    }

    /// Migrates ONLY the Windows AI lane to a new verified local CC Switch
    /// port/instance while keeping the fixed remote loopback entry and healthy
    /// network lane uninterrupted (D-F07 / D-F09 / T17).
    #[allow(dead_code)]
    pub(in crate::features::remote_bridge) fn migrate_ai_lane_upstream(
        &mut self,
        next_upstream: ProxyEndpoint,
        next_metadata: AiRouteMetadata,
        allow_instance_switch: bool,
        deadline: Instant,
    ) -> BridgeResult<RouteBinding> {
        if !self.enrolled.allows_ai() {
            return Err("windowsAiUnsupported".into());
        }
        self.ensure_migration_authorized()?;
        if !next_upstream
            .host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
        {
            return Err("ccNonLoopbackUnsupported".into());
        }
        if next_metadata
            .install_identity
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err("ccUntrustedProcess".into());
        }
        let lane = self.ai_lane.as_mut().ok_or("ccUnavailable")?;
        if !allow_instance_switch && lane.install_identity != next_metadata.install_identity {
            return Err("ccInstanceSwitchRequired".into());
        }
        let handle = lane.relay.migration_handle();
        let drain = handle.begin_route_migration(deadline)?;
        if !drain.complete() {
            handle.abort_route_migration_and_pause();
            lane.state = WindowsAiState::CleanupIncomplete;
            return Err("relayCleanupPending".into());
        }
        let next_install = next_metadata.install_identity.clone();
        let binding = lane.relay.commit_ai_route_migration(
            drain.staged_generation,
            next_upstream,
            next_metadata,
        )?;
        lane.install_identity = next_install;
        lane.state = WindowsAiState::Prepared;
        Ok(binding)
    }

    /// Production Windows managed terminal launch (C-R04).
    ///
    /// Explicitly fails closed (`BLOCKED_IMPLEMENTATION` + `BLOCKED_APPROVAL`)
    /// BEFORE spawning any process or issuing any external authority RPC while
    /// interactive remote SSH PTY I/O and target-user Win32 Job supervision do
    /// not yet share one verifiable process tree under the target SSH account.
    /// Rejecting managed terminal launch never disrupts an active network lane.
    pub(in crate::features::remote_bridge) fn launch_managed_terminal(
        &mut self,
        _shell: RemoteWindowsShell,
        _working_dir: Option<&str>,
    ) -> BridgeResult<String> {
        if !self.is_active() {
            return Err("bridgeUnavailable".into());
        }
        if !WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE {
            return Err("windowsSupervisionOwnershipRequired".into());
        }
        Err("windowsSupervisionOwnershipRequired".into())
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

        // Step 1: Invalidate session, revoke lock-free cutoff (immediately cuts BOTH lanes!) & stop enforcer/refresh.
        self.transport_state = WindowsTransportState::Closing;
        self.verified_endpoint = None;
        self.cutoff.revoke();
        self.revoker.revoke();
        self.deadline_controller.stop_and_join(deadline);
        if let Ok(mut lc) = self.lifecycle.try_lock() {
            lc.stop();
        }

        // Step 2: Confirm local relay gate revoked & active connections aborted (including optional AI lane SSH forward).
        self.revoker.revoke();
        let ai_lane_cleanup_ok = if let Some(mut lane) = self.ai_lane.take() {
            lane.relay.revoke();
            let proc_ok = lane
                .ssh_process
                .take()
                .map(|mut proc| {
                    let report = proc.close_until(deadline);
                    report.process_exited && report.job_empty
                })
                .unwrap_or(true);
            let report = lane.relay.close_until(deadline);
            if let Some(frozen) = lane.frozen.take() {
                if proc_ok {
                    let _ = frozen.retire_until(deadline);
                } else {
                    let _ = frozen.retire_unclosed(std::io::ErrorKind::TimedOut);
                }
            }
            report.complete() && proc_ok
        } else {
            true
        };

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
            && ai_lane_cleanup_ok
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
            || self.ai_lane.is_some()
            || self.deadline_controller.has_live_threads()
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
    project_enrollment_windows_view(approval)
}

/// Classifies why a Windows target whose plain SSH login already succeeded
/// cannot enter the Linux bridge path. Preserves the exact post-login reason
/// (unreviewed enrollment vs expired vs revoked vs missing IdentityFile)
/// instead of collapsing everything into generic `windowsBridgeUnavailable`
/// (D-F08 / T10).
pub(in crate::features::remote_bridge) fn classify_windows_post_login_block(
    target: &BoundTarget,
) -> String {
    let Ok(root) = production_data_root() else {
        return "windowsBridgeAwaitingAuthorization".into();
    };
    classify_windows_post_login_block_at(&root, target, unix_now())
}

pub(super) fn classify_windows_post_login_block_at(
    root: &Path,
    target: &BoundTarget,
    now: u64,
) -> String {
    let store = EnrollmentStore::open_at(root.to_path_buf());
    let (host, account, port) = target.endpoint_identity();
    match store.inspect_endpoint_approval(host, account, port, now) {
        EnrollmentLookup::Unreviewed => "windowsBridgeAwaitingAuthorization".into(),
        EnrollmentLookup::Expired => "windowsForwardPolicyExpired".into(),
        EnrollmentLookup::Approved => {
            if let Ok(Some(enrolled)) = store.find_for_endpoint(host, account, port, now) {
                let history_dir = production_history_dir(root);
                if let Ok(storage) = PolicyStorage::open(&history_dir) {
                    if storage.is_review_revoked(&enrolled.review_scope()) {
                        return "windowsForwardPolicyRevoked".into();
                    }
                }
            }
            let has_identity = target
                .public_target()
                .identity_file
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty());
            if !has_identity {
                return "windowsAuthUnsupported".into();
            }
            "windowsBridgeUnavailable".into()
        }
    }
}

pub(super) fn project_enrollment_windows_view(approval: EnrollmentLookup) -> WindowsBridgeView {
    let (transport, terminal, approval_state) = match approval {
        EnrollmentLookup::Approved => (
            WindowsTransportState::NotPrepared,
            if WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE {
                WindowsTerminalState::Unprepared
            } else {
                WindowsTerminalState::Unavailable
            },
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

/// Production Windows bridge establishment entry point supporting
/// `NetworkOnly`, `AiOnly` (without requiring `ActiveProxyStore`), and `Both`
/// (DF-E R01 / F30 / F31 / F32).
/// Runs completely outside `Store` lock using the real protected data root and
/// real Windows system OpenSSH binary.
pub(in crate::features::remote_bridge) fn establish_windows_bridge_with_plan(
    target_id: &str,
    generation: u64,
    plan: WindowsCapabilityPlan,
    platform: &WindowsTargetProbe,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<StagedWindowsSession> {
    let root = production_data_root()?;
    let (bound, effective) = BoundTarget::capture_with_effective(target_id, cancelled)?;
    // F31: AI-only mode MUST NOT depend on ActiveProxyStore or general proxy availability.
    let proxy_ctx = match &plan {
        WindowsCapabilityPlan::AiOnly { .. } => None,
        WindowsCapabilityPlan::NetworkOnly { .. } | WindowsCapabilityPlan::Both { .. } => {
            Some(active::refresh_and_verify().map_err(|_| "proxyUnavailable")?)
        }
    };
    establish_windows_bridge_with_plan_at(
        &root,
        &bound,
        &effective,
        generation,
        plan,
        proxy_ctx.as_ref(),
        platform,
        cancelled,
        spawn_real_windows_ssh_forward,
    )
}

/// Legacy single-lane network wrapper kept for compatibility with existing callers/tests.
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn establish_windows_network_bridge(
    target_id: &str,
    generation: u64,
    remote_port: u16,
    expected_proxy_revision: u64,
    platform: &WindowsTargetProbe,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<StagedWindowsSession> {
    establish_windows_bridge_with_plan(
        target_id,
        generation,
        WindowsCapabilityPlan::NetworkOnly {
            remote_proxy_port: remote_port,
            expected_proxy_revision,
        },
        platform,
        cancelled,
    )
}

/// Legacy single-lane network test pipeline wrapper kept for compatibility.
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
    let mut once = Some(
        move |args: &[String; 7], deadline: Instant, c: Option<&AtomicBool>| {
            spawn_ssh(args, deadline, c)
        },
    );
    establish_windows_bridge_with_plan_at(
        data_root,
        bound,
        effective_ssh_config,
        generation,
        WindowsCapabilityPlan::NetworkOnly {
            remote_proxy_port: remote_port,
            expected_proxy_revision,
        },
        Some(proxy_context),
        platform,
        cancelled,
        |args, deadline, c| {
            let f = once.take().ok_or("stateUnavailable")?;
            f(args, deadline, c)
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn stage_verified_forward_lane<FSpawn>(
    data_root: &Path,
    bound: &BoundTarget,
    effective_ssh_config: &str,
    enrolled: &EnrolledHost,
    identity_file: &Path,
    generation: u64,
    remote_port: u16,
    upstream: &ProxyEndpoint,
    proxy_revision: u64,
    mut relay: AuthenticatedRelay,
    scope: LeaseScope,
    lifecycle: &mut OwnedPolicyLifecycle,
    history: &PolicyStorage,
    authority: &mut AuthorityClient,
    cancelled: Option<&AtomicBool>,
    spawn_ssh: &mut FSpawn,
) -> BridgeResult<(FrozenResources, OwnedProcess, AuthenticatedRelay)>
where
    FSpawn: FnMut(&[String; 7], Instant, Option<&AtomicBool>) -> BridgeResult<SpawnedSshTunnel>,
{
    let (verified_policy, checked_clock) = match lifecycle.check_current(history, || Observation {
        scope: &scope,
        clock: clock_now(),
    }) {
        Some((policy, sample)) => (policy.clone(), sample),
        None => {
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            return Err(match lifecycle.state() {
                PolicyState::Revoked => "windowsForwardPolicyRevoked",
                PolicyState::Expired => "windowsForwardPolicyExpired",
                PolicyState::StorageFault => "windowsHistoryUnavailable",
                _ => "windowsForwardPolicyDenied",
            }
            .into());
        }
    };

    let ingress_port = relay.port();
    let ingress_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ingress_port);
    if ingress_addr.port() < 1024
        || (upstream.host == "127.0.0.1" && upstream.port == ingress_addr.port())
    {
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        return Err("unsafeBinding".into());
    }

    // Materialize FrozenResources inside protected NTFS session directory.
    let mut session_nonce = [0u8; 8];
    getrandom::fill(&mut session_nonce).map_err(|_| {
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        "stateUnavailable".to_owned()
    })?;
    let frozen_parent = production_frozen_root(data_root);
    let _ = std::fs::create_dir_all(&frozen_parent);
    let frozen_dir = frozen_parent.join(format!("s-{}", hex::encode(session_nonce)));
    let profile: FrozenProfile =
        match build_production_frozen_profile(enrolled, &frozen_dir, identity_file) {
            Ok(p) => p,
            Err(code) => {
                let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
                return Err(code);
            }
        };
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
        proxy_revision,
        ingress_port,
        &forward_spec,
        frozen
            .checked_profile()
            .map_err(|_| "sshConfigUnsafe")?
            .clone(),
        verified_policy,
    );
    let launch_args = prepared.args.clone();

    // Spawn real system OpenSSH (or injected fixture launcher) & verify actual handshake identity!
    let spawned = match spawn_ssh(&launch_args, verified_policy_deadline(lifecycle), cancelled) {
        Ok(spawned) => spawned,
        Err(code) => {
            let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
            let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
            return Err(code);
        }
    };
    let mut ssh_process = spawned.process;
    let pid = ssh_process.pid().unwrap_or(0);
    let handshake_expiry = verified_policy_deadline(lifecycle);

    let verified_host = match verify_and_issue_host_identity(
        bound,
        enrolled,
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
    if let Err(code) = verified_host.key_for_purpose(bound, generation, HandshakePurpose::Forward) {
        let _ = ssh_process.close_until(Instant::now() + Duration::from_secs(2));
        let _ = relay.close_until(Instant::now() + Duration::from_secs(2));
        let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
        return Err(code);
    }

    // Run safety::Verification state machine: signed IPv4+IPv6 ListenerReport + real forwarded receipt!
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

    // Final verification finish: re-verify frozen files, policy history, and launch args.
    let (final_policy, final_clock) = match lifecycle.check_current(history, || Observation {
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
        proxy_revision,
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

    Ok((frozen, ssh_process, relay))
}

/// Full production admission & transport pipeline with injectable protected
/// root and SSH launcher supporting `NetworkOnly`, `AiOnly` (zero dependency
/// on `ActiveProxyStore`), and `Both` (DF-E R01 / F30 / F31 / F32).
#[allow(clippy::too_many_arguments)]
pub(super) fn establish_windows_bridge_with_plan_at<FSpawn>(
    data_root: &Path,
    bound: &BoundTarget,
    effective_ssh_config: &str,
    generation: u64,
    plan: WindowsCapabilityPlan,
    proxy_context: Option<&active::ActiveProxyContext>,
    platform: &WindowsTargetProbe,
    cancelled: Option<&AtomicBool>,
    mut spawn_ssh: FSpawn,
) -> BridgeResult<StagedWindowsSession>
where
    FSpawn: FnMut(&[String; 7], Instant, Option<&AtomicBool>) -> BridgeResult<SpawnedSshTunnel>,
{
    if ssh::is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    let WindowsTargetProbe::Confirmed { shell } = platform else {
        return Err("remoteUnsupported".into());
    };

    // Unpack requested lanes without forcing ActiveProxyStore on AiOnly (F31).
    let (network_plan, ai_plan) = match plan {
        WindowsCapabilityPlan::NetworkOnly {
            remote_proxy_port,
            expected_proxy_revision,
        } => (Some((remote_proxy_port, expected_proxy_revision)), None),
        WindowsCapabilityPlan::AiOnly { ai } => (None, Some(ai)),
        WindowsCapabilityPlan::Both {
            remote_proxy_port,
            expected_proxy_revision,
            ai,
        } => {
            if remote_proxy_port == ai.remote_ai_port {
                return Err("portInUse".into());
            }
            (Some((remote_proxy_port, expected_proxy_revision)), Some(ai))
        }
    };

    let network_upstream = if let Some((remote_proxy_port, expected_proxy_revision)) = network_plan
    {
        let ctx = proxy_context.ok_or("proxyUnavailable")?;
        if ctx.revision != expected_proxy_revision || !ctx.available {
            return Err("activeChanged".into());
        }
        let candidate = ctx.available_candidate().ok_or("proxyUnavailable")?;
        let upstream = proxy_plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
            .map_err(|_| "proxyUnavailable")?;
        let bound_client_id = candidate
            .client_identity
            .clone()
            .filter(|id| !id.is_empty());
        Some((remote_proxy_port, ctx.revision, upstream, bound_client_id))
    } else {
        None
    };

    if let Some(ai) = ai_plan.as_ref() {
        if !ai
            .local_cc_upstream
            .host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
        {
            return Err("ccNonLoopbackUnsupported".into());
        }
    }

    let (host, account, ssh_port) = bound.endpoint_identity();
    let now_sample = clock_now();

    // 1. Load & verify out-of-band owner enrollment (REVIEWED_TEST_HOSTS stays empty).
    let store = EnrollmentStore::open_at(data_root.to_path_buf());
    let enrolled = store
        .find_for_endpoint(host, account, ssh_port, now_sample.unix_seconds)?
        .ok_or("windowsBridgeAwaitingAuthorization")?;
    enrolled.check_active_window(now_sample.unix_seconds)?;
    if let Some((remote_proxy_port, _, _, _)) = network_upstream.as_ref() {
        enrolled.check_port(*remote_proxy_port)?;
    }
    if let Some(ai) = ai_plan.as_ref() {
        if !enrolled.allows_ai() {
            return Err("windowsAiUnsupported".into());
        }
        enrolled.check_port(ai.remote_ai_port)?;
    }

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
    let primary_remote_port = network_upstream
        .as_ref()
        .map(|(p, _, _, _)| *p)
        .or_else(|| ai_plan.as_ref().map(|ai| ai.remote_ai_port))
        .ok_or("noCapability")?;
    let primary_scope = LeaseScope {
        review: enrolled.review_scope(),
        host: enrolled.host.clone(),
        account: enrolled.account.clone(),
        ssh_port: enrolled.ssh_port,
        host_key_sha256: enrolled.host_key_sha256,
        config_fingerprint: bound.config_fingerprint().to_owned(),
        generation,
        remote_port: primary_remote_port,
    };
    let mut authority = AuthorityClient::new_authenticated(
        enrolled.status_endpoint,
        enrolled.issuer.key,
        Arc::clone(&client_auth_key),
    );
    let lease = authority.request_lease(
        &primary_scope,
        300,
        Instant::now() + Duration::from_secs(10),
    )?;

    let mut lifecycle = OwnedPolicyLifecycle::new(
        enrolled.issuer,
        primary_scope.clone(),
        enrolled.expires_at,
        enrollment_mode,
    );
    lifecycle.refresh(lease.borrow(), &history, &mut authority, || Observation {
        scope: &primary_scope,
        clock: clock_now(),
    });
    if lifecycle
        .check_current(&history, || Observation {
            scope: &primary_scope,
            clock: clock_now(),
        })
        .is_none()
    {
        return Err(match lifecycle.state() {
            PolicyState::Revoked => "windowsForwardPolicyRevoked",
            PolicyState::Expired => "windowsForwardPolicyExpired",
            PolicyState::StorageFault => "windowsHistoryUnavailable",
            _ => "windowsForwardPolicyDenied",
        }
        .into());
    }

    let expected_receipt_len = super::safety::FRAME_PREFIX.len() + 8 + 2 + 2 + 16;

    // 5. Stage verified Network lane (if requested).
    let mut staged_network =
        if let Some((remote_proxy_port, proxy_revision, upstream, bound_client_id)) =
            network_upstream
        {
            let relay = AuthenticatedRelay::start_verification_gated(
                upstream.clone(),
                upstream.protocol,
                expected_receipt_len,
            )?;
            let (frozen, ssh_process, relay) = stage_verified_forward_lane(
                data_root,
                bound,
                effective_ssh_config,
                &enrolled,
                &identity_file,
                generation,
                remote_proxy_port,
                &upstream,
                proxy_revision,
                relay,
                primary_scope.clone(),
                &mut lifecycle,
                &history,
                &mut authority,
                cancelled,
                &mut spawn_ssh,
            )?;
            let verified_endpoint =
                VerifiedRemoteEndpoint::issue(generation, remote_proxy_port, upstream.protocol)?;
            Some((
                frozen,
                ssh_process,
                relay,
                verified_endpoint,
                upstream,
                proxy_revision,
                bound_client_id,
            ))
        } else {
            None
        };

    // 6. Stage verified AI lane (if requested) — runs FULL SSH forward,
    //    listener audit, and end-to-end receipt verification BEFORE issuing
    //    `VerifiedRemoteAiEndpoint` (DF-E R01 / F31 / F32).
    let staged_ai = if let Some(ai) = ai_plan {
        let ai_install_identity = ai.metadata.install_identity.clone();
        let ai_relay = match AuthenticatedRelay::start_ai_verification_gated(
            ai.local_cc_upstream.clone(),
            ai.metadata.clone(),
            expected_receipt_len,
        ) {
            Ok(r) => r,
            Err(code) => {
                if let Some((frozen, mut proc, mut rel, _, _, _, _)) = staged_network.take() {
                    let _ = proc.close_until(Instant::now() + Duration::from_secs(2));
                    let _ = rel.close_until(Instant::now() + Duration::from_secs(2));
                    let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
                }
                return Err(code);
            }
        };

        let ai_result = if staged_network.is_some() {
            // Both lanes requested: request a distinct signed lease bound to the AI remote port
            // and verify through an Existing lifecycle before syncing the primary lifecycle.
            let ai_scope = LeaseScope {
                review: enrolled.review_scope(),
                host: enrolled.host.clone(),
                account: enrolled.account.clone(),
                ssh_port: enrolled.ssh_port,
                host_key_sha256: enrolled.host_key_sha256,
                config_fingerprint: bound.config_fingerprint().to_owned(),
                generation,
                remote_port: ai.remote_ai_port,
            };
            authority
                .request_lease(&ai_scope, 300, Instant::now() + Duration::from_secs(10))
                .and_then(|ai_lease| {
                    let mut ai_lifecycle = OwnedPolicyLifecycle::new(
                        enrolled.issuer,
                        ai_scope.clone(),
                        enrolled.expires_at,
                        Enrollment::Existing,
                    );
                    ai_lifecycle.refresh(ai_lease.borrow(), &history, &mut authority, || {
                        Observation {
                            scope: &ai_scope,
                            clock: clock_now(),
                        }
                    });
                    stage_verified_forward_lane(
                        data_root,
                        bound,
                        effective_ssh_config,
                        &enrolled,
                        &identity_file,
                        generation,
                        ai.remote_ai_port,
                        &ai.local_cc_upstream,
                        ai.metadata.cc_service_revision,
                        ai_relay,
                        ai_scope,
                        &mut ai_lifecycle,
                        &history,
                        &mut authority,
                        cancelled,
                        &mut spawn_ssh,
                    )
                })
        } else {
            // AI-only mode: primary_scope already targets ai.remote_ai_port.
            stage_verified_forward_lane(
                data_root,
                bound,
                effective_ssh_config,
                &enrolled,
                &identity_file,
                generation,
                ai.remote_ai_port,
                &ai.local_cc_upstream,
                ai.metadata.cc_service_revision,
                ai_relay,
                primary_scope.clone(),
                &mut lifecycle,
                &history,
                &mut authority,
                cancelled,
                &mut spawn_ssh,
            )
        };

        match ai_result {
            Ok((ai_frozen, ai_ssh_process, ai_relay)) => {
                // Keep primary lifecycle synced with policy history if AI lane updated decision sequence.
                if staged_network.is_some()
                    && lifecycle
                        .check_current(&history, || Observation {
                            scope: &primary_scope,
                            clock: clock_now(),
                        })
                        .is_none()
                {
                    lifecycle = OwnedPolicyLifecycle::new(
                        enrolled.issuer,
                        primary_scope.clone(),
                        enrolled.expires_at,
                        Enrollment::Existing,
                    );
                    lifecycle.refresh(lease.borrow(), &history, &mut authority, || Observation {
                        scope: &primary_scope,
                        clock: clock_now(),
                    });
                }
                let verified_remote = VerifiedRemoteAiEndpoint::new(ai.remote_ai_port)?;
                Some(StagedAiLane {
                    frozen: ai_frozen,
                    ssh_process: ai_ssh_process,
                    relay: ai_relay,
                    verified_remote,
                    install_identity: ai_install_identity,
                })
            }
            Err(code) => {
                if let Some((frozen, mut proc, mut rel, _, _, _, _)) = staged_network.take() {
                    let _ = proc.close_until(Instant::now() + Duration::from_secs(2));
                    let _ = rel.close_until(Instant::now() + Duration::from_secs(2));
                    let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));
                }
                return Err(code);
            }
        }
    } else {
        None
    };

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

    let (
        frozen,
        ssh_process,
        relay,
        verified_endpoint,
        bound_proxy_endpoint,
        bound_proxy_revision,
        bound_proxy_client_identity,
    ) = match staged_network {
        Some((f, p, r, ve, up, rev, cid)) => (
            Some(f),
            Some(p),
            Some(r),
            Some(ve),
            Some(up),
            Some(rev),
            cid,
        ),
        None => (None, None, None, None, None, None, None),
    };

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
        bound_proxy_endpoint,
        bound_proxy_revision,
        bound_proxy_client_identity,
        staged_ai,
        supported_shells,
    })
}

/// Production entry point for dynamically adding a verified Windows Network
/// lane to a live Windows session (e.g. `AI-only -> Both` or re-enabling after
/// `Both -> AI-only`), running completely outside `Store` lock (DF-CLOSE-06 / R-11).
pub(in crate::features::remote_bridge) fn stage_additional_windows_network_lane(
    ctx: &WindowsLaneAttachContext,
    remote_proxy_port: u16,
    expected_proxy_revision: u64,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<StagedNetworkLane> {
    let root = production_data_root()?;
    let (bound, effective) = BoundTarget::capture_with_effective(&ctx.target_id, cancelled)?;
    if bound.config_fingerprint() != ctx.target_fingerprint {
        return Err("sshConfigChanged".into());
    }
    let proxy_ctx = active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
    stage_additional_windows_network_lane_at(
        &root,
        ctx,
        &bound,
        &effective,
        remote_proxy_port,
        expected_proxy_revision,
        &proxy_ctx,
        cancelled,
        spawn_real_windows_ssh_forward,
    )
}

/// Injectable version of `stage_additional_windows_network_lane` used by both
/// production and full-matrix local fixture tests (DF-CLOSE-06 / R-11).
#[allow(clippy::too_many_arguments)]
pub(super) fn stage_additional_windows_network_lane_at<FSpawn>(
    data_root: &Path,
    ctx: &WindowsLaneAttachContext,
    bound: &BoundTarget,
    effective_ssh_config: &str,
    remote_proxy_port: u16,
    expected_proxy_revision: u64,
    proxy_context: &active::ActiveProxyContext,
    cancelled: Option<&AtomicBool>,
    mut spawn_ssh: FSpawn,
) -> BridgeResult<StagedNetworkLane>
where
    FSpawn: FnMut(&[String; 7], Instant, Option<&AtomicBool>) -> BridgeResult<SpawnedSshTunnel>,
{
    if ssh::is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    if proxy_context.revision != expected_proxy_revision || !proxy_context.available {
        return Err("activeChanged".into());
    }
    let candidate = proxy_context
        .available_candidate()
        .ok_or("proxyUnavailable")?;
    let upstream = proxy_plan::validate_and_normalize_endpoint(&active::endpoint(candidate))
        .map_err(|_| "proxyUnavailable")?;
    let bound_client_id = candidate
        .client_identity
        .clone()
        .filter(|id| !id.is_empty());

    let now_sample = clock_now();
    ctx.enrolled.check_active_window(now_sample.unix_seconds)?;
    ctx.enrolled.check_port(remote_proxy_port)?;
    if Some(remote_proxy_port) == ctx.existing_ai_port {
        return Err("portInUse".into());
    }

    verify_host_trust_equivalence(
        effective_ssh_config,
        &ctx.enrolled.host,
        ctx.enrolled.ssh_port,
        &ctx.enrolled.host_public_blob,
        ctx.enrolled.host_key_sha256,
    )?;
    let identity_file = verify_production_identity_file(bound)?;
    let history = PolicyStorage::open(&ctx.history_dir).map_err(|_| "windowsHistoryUnavailable")?;
    let scope = LeaseScope {
        review: ctx.enrolled.review_scope(),
        host: ctx.enrolled.host.clone(),
        account: ctx.enrolled.account.clone(),
        ssh_port: ctx.enrolled.ssh_port,
        host_key_sha256: ctx.enrolled.host_key_sha256,
        config_fingerprint: bound.config_fingerprint().to_owned(),
        generation: ctx.generation,
        remote_port: remote_proxy_port,
    };
    let mut authority = AuthorityClient::new_authenticated(
        ctx.enrolled.status_endpoint,
        ctx.enrolled.issuer.key,
        Arc::clone(&ctx.client_auth_key),
    );
    let lease = authority.request_lease(&scope, 300, Instant::now() + Duration::from_secs(10))?;
    let mut lifecycle = OwnedPolicyLifecycle::new(
        ctx.enrolled.issuer,
        scope.clone(),
        ctx.enrolled.expires_at,
        Enrollment::Existing,
    );
    lifecycle.refresh(lease.borrow(), &history, &mut authority, || Observation {
        scope: &scope,
        clock: clock_now(),
    });
    let expected_receipt_len = super::safety::FRAME_PREFIX.len() + 8 + 2 + 2 + 16;
    let relay = AuthenticatedRelay::start_verification_gated(
        upstream.clone(),
        upstream.protocol,
        expected_receipt_len,
    )?;
    let (frozen, ssh_process, relay) = stage_verified_forward_lane(
        data_root,
        bound,
        effective_ssh_config,
        &ctx.enrolled,
        &identity_file,
        ctx.generation,
        remote_proxy_port,
        &upstream,
        proxy_context.revision,
        relay,
        scope,
        &mut lifecycle,
        &history,
        &mut authority,
        cancelled,
        &mut spawn_ssh,
    )?;
    let verified_endpoint =
        VerifiedRemoteEndpoint::issue(ctx.generation, remote_proxy_port, upstream.protocol)?;
    Ok(StagedNetworkLane {
        frozen,
        ssh_process,
        relay,
        verified_endpoint,
        bound_proxy_endpoint: upstream,
        bound_proxy_revision: proxy_context.revision,
        bound_proxy_client_identity: bound_client_id,
    })
}

/// Production entry point for dynamically adding a verified Windows AI lane
/// to a live Windows session (e.g. `Network-only -> Both` or re-enabling after
/// `Both -> Network-only`), running completely outside `Store` lock and with
/// ZERO dependency on `ActiveProxyStore` (DF-CLOSE-06 / R-11).
pub(in crate::features::remote_bridge) fn stage_additional_windows_ai_lane(
    ctx: &WindowsLaneAttachContext,
    ai: WindowsAiPlanInput,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<StagedAiLane> {
    let root = production_data_root()?;
    let (bound, effective) = BoundTarget::capture_with_effective(&ctx.target_id, cancelled)?;
    if bound.config_fingerprint() != ctx.target_fingerprint {
        return Err("sshConfigChanged".into());
    }
    stage_additional_windows_ai_lane_at(
        &root,
        ctx,
        &bound,
        &effective,
        ai,
        cancelled,
        spawn_real_windows_ssh_forward,
    )
}

/// Injectable version of `stage_additional_windows_ai_lane` used by both
/// production and full-matrix local fixture tests (DF-CLOSE-06 / R-11).
#[allow(clippy::too_many_arguments)]
pub(super) fn stage_additional_windows_ai_lane_at<FSpawn>(
    data_root: &Path,
    ctx: &WindowsLaneAttachContext,
    bound: &BoundTarget,
    effective_ssh_config: &str,
    ai: WindowsAiPlanInput,
    cancelled: Option<&AtomicBool>,
    mut spawn_ssh: FSpawn,
) -> BridgeResult<StagedAiLane>
where
    FSpawn: FnMut(&[String; 7], Instant, Option<&AtomicBool>) -> BridgeResult<SpawnedSshTunnel>,
{
    if ssh::is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    if !ctx.enrolled.allows_ai() {
        return Err("windowsAiUnsupported".into());
    }
    if !ai
        .local_cc_upstream
        .host
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
    {
        return Err("ccNonLoopbackUnsupported".into());
    }
    let now_sample = clock_now();
    ctx.enrolled.check_active_window(now_sample.unix_seconds)?;
    ctx.enrolled.check_port(ai.remote_ai_port)?;
    if Some(ai.remote_ai_port) == ctx.existing_network_port {
        return Err("portInUse".into());
    }

    verify_host_trust_equivalence(
        effective_ssh_config,
        &ctx.enrolled.host,
        ctx.enrolled.ssh_port,
        &ctx.enrolled.host_public_blob,
        ctx.enrolled.host_key_sha256,
    )?;
    let identity_file = verify_production_identity_file(bound)?;
    let history = PolicyStorage::open(&ctx.history_dir).map_err(|_| "windowsHistoryUnavailable")?;
    let scope = LeaseScope {
        review: ctx.enrolled.review_scope(),
        host: ctx.enrolled.host.clone(),
        account: ctx.enrolled.account.clone(),
        ssh_port: ctx.enrolled.ssh_port,
        host_key_sha256: ctx.enrolled.host_key_sha256,
        config_fingerprint: bound.config_fingerprint().to_owned(),
        generation: ctx.generation,
        remote_port: ai.remote_ai_port,
    };
    let mut authority = AuthorityClient::new_authenticated(
        ctx.enrolled.status_endpoint,
        ctx.enrolled.issuer.key,
        Arc::clone(&ctx.client_auth_key),
    );
    let lease = authority.request_lease(&scope, 300, Instant::now() + Duration::from_secs(10))?;
    let mut lifecycle = OwnedPolicyLifecycle::new(
        ctx.enrolled.issuer,
        scope.clone(),
        ctx.enrolled.expires_at,
        Enrollment::Existing,
    );
    lifecycle.refresh(lease.borrow(), &history, &mut authority, || Observation {
        scope: &scope,
        clock: clock_now(),
    });
    let expected_receipt_len = super::safety::FRAME_PREFIX.len() + 8 + 2 + 2 + 16;
    let ai_install_identity = ai.metadata.install_identity.clone();
    let ai_relay = AuthenticatedRelay::start_ai_verification_gated(
        ai.local_cc_upstream.clone(),
        ai.metadata.clone(),
        expected_receipt_len,
    )?;
    let (ai_frozen, ai_ssh_process, ai_relay) = stage_verified_forward_lane(
        data_root,
        bound,
        effective_ssh_config,
        &ctx.enrolled,
        &identity_file,
        ctx.generation,
        ai.remote_ai_port,
        &ai.local_cc_upstream,
        ai.metadata.cc_service_revision,
        ai_relay,
        scope,
        &mut lifecycle,
        &history,
        &mut authority,
        cancelled,
        &mut spawn_ssh,
    )?;
    let verified_remote = VerifiedRemoteAiEndpoint::new(ai.remote_ai_port)?;
    Ok(StagedAiLane {
        frozen: ai_frozen,
        ssh_process: ai_ssh_process,
        relay: ai_relay,
        verified_remote,
        install_identity: ai_install_identity,
    })
}

fn verified_policy_deadline(lifecycle: &OwnedPolicyLifecycle) -> Instant {
    lifecycle
        .current_deadline()
        .map(|(_, mono)| mono)
        .unwrap_or_else(Instant::now)
}
