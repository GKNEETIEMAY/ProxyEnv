//! Deployable single-device owner authority engine and TCP wire server.

use super::super::safety::{
    local_files::PrivateDirectory,
    policy::{
        lifecycle::{FreshnessProof, StatusResponse, FRESHNESS_DOMAIN},
        Lease, ReviewScope, Status, LEASE_DOMAIN, MAX_LEASE_SECONDS, MAX_STATUS_SECONDS,
        STATUS_DOMAIN,
    },
    ListenerReport,
};
#[cfg(windows)]
use super::policy::enumerate_local_loopback_listeners;
use super::{
    protocol::{
        decode_hex_32, read_frame, sign_record, unix_now, write_frame, AuthorityWireRequest,
        AuthorityWireResponse, EnrolledHost, OwnerEnrollmentPayload, ShellSupervisionReceipt,
        SignedEnrollmentBundle, ENROLLMENT_DOMAIN, LISTENER_AUDIT_DOMAIN, SHELL_SUPERVISION_DOMAIN,
    },
    state::{
        load_authority_state, save_authority_state, write_atomic_file, AuthorityPersistentState,
        AuthorityReviewRecord,
    },
    supervision::ActiveSupervision,
};
use crate::features::remote_bridge::BridgeResult;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub type ListenerAuditProvider =
    Arc<dyn Fn(&ReviewScope, String, u64, u16) -> BridgeResult<ListenerReport> + Send + Sync>;
pub type ReceiptSender = Arc<dyn Fn(u16, &[u8]) -> BridgeResult<()> + Send + Sync>;
pub type PolicyDriftVerifier =
    Arc<dyn Fn(&OwnerEnrollmentPayload) -> BridgeResult<()> + Send + Sync>;
pub type CutoffHook = Arc<dyn Fn(&ReviewScope, Option<u32>) + Send + Sync>;

pub struct AuthorityEngine {
    state_dir: PathBuf,
    key_pair: Ed25519KeyPair,
    public_key: [u8; 32],
    state: Mutex<AuthorityPersistentState>,
    supervisions: Mutex<HashMap<(String, u64, String), ActiveSupervision>>,
    listener_provider: ListenerAuditProvider,
    receipt_sender: ReceiptSender,
    policy_drift_verifier: PolicyDriftVerifier,
    cutoff_hook: CutoffHook,
}

impl AuthorityEngine {
    pub fn init_new(state_dir: PathBuf) -> BridgeResult<(Self, [u8; 32])> {
        #[cfg(windows)]
        let _dir = PrivateDirectory::new(
            &state_dir,
            true,
            windows::Win32::Foundation::GENERIC_READ.0
                | windows::Win32::Foundation::GENERIC_WRITE.0,
        )
        .map_err(|_| "stateUnavailable")?;
        #[cfg(not(windows))]
        fs::create_dir_all(&state_dir).map_err(|_| "stateUnavailable")?;

        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| "stateUnavailable")?;
        let key_pair =
            Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| "stateUnavailable")?;
        let public_key: [u8; 32] = key_pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| "stateUnavailable")?;

        let key_path = state_dir.join("authority.pkcs8");
        write_atomic_file(&key_path, pkcs8.as_ref())?;
        let initial = AuthorityPersistentState {
            version: 1,
            reviews: Vec::new(),
        };
        save_authority_state(&state_dir, &initial)?;
        let engine = Self::from_parts(state_dir, key_pair, public_key, initial);
        Ok((engine, public_key))
    }

    pub fn open(state_dir: PathBuf) -> BridgeResult<Self> {
        #[cfg(windows)]
        let _dir = PrivateDirectory::new(
            &state_dir,
            false,
            windows::Win32::Foundation::GENERIC_READ.0,
        )
        .map_err(|_| "stateUnavailable")?;
        let pkcs8 = fs::read(state_dir.join("authority.pkcs8")).map_err(|_| "stateUnavailable")?;
        let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| "stateUnavailable")?;
        let public_key: [u8; 32] = key_pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| "stateUnavailable")?;
        let state = load_authority_state(&state_dir)?;
        Ok(Self::from_parts(state_dir, key_pair, public_key, state))
    }

    fn from_parts(
        state_dir: PathBuf,
        key_pair: Ed25519KeyPair,
        public_key: [u8; 32],
        state: AuthorityPersistentState,
    ) -> Self {
        let listener_provider: ListenerAuditProvider = Arc::new(|_review, nonce, gen, port| {
            #[cfg(windows)]
            {
                Ok(enumerate_local_loopback_listeners(nonce, gen, port))
            }
            #[cfg(not(windows))]
            {
                let _ = (nonce, gen, port);
                Err("targetUnsupported".into())
            }
        });
        let receipt_sender: ReceiptSender = Arc::new(|remote_port, receipt| {
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), remote_port);
            let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
                .map_err(|_| "windowsForwardReceiptInvalid")?;
            let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
            stream
                .write_all(receipt)
                .map_err(|_| "windowsForwardReceiptInvalid")?;
            stream
                .shutdown(std::net::Shutdown::Write)
                .map_err(|_| "windowsForwardReceiptInvalid")?;
            Ok(())
        });
        let policy_drift_verifier: PolicyDriftVerifier = Arc::new(|_enrollment| Ok(()));
        let cutoff_hook: CutoffHook = Arc::new(|_review, _pid| {});
        Self {
            state_dir,
            key_pair,
            public_key,
            state: Mutex::new(state),
            supervisions: Mutex::new(HashMap::new()),
            listener_provider,
            receipt_sender,
            policy_drift_verifier,
            cutoff_hook,
        }
    }

    pub fn with_hooks(
        mut self,
        listener_provider: Option<ListenerAuditProvider>,
        receipt_sender: Option<ReceiptSender>,
        policy_drift_verifier: Option<PolicyDriftVerifier>,
        cutoff_hook: Option<CutoffHook>,
    ) -> Self {
        if let Some(provider) = listener_provider {
            self.listener_provider = provider;
        }
        if let Some(sender) = receipt_sender {
            self.receipt_sender = sender;
        }
        if let Some(verifier) = policy_drift_verifier {
            self.policy_drift_verifier = verifier;
        }
        if let Some(hook) = cutoff_hook {
            self.cutoff_hook = hook;
        }
        self
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public_key
    }

    pub fn enroll(&self, payload: OwnerEnrollmentPayload) -> BridgeResult<SignedEnrollmentBundle> {
        let record = sign_record(&self.key_pair, ENROLLMENT_DOMAIN, &payload)?;
        let bundle = SignedEnrollmentBundle {
            issuer_public_key_hex: hex::encode(self.public_key),
            record,
        };
        // Self-validate before persisting to authoritative state.
        let _ = EnrolledHost::verify_bundle(&bundle, &[self.public_key])?;
        let mut state = self.state.lock().map_err(|_| "stateUnavailable")?;
        if state
            .reviews
            .iter()
            .any(|item| item.enrollment.review_id == payload.review_id)
        {
            return Err("windowsForwardPolicyDenied".into());
        }
        state.reviews.push(AuthorityReviewRecord {
            enrollment: payload,
            sequence: 1,
            revoked: false,
        });
        save_authority_state(&self.state_dir, &state)?;
        Ok(bundle)
    }

    pub fn revoke(&self, review_id: &str) -> BridgeResult<u64> {
        let (scope, sequence) = {
            let mut state = self.state.lock().map_err(|_| "stateUnavailable")?;
            let entry = state
                .reviews
                .iter_mut()
                .find(|item| item.enrollment.review_id == review_id)
                .ok_or("windowsForwardPolicyUnreviewed")?;
            entry.sequence = entry.sequence.saturating_add(1);
            entry.revoked = true;
            let scope = ReviewScope {
                review: entry.enrollment.review_id.clone(),
                revision: entry.enrollment.revision,
                deployment: entry.enrollment.deployment,
            };
            let seq = entry.sequence;
            save_authority_state(&self.state_dir, &state)?;
            (scope, seq)
        };
        self.terminate_all_for_review(&scope);
        Ok(sequence)
    }

    fn terminate_all_for_review(&self, review: &ReviewScope) {
        let mut pids = Vec::new();
        if let Ok(mut map) = self.supervisions.lock() {
            for item in map.values_mut() {
                if item.review == *review && !item.terminated {
                    item.terminated = true;
                    pids.push(item.pid);
                }
            }
        }
        for pid in pids {
            (self.cutoff_hook)(review, pid);
        }
        (self.cutoff_hook)(review, None);
    }

    pub fn sweep_expired_deadlines(&self, now_unix: u64) -> usize {
        let mut expired = Vec::new();
        if let Ok(mut map) = self.supervisions.lock() {
            for item in map.values_mut() {
                if !item.terminated && now_unix >= item.deadline_unix {
                    item.terminated = true;
                    expired.push((item.review.clone(), item.pid));
                }
            }
        }
        let count = expired.len();
        for (review, pid) in expired {
            (self.cutoff_hook)(&review, pid);
        }
        count
    }

    pub fn handle_request(&self, request: AuthorityWireRequest) -> AuthorityWireResponse {
        match self.dispatch(request) {
            Ok(response) => response,
            Err(code) => AuthorityWireResponse::Error { code },
        }
    }

    fn find_review<'a>(
        state: &'a AuthorityPersistentState,
        scope: &ReviewScope,
    ) -> BridgeResult<&'a AuthorityReviewRecord> {
        state
            .reviews
            .iter()
            .find(|item| {
                item.enrollment.review_id == scope.review
                    && item.enrollment.revision == scope.revision
                    && item.enrollment.deployment == scope.deployment
            })
            .ok_or_else(|| "windowsForwardPolicyUnreviewed".into())
    }

    fn dispatch(&self, request: AuthorityWireRequest) -> BridgeResult<AuthorityWireResponse> {
        let now = unix_now();
        self.sweep_expired_deadlines(now);
        match request {
            AuthorityWireRequest::Status {
                review,
                issuer_key_hex,
                challenge_hex,
                lease_sha256_hex,
            } => {
                if decode_hex_32(&issuer_key_hex)? != self.public_key {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let challenge = decode_hex_32(&challenge_hex)?;
                let lease_sha256 = decode_hex_32(&lease_sha256_hex)?;
                let (sequence, revoked, expires) = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &review)?;
                    if !entry.revoked {
                        (self.policy_drift_verifier)(&entry.enrollment)?;
                    }
                    let expires = now
                        .saturating_add(MAX_STATUS_SECONDS)
                        .min(entry.enrollment.expires_at);
                    (entry.sequence, entry.revoked, expires)
                };
                if expires <= now {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let status = Status {
                    review,
                    sequence,
                    issued: now,
                    expires,
                    revoked,
                };
                let status_record = sign_record(&self.key_pair, STATUS_DOMAIN, &status)?;
                let proof = FreshnessProof {
                    challenge,
                    lease_sha256,
                    status_sha256: Sha256::digest(&status_record.payload).into(),
                };
                let proof_record = sign_record(&self.key_pair, FRESHNESS_DOMAIN, &proof)?;
                Ok(AuthorityWireResponse::Status(StatusResponse {
                    status: status_record,
                    proof: proof_record,
                }))
            }
            AuthorityWireRequest::IssueLease { scope, ttl_secs } => {
                let (sequence, enrollment) = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &scope.review)?;
                    if entry.revoked {
                        return Err("windowsForwardPolicyRevoked".into());
                    }
                    (entry.sequence, entry.enrollment.clone())
                };
                (self.policy_drift_verifier)(&enrollment)?;
                let expected_key = decode_hex_32(&enrollment.host_key_sha256_hex)?;
                if !enrollment.host.eq_ignore_ascii_case(&scope.host)
                    || !enrollment.account.eq_ignore_ascii_case(&scope.account)
                    || enrollment.ssh_port != scope.ssh_port
                    || expected_key != scope.host_key_sha256
                    || scope.remote_port < enrollment.remote_port_min
                    || scope.remote_port > enrollment.remote_port_max
                    || !(enrollment.valid_from..enrollment.expires_at).contains(&now)
                {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let ttl = ttl_secs.clamp(1, MAX_LEASE_SECONDS);
                let expires = now.saturating_add(ttl).min(enrollment.expires_at);
                if expires <= now {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let lease = Lease {
                    scope,
                    gateway_ports: enrollment.gateway_ports,
                    issued: now,
                    expires,
                    changes_blocked_until: expires,
                    minimum_status_sequence: sequence,
                };
                let record = sign_record(&self.key_pair, LEASE_DOMAIN, &lease)?;
                Ok(AuthorityWireResponse::Lease(record))
            }
            AuthorityWireRequest::ListenerAudit {
                review,
                nonce_hex,
                generation,
                port,
            } => {
                let enrollment = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &review)?;
                    if entry.revoked {
                        return Err("windowsForwardPolicyRevoked".into());
                    }
                    entry.enrollment.clone()
                };
                if port < enrollment.remote_port_min || port > enrollment.remote_port_max {
                    return Err("invalidPort".into());
                }
                let report = (self.listener_provider)(&review, nonce_hex, generation, port)?;
                let record = sign_record(&self.key_pair, LISTENER_AUDIT_DOMAIN, &report)?;
                Ok(AuthorityWireResponse::ListenerAudit(record))
            }
            AuthorityWireRequest::SendReceipt {
                review,
                remote_port,
                receipt_hex,
            } => {
                let enrollment = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &review)?;
                    if entry.revoked {
                        return Err("windowsForwardPolicyRevoked".into());
                    }
                    entry.enrollment.clone()
                };
                if remote_port < enrollment.remote_port_min
                    || remote_port > enrollment.remote_port_max
                {
                    return Err("invalidPort".into());
                }
                let receipt =
                    hex::decode(&receipt_hex).map_err(|_| "windowsForwardReceiptInvalid")?;
                if receipt.is_empty() || receipt.len() > 256 {
                    return Err("windowsForwardReceiptInvalid".into());
                }
                (self.receipt_sender)(remote_port, &receipt)?;
                Ok(AuthorityWireResponse::ReceiptSent { delivered: true })
            }
            AuthorityWireRequest::RegisterShell {
                review,
                generation,
                attempt_hex,
                shell,
                deadline_unix,
                pid,
            } => {
                let enrollment = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &review)?;
                    if entry.revoked {
                        return Err("windowsForwardPolicyRevoked".into());
                    }
                    entry.enrollment.clone()
                };
                let capped_deadline = deadline_unix
                    .min(enrollment.expires_at)
                    .min(now.saturating_add(MAX_LEASE_SECONDS));
                if capped_deadline <= now {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let key = (review.review.clone(), generation, attempt_hex.clone());
                self.supervisions
                    .lock()
                    .map_err(|_| "stateUnavailable")?
                    .insert(
                        key,
                        ActiveSupervision {
                            review: review.clone(),
                            generation,
                            attempt_hex: attempt_hex.clone(),
                            shell: shell.clone(),
                            deadline_unix: capped_deadline,
                            pid,
                            terminated: false,
                        },
                    );
                let receipt = ShellSupervisionReceipt {
                    version: 1,
                    review,
                    generation,
                    attempt_hex,
                    shell,
                    deadline_unix: capped_deadline,
                    supervised_pid: pid,
                    terminated: false,
                };
                let record = sign_record(&self.key_pair, SHELL_SUPERVISION_DOMAIN, &receipt)?;
                Ok(AuthorityWireResponse::ShellSupervision(record))
            }
            AuthorityWireRequest::TerminateShell {
                review,
                generation,
                attempt_hex,
            } => {
                let key = (review.review.clone(), generation, attempt_hex.clone());
                let (shell, pid, deadline_unix) = {
                    let mut map = self.supervisions.lock().map_err(|_| "stateUnavailable")?;
                    let item = map
                        .get_mut(&key)
                        .ok_or("windowsManagedTerminalCleanupIncomplete")?;
                    item.terminated = true;
                    (item.shell.clone(), item.pid, item.deadline_unix)
                };
                (self.cutoff_hook)(&review, pid);
                let receipt = ShellSupervisionReceipt {
                    version: 1,
                    review,
                    generation,
                    attempt_hex,
                    shell,
                    deadline_unix,
                    supervised_pid: pid,
                    terminated: true,
                };
                let record = sign_record(&self.key_pair, SHELL_SUPERVISION_DOMAIN, &receipt)?;
                Ok(AuthorityWireResponse::ShellSupervision(record))
            }
        }
    }
}

pub struct AuthorityServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    engine: Arc<AuthorityEngine>,
    accept_thread: Option<JoinHandle<()>>,
    watchdog_thread: Option<JoinHandle<()>>,
}

impl AuthorityServer {
    pub fn start(bind: SocketAddr, engine: Arc<AuthorityEngine>) -> BridgeResult<Self> {
        let listener = TcpListener::bind(bind).map_err(|_| "windowsAuthorityUnavailable")?;
        let addr = listener
            .local_addr()
            .map_err(|_| "windowsAuthorityUnavailable")?;
        listener
            .set_nonblocking(true)
            .map_err(|_| "windowsAuthorityUnavailable")?;
        let stop = Arc::new(AtomicBool::new(false));

        let accept_stop = Arc::clone(&stop);
        let accept_engine = Arc::clone(&engine);
        let accept_thread = thread::Builder::new()
            .name("routespan-win-authority-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            let req_engine = Arc::clone(&accept_engine);
                            let _ = thread::Builder::new()
                                .name("routespan-win-authority-conn".into())
                                .spawn(move || {
                                    if let Ok(frame) = read_frame(&mut stream) {
                                        let response =
                                            match serde_json::from_slice::<AuthorityWireRequest>(
                                                &frame,
                                            ) {
                                                Ok(request) => req_engine.handle_request(request),
                                                Err(_) => AuthorityWireResponse::Error {
                                                    code: "invalidRequest".into(),
                                                },
                                            };
                                        if let Ok(bytes) = serde_json::to_vec(&response) {
                                            let _ = write_frame(&mut stream, &bytes);
                                        }
                                    }
                                });
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|_| "windowsAuthorityUnavailable")?;

        let wd_stop = Arc::clone(&stop);
        let wd_engine = Arc::clone(&engine);
        let watchdog_thread = thread::Builder::new()
            .name("routespan-win-authority-watchdog".into())
            .spawn(move || {
                while !wd_stop.load(Ordering::Acquire) {
                    let _ = wd_engine.sweep_expired_deadlines(unix_now());
                    thread::sleep(Duration::from_millis(200));
                }
            })
            .map_err(|_| "windowsAuthorityUnavailable")?;

        Ok(Self {
            addr,
            stop,
            engine,
            accept_thread: Some(accept_thread),
            watchdog_thread: Some(watchdog_thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn engine(&self) -> &Arc<AuthorityEngine> {
        &self.engine
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.watchdog_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AuthorityServer {
    fn drop(&mut self) {
        self.stop();
    }
}
