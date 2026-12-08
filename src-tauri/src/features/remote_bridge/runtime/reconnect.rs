//! Restore transport only: keep session tokens, ports and client configuration.
use super::*;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum State {
    #[default]
    Idle,
    Waiting,
    Retrying,
    AttentionRequired,
}

pub(super) struct Retry {
    due: Instant,
    attempts: u32,
    paused: bool,
    next_attempt: u64,
    in_flight_attempt: Option<u64>,
    in_flight_cancel: Option<Arc<AtomicBool>>,
}
impl Retry {
    pub(super) fn new() -> Self {
        Self {
            due: Instant::now(),
            attempts: 0,
            paused: false,
            next_attempt: 0,
            in_flight_attempt: None,
            in_flight_cancel: None,
        }
    }
    fn begin_attempt(&mut self) -> (u64, Arc<AtomicBool>) {
        self.next_attempt = self.next_attempt.wrapping_add(1);
        let attempt = self.next_attempt;
        let cancel = Arc::new(AtomicBool::new(false));
        self.in_flight_attempt = Some(attempt);
        self.in_flight_cancel = Some(Arc::clone(&cancel));
        (attempt, cancel)
    }
    fn clear_in_flight(&mut self, attempt: u64) {
        if self.in_flight_attempt == Some(attempt) {
            self.in_flight_attempt = None;
            self.in_flight_cancel = None;
        }
    }
    pub(super) fn cancel_in_flight(&mut self) {
        if let Some(cancel) = self.in_flight_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.in_flight_attempt = None;
    }
    fn failed(&mut self, code: &str) {
        self.attempts = self.attempts.saturating_add(1);
        self.paused = !transient(code);
        self.due = Instant::now() + Duration::from_secs(delay(self.attempts));
    }
    fn resume(&mut self) {
        self.due = Instant::now();
        self.attempts = 0;
        self.paused = false;
    }
}
fn delay(attempts: u32) -> u64 {
    match attempts {
        0 | 1 => 1,
        2 => 2,
        3 => 4,
        4 => 8,
        5 => 15,
        _ => 30,
    }
}
fn transient(code: &str) -> bool {
    matches!(
        code,
        "sshFailed"
            | "sshTimeout"
            | "forwardDenied"
            | "portInUse"
            | "processFailed"
            | "remoteFailed"
    )
}

struct Job {
    generation: u64,
    attempt: u64,
    cancel: Arc<AtomicBool>,
    request: Request,
    fingerprint: String,
    endpoints: Vec<(u16, String, u16)>,
    bound_proxy_endpoint: Option<ProxyEndpoint>,
    bound_proxy_client_identity: Option<String>,
    route_generation: Option<u64>,
}

// Called by the existing background monitor even when the window is hidden.
pub(super) fn tick() {
    if STOPPING.load(Ordering::SeqCst) {
        return;
    }
    let job = {
        let Ok(mut state) = store().try_lock() else {
            return;
        };
        refresh(&mut state);
        if state.child.is_some()
            || state.migration_in_flight.is_some()
            || state
                .reconnect
                .as_ref()
                .is_none_or(|r| r.paused || r.in_flight_attempt.is_some() || Instant::now() < r.due)
        {
            return;
        }
        if require_drained_relays(&mut state).is_err() {
            return;
        }
        let Some(request) = state.last_request.clone() else {
            return;
        };
        let Some(fingerprint) = state.target_fingerprint.clone() else {
            return;
        };
        let transport = capabilities::transport_summary(&state);
        let Ok(endpoints) = forwarding_endpoints(
            &transport,
            state.proxy_relay.as_ref(),
            state.ai_relay.as_ref(),
        ) else {
            return;
        };
        let bound_proxy_endpoint = transport.proxy.map(|endpoint| endpoint.local);
        let bound_proxy_client_identity = state.bound_proxy_client_identity.clone();
        let route_generation = state
            .proxy_relay
            .as_ref()
            .map(authenticated_relay::AuthenticatedRelay::route_generation);
        let (attempt, cancel) = state
            .reconnect
            .as_mut()
            .expect("checked reconnect is_some above")
            .begin_attempt();
        state.summary.reconnect_state = State::Retrying;
        state.events.push(
            EventComponent::Ssh,
            EventAction::Reconnect,
            EventOutcome::Started,
            None,
            None,
        );
        Job {
            generation: state.connection_generation,
            attempt,
            cancel,
            request,
            fingerprint,
            endpoints,
            bound_proxy_endpoint,
            bound_proxy_client_identity,
            route_generation,
        }
    };
    // No Store lock during network I/O: Disconnect can cancel this attempt.
    let started = Instant::now();
    let result = restore_transport(&job);
    let Ok(mut state) = lock() else {
        return;
    };
    if STOPPING.load(Ordering::SeqCst)
        || job.cancel.load(Ordering::Acquire)
        || !current_attempt(&state, job.generation, job.attempt)
    {
        return;
    }
    if let Some(retry) = state.reconnect.as_mut() {
        retry.clear_in_flight(job.attempt);
    }
    let commit_result = result.and_then(|child| {
        validate_commit(&mut state, &job)?;
        Ok(child)
    });
    match commit_result {
        Ok(child) => {
            state.events.push(
                EventComponent::Ssh,
                EventAction::Reconnect,
                EventOutcome::Success,
                None,
                Some(elapsed_ms(started)),
            );
            state.child = Some(Box::new(child));
            state.reconnect = None;
            state.summary.reconnect_state = State::Idle;
            state.summary.error = None;
            state.reachable = true;
            state.ssh_auth.authenticated = true;
            state.summary.ssh_auth = state.ssh_auth;
            refresh(&mut state);
            drop(state);
            start_auto_proxy_test(job.generation);
            // Installation is independent from restoring tunnels; never delay recovery.
            std::thread::spawn(move || {
                let _ = discover_tools_for_generation(job.request.target_id, Some(job.generation));
            });
        }
        Err(code) => {
            state.events.push(
                EventComponent::Ssh,
                EventAction::Reconnect,
                EventOutcome::Failed,
                Some(ErrorCategory::from_code(&code)),
                Some(elapsed_ms(started)),
            );
            let retry = state.reconnect.as_mut().unwrap();
            retry.failed(&code);
            let paused = retry.paused;
            state.summary.reconnect_state = if paused {
                State::AttentionRequired
            } else {
                State::Waiting
            };
            state.summary.status = if paused {
                Status::Error
            } else {
                Status::Connecting
            };
            state.summary.error = Some(code.clone());
            if paused
                && matches!(
                    code.as_str(),
                    "sshAuth" | "sshAuthRejected" | "sshAuthNotReusable"
                )
            {
                credential_cache::clear_if_matches(&job.fingerprint);
            }
        }
    }
}

#[cfg(test)]
fn current(state: &Store, generation: u64) -> bool {
    state.connection_generation == generation && state.reconnect.is_some() && state.child.is_none()
}

fn current_attempt(state: &Store, generation: u64, attempt: u64) -> bool {
    state.connection_generation == generation
        && state.child.is_none()
        && state
            .reconnect
            .as_ref()
            .is_some_and(|retry| retry.in_flight_attempt == Some(attempt))
}

fn validate_commit(state: &mut Store, job: &Job) -> BridgeResult<()> {
    if crate::desktop::updates::bridge_changes_busy() {
        return Err("updateInProgress".into());
    }
    if state.migration_in_flight.is_some() {
        return Err("migrationInProgress".into());
    }
    require_drained_relays(state)?;
    if state.target_fingerprint.as_deref() != Some(job.fingerprint.as_str()) {
        return Err("sshConfigChanged".into());
    }
    if state.last_request.as_ref() != Some(&job.request) {
        return Err("bridgeUnavailable".into());
    }
    if state.bound_proxy_client_identity != job.bound_proxy_client_identity {
        return Err("activeChanged".into());
    }
    if state
        .proxy_relay
        .as_ref()
        .map(authenticated_relay::AuthenticatedRelay::route_generation)
        != job.route_generation
    {
        return Err("activeChanged".into());
    }
    if job.request.proxy_port.is_some() || job.bound_proxy_endpoint.is_some() {
        verify_bound_proxy_context(
            job.request.expected_revision,
            job.bound_proxy_endpoint.as_ref(),
            job.bound_proxy_client_identity.as_deref(),
        )?;
    }
    Ok(())
}

fn wait_for_tunnel_cancellable(
    duration: Duration,
    child: &mut ssh::OwnedChild,
    host_key_policy: ssh::HostKeyPolicy,
    cancel: &AtomicBool,
) -> BridgeResult<()> {
    let deadline = Instant::now() + duration;
    loop {
        if is_stopping() || cancel.load(Ordering::Acquire) {
            return Err("operationCancelled".into());
        }
        if child
            .child
            .try_wait()
            .map_err(|_| "processFailed")?
            .is_some()
        {
            return Err(child.classify_exit_error("forwardDenied", host_key_policy));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}

fn restore_transport(job: &Job) -> BridgeResult<ssh::OwnedChild> {
    if is_stopping() || job.cancel.load(Ordering::Acquire) {
        return Err("operationCancelled".into());
    }
    if ssh::fingerprint_cancellable(&job.request.target_id, Some(&job.cancel))? != job.fingerprint {
        return Err("sshConfigChanged".into());
    }
    // Never choose another active proxy, client identity, target, or port during recovery.
    // Run a live proxy scan outside the Store lock so stale/failed observations never
    // authorize recovery or hide a client takeover on the same port.
    if job.request.proxy_port.is_some() || job.bound_proxy_endpoint.is_some() {
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
        verify_bound_proxy_context(
            job.request.expected_revision,
            job.bound_proxy_endpoint.as_ref(),
            job.bound_proxy_client_identity.as_deref(),
        )?;
    }
    // Thread cancellation through config re-check, positive Linux platform
    // verification, reverse-forward child spawn, wait ticks, and remote verify.
    let verified = ssh::VerifiedLinuxTarget::verify(
        &job.request.target_id,
        &job.fingerprint,
        Some(Arc::clone(&job.cancel)),
    )?;
    if job.request.proxy_port.is_some() || job.bound_proxy_endpoint.is_some() {
        active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
        verify_bound_proxy_context(
            job.request.expected_revision,
            job.bound_proxy_endpoint.as_ref(),
            job.bound_proxy_client_identity.as_deref(),
        )?;
    }
    let mut child = verified.spawn_tunnel(&job.endpoints, Some(&job.cancel))?;
    let ports: Vec<_> = job.endpoints.iter().map(|entry| entry.0).collect();
    let policy = verified.host_key_policy();
    let verify_deadline = Instant::now() + FORWARD_VERIFY_BUDGET;
    let mut last_verify_error: Option<String> = None;
    for delay_ms in [350u64, 600, 900, 1200] {
        let now = Instant::now();
        if now >= verify_deadline {
            break;
        }
        let wait_duration = verify_deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(delay_ms));
        wait_for_tunnel_cancellable(wait_duration, &mut child, policy, &job.cancel)?;
        if Instant::now() >= verify_deadline {
            break;
        }
        match verified.verify_ports_before(&ports, verify_deadline, Some(&job.cancel)) {
            Ok(_) => {
                if is_stopping() || job.cancel.load(Ordering::Acquire) {
                    return Err("operationCancelled".into());
                }
                if ssh::fingerprint_cancellable(&job.request.target_id, Some(&job.cancel))?
                    != job.fingerprint
                {
                    return Err("sshConfigChanged".into());
                }
                if job.request.proxy_port.is_some() || job.bound_proxy_endpoint.is_some() {
                    active::refresh_and_verify().map_err(|_| "proxyUnavailable")?;
                    verify_bound_proxy_context(
                        job.request.expected_revision,
                        job.bound_proxy_endpoint.as_ref(),
                        job.bound_proxy_client_identity.as_deref(),
                    )?;
                }
                return Ok(child);
            }
            Err(code) if !transient(&code) => return Err(code),
            Err(code) => {
                last_verify_error = Some(code);
                if Instant::now() >= verify_deadline {
                    break;
                }
            }
        }
    }
    if child
        .child
        .try_wait()
        .map_err(|_| "processFailed")?
        .is_some()
    {
        return Err(child.classify_exit_error("forwardDenied", policy));
    }
    Err(last_verify_error.unwrap_or_else(|| "forwardDenied".into()))
}

pub(super) fn cancel(state: &mut Store) {
    state.connection_generation = state.connection_generation.wrapping_add(1);
    if let Some(retry) = state.reconnect.as_mut() {
        retry.cancel_in_flight();
    }
    state.interactive_connect = None;
    state.profile_syncing = None;
    state.last_request = None;
    state.reconnect = None;
    state.summary.reconnect_state = State::Idle;
    if state.child.is_none() {
        state.environment_write = None;
        state.additional_tunnels.clear();
        let _ = close_bridge_relays(state, Instant::now() + authenticated_relay::SHUTDOWN_BUDGET);
        state.paused_proxy = None;
        state.bound_proxy_client_identity = None;
        state.paused_cc = None;
        state.paused_tools.clear();
        state.capability_vscode_managed = false;
    }
}

pub(super) fn resume(state: &mut Store) -> BridgeResult<()> {
    if state.child.is_some() {
        return Ok(());
    }
    if state.last_request.is_none()
        || state.target_fingerprint.is_none()
        || (state.proxy_relay.is_none() && state.ai_relay.is_none())
    {
        return Err("bridgeUnavailable".into());
    }
    require_drained_relays(state)?;
    let retry = state.reconnect.as_mut().ok_or("bridgeUnavailable")?;
    retry.resume();
    // Preserve single-flight: if an attempt is already in flight, keep Retrying
    // instead of allowing a second overlapping transport build for the same generation.
    state.summary.reconnect_state = if retry.in_flight_attempt.is_some() {
        State::Retrying
    } else {
        State::Waiting
    };
    state.summary.status = Status::Connecting;
    state.summary.error = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct ExitedSsh;
    impl ssh::ManagedSsh for ExitedSsh {
        fn is_running(&mut self) -> BridgeResult<bool> {
            Ok(false)
        }
    }
    #[test]
    fn transport_loss_retains_paused_lane_without_reopening_it() {
        let relay = authenticated_relay::AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 9,
                protocol: ProxyProtocol::Http,
            },
            authenticated_relay::RelayMode::AiHttp,
        )
        .unwrap();
        relay.set_enabled(false);
        let local_port = relay.port();
        let mut state = Store {
            child: Some(Box::new(ExitedSsh)),
            last_request: Some(Request {
                target_id: "test".into(),
                proxy_port: None,
                cc_port: None,
                cc_local_port: 9,
                expected_revision: 0,
            }),
            paused_cc: Some(Endpoint {
                local: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 9,
                    protocol: ProxyProtocol::Http,
                },
                remote_port: 15721,
            }),
            ai_relay: Some(relay),
            ..Store::default()
        };
        refresh(&mut state);
        assert_eq!(state.summary.reconnect_state, State::Waiting);
        assert!(state.summary.cc.is_none());
        assert_eq!(
            forwarding_endpoints(
                &capabilities::transport_summary(&state),
                None,
                state.ai_relay.as_ref()
            )
            .unwrap(),
            vec![(15721, "127.0.0.1".into(), local_port)]
        );
        let mut client = std::net::TcpStream::connect(("127.0.0.1", local_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut byte = [0];
        match std::io::Read::read(&mut client, &mut byte) {
            Ok(count) => assert_eq!(count, 0),
            Err(error) => assert!(!matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )),
        }
        cancel(&mut state);
        assert!(state.paused_cc.is_none());
    }

    #[test]
    fn additional_lane_transport_loss_enters_shared_recovery() {
        struct LiveSsh;
        impl ssh::ManagedSsh for LiveSsh {
            fn is_running(&mut self) -> BridgeResult<bool> {
                Ok(true)
            }
        }
        let mut state = Store {
            child: Some(Box::new(LiveSsh)),
            additional_tunnels: vec![Box::new(ExitedSsh)],
            last_request: Some(Request {
                target_id: "test".into(),
                proxy_port: None,
                cc_port: None,
                cc_local_port: 9,
                expected_revision: 0,
            }),
            ..Store::default()
        };
        let proxy_ticket = state.summary.diagnostics.general_proxy_egress.begin();
        let ai_ticket = state.summary.diagnostics.ai_route_verification.begin();
        refresh(&mut state);
        assert!(!state
            .summary
            .diagnostics
            .general_proxy_egress
            .current(proxy_ticket));
        assert!(!state
            .summary
            .diagnostics
            .ai_route_verification
            .current(ai_ticket));
        assert_eq!(state.events.recent(1)[0].action, EventAction::TransportLost);
        assert!(state.child.is_none() && state.additional_tunnels.is_empty());
        assert_eq!(state.summary.reconnect_state, State::Waiting);
    }
    #[test]
    fn transport_loss_preserves_live_relay_and_session_until_explicit_cancel() {
        let relay = authenticated_relay::AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 9,
                protocol: ProxyProtocol::Http,
            },
            authenticated_relay::RelayMode::AiHttp,
        )
        .unwrap();
        let original_port = relay.port();
        let original_token = relay.token();
        let request = Request {
            target_id: "test".into(),
            proxy_port: None,
            cc_port: Some(15721),
            cc_local_port: 9,
            expected_revision: 0,
        };
        let mut state = Store {
            child: Some(Box::new(ExitedSsh)),
            last_request: Some(request),
            ai_relay: Some(relay),
            ..Store::default()
        };
        refresh(&mut state);
        assert!(state.child.is_none());
        assert_eq!(state.summary.status, Status::Connecting);
        assert_eq!(state.summary.reconnect_state, State::Waiting);
        let retained = state.ai_relay.as_ref().unwrap();
        assert!(retained.is_running());
        assert_eq!(retained.port(), original_port);
        assert!(*retained.token() == *original_token);
        cancel(&mut state);
        assert!(state.ai_relay.is_none());
        assert!(state.last_request.is_none());
        assert!(state.reconnect.is_none());
        refresh(&mut state);
        assert!(state.reconnect.is_none());
    }
    #[test]
    fn unestablished_transport_does_not_begin_automatic_reconnect() {
        let mut state = Store {
            child: Some(Box::new(ExitedSsh)),
            ..Store::default()
        };
        refresh(&mut state);
        assert_eq!(state.summary.status, Status::Disconnected);
        assert!(state.reconnect.is_none());
    }
    #[test]
    fn backoff_is_bounded() {
        assert_eq!([1, 2, 3, 4, 5, 99].map(delay), [1, 2, 4, 8, 15, 30]);
    }
    #[test]
    fn only_transport_errors_retry() {
        for code in ["sshFailed", "sshTimeout", "forwardDenied", "portInUse"] {
            assert!(transient(code));
        }
        for code in [
            "sshAuth",
            "hostKey",
            "sshConfigChanged",
            "activeChanged",
            "unsafeBinding",
        ] {
            assert!(!transient(code));
        }
    }
    #[test]
    fn explicit_cancel_invalidates_in_flight_job() {
        let mut state = Store {
            reconnect: Some(Retry::new()),
            ..Store::default()
        };
        assert!(current(&state, 0));
        cancel(&mut state);
        assert!(!current(&state, 0));
        state.reconnect = Some(Retry::new());
        assert!(!current(&state, 0));
    }
    #[test]
    fn authentication_failure_pauses_instead_of_repeating_passwords() {
        let mut retry = Retry::new();
        retry.failed("sshAuth");
        assert!(retry.paused);
    }

    #[test]
    fn explicit_resume_reuses_the_existing_session_and_clears_attention() {
        let mut retry = Retry::new();
        retry.failed("sshAuth");
        let mut state = Store {
            reconnect: Some(retry),
            last_request: Some(Request {
                target_id: "test".into(),
                proxy_port: None,
                cc_port: Some(15721),
                cc_local_port: 9,
                expected_revision: 0,
            }),
            target_fingerprint: Some("fingerprint".into()),
            ai_relay: Some(
                authenticated_relay::AuthenticatedRelay::start(
                    ProxyEndpoint {
                        host: "127.0.0.1".into(),
                        port: 9,
                        protocol: ProxyProtocol::Http,
                    },
                    authenticated_relay::RelayMode::AiHttp,
                )
                .unwrap(),
            ),
            ..Store::default()
        };
        state.summary.reconnect_state = State::AttentionRequired;
        state.summary.error = Some("sshAuth".into());
        resume(&mut state).unwrap();
        assert_eq!(state.summary.reconnect_state, State::Waiting);
        assert_eq!(state.summary.status, Status::Connecting);
        assert!(state.summary.error.is_none());
        assert!(!state.reconnect.as_ref().unwrap().paused);
    }

    #[test]
    fn single_flight_attempt_token_blocks_overlap_and_cancel_signals_in_flight() {
        let mut retry = Retry::new();
        let (attempt, cancel_flag) = retry.begin_attempt();
        let request = Request {
            target_id: "test".into(),
            proxy_port: None,
            cc_port: Some(15721),
            cc_local_port: 9,
            expected_revision: 0,
        };
        let mut state = Store {
            reconnect: Some(retry),
            last_request: Some(request.clone()),
            target_fingerprint: Some("fp-1".into()),
            ai_relay: Some(
                authenticated_relay::AuthenticatedRelay::start(
                    ProxyEndpoint {
                        host: "127.0.0.1".into(),
                        port: 9,
                        protocol: ProxyProtocol::Http,
                    },
                    authenticated_relay::RelayMode::AiHttp,
                )
                .unwrap(),
            ),
            ..Store::default()
        };
        assert!(current_attempt(&state, 0, attempt));
        assert!(!current_attempt(&state, 0, attempt + 1));

        // Manual resume while an attempt is already in flight preserves single-flight.
        resume(&mut state).unwrap();
        assert_eq!(state.summary.reconnect_state, State::Retrying);
        assert_eq!(
            state.reconnect.as_ref().unwrap().in_flight_attempt,
            Some(attempt)
        );

        // validate_commit rejects target fingerprint, request, migration, or route_generation drift.
        let job = Job {
            generation: 0,
            attempt,
            cancel: Arc::clone(&cancel_flag),
            request: request.clone(),
            fingerprint: "fp-1".into(),
            endpoints: vec![],
            bound_proxy_endpoint: None,
            bound_proxy_client_identity: None,
            route_generation: None,
        };
        assert!(validate_commit(&mut state, &job).is_ok());
        state.migration_in_flight = Some(1);
        assert_eq!(
            validate_commit(&mut state, &job).unwrap_err(),
            "migrationInProgress"
        );
        state.migration_in_flight = None;
        state.target_fingerprint = Some("fp-changed".into());
        assert_eq!(
            validate_commit(&mut state, &job).unwrap_err(),
            "sshConfigChanged"
        );
        state.target_fingerprint = Some("fp-1".into());
        state.bound_proxy_client_identity = Some("client:other:1234".into());
        assert_eq!(
            validate_commit(&mut state, &job).unwrap_err(),
            "activeChanged"
        );
        state.bound_proxy_client_identity = None;
        state.proxy_relay = Some(
            authenticated_relay::AuthenticatedRelay::start(
                ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 7897,
                    protocol: ProxyProtocol::Http,
                },
                authenticated_relay::RelayMode::General(ProxyProtocol::Http),
            )
            .unwrap(),
        );
        assert_eq!(
            validate_commit(&mut state, &job).unwrap_err(),
            "activeChanged"
        );
        state.proxy_relay = None;

        // Cancelling signals the in-flight cancellation flag and invalidates the attempt.
        cancel(&mut state);
        assert!(cancel_flag.load(Ordering::Acquire));
        assert!(!current_attempt(&state, 0, attempt));
    }

    #[test]
    fn permanent_errors_including_host_key_changed_and_non_reusable_auth_pause_reconnect() {
        for code in [
            "hostKeyStrict",
            "hostKeyChanged",
            "sshAuthNotReusable",
            "windowsBridgeUnavailable",
            "remoteUnsupported",
            "relayCleanupFailed",
            "updateInProgress",
            "operationCancelled",
        ] {
            let mut retry = Retry::new();
            retry.failed(code);
            assert!(retry.paused, "{code} must pause automatic reconnect");
        }
    }

    #[cfg(windows)]
    #[test]
    fn cancelling_reconnect_aborts_wait_and_terminates_owned_child_promptly() {
        use std::process::{Command, Stdio};
        use windows::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        };

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "features::remote_bridge::ssh::tests::owned_sleep_child",
                "--ignored",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut owned = ssh::OwnedChild::spawn(&mut command).unwrap();
        let pid = owned.child.id();
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid).unwrap() };

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel_flag);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = wait_for_tunnel_cancellable(
            Duration::from_secs(10),
            &mut owned,
            ssh::HostKeyPolicy::Ask,
            &cancel_flag,
        );
        thread.join().unwrap();
        assert_eq!(result.unwrap_err(), "operationCancelled");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "reconnect wait did not react promptly to cancellation"
        );
        // Dropping the un-committed OwnedChild terminates the child process/Job immediately.
        drop(owned);
        unsafe {
            assert_eq!(WaitForSingleObject(handle, 2000), WAIT_OBJECT_0);
            let _ = CloseHandle(handle);
        }
    }

    #[test]
    fn cancelled_reconnect_job_aborts_before_spawning_ssh() {
        let cancel_flag = Arc::new(AtomicBool::new(true));
        let job = Job {
            generation: 1,
            attempt: 1,
            cancel: cancel_flag,
            request: Request {
                target_id: "nonexistent-target".into(),
                proxy_port: None,
                cc_port: Some(15721),
                cc_local_port: 9,
                expected_revision: 0,
            },
            fingerprint: "fp-1".into(),
            endpoints: vec![],
            bound_proxy_endpoint: None,
            bound_proxy_client_identity: None,
            route_generation: None,
        };
        assert_eq!(
            restore_transport(&job).err().as_deref(),
            Some("operationCancelled")
        );
    }
}
