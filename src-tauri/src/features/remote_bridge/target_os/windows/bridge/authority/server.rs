//! Deployable single-device owner authority engine, real OS policy drift
//! enforcement, authenticated request dispatch, real Win32 Job supervision,
//! owner-only local admin IPC, and bounded TCP wire server (C-F01–C-F04).

use super::super::{
    remote_terminal::RemoteWindowsShell,
    safety::{
        policy::{
            lifecycle::{FreshnessProof, StatusResponse, FRESHNESS_DOMAIN},
            Lease, ReviewScope, Status, LEASE_DOMAIN, MAX_LEASE_SECONDS, MAX_STATUS_SECONDS,
            STATUS_DOMAIN,
        },
        ListenerReport,
    },
};
#[cfg(windows)]
use super::policy::{enumerate_local_loopback_listeners, verify_production_sshd_policy_drift};
use super::{
    protocol::{
        decode_hex_32, read_frame_deadline, sign_record, unix_now, verify_privileged_proof,
        write_frame, AdminWireRequest, AdminWireResponse, AuthorityWireRequest,
        AuthorityWireResponse, EnrolledHost, OwnerEnrollmentPayload, PrivilegedWireOp,
        SignedEnrollmentBundle, ENROLLMENT_DOMAIN, LISTENER_AUDIT_DOMAIN, PROTOCOL_VERSION,
        SHELL_SUPERVISION_DOMAIN,
    },
    state::{
        constant_time_eq, AdminEndpointDescriptor, AuthorityPersistentState, AuthorityReviewRecord,
        AuthorityStateStore, OpenStateError,
    },
    supervision::{SupervisionManager, TerminationOutcome},
};
use crate::features::{proxy::ProxyProtocol, remote_bridge::BridgeResult};
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_CONCURRENT_CONNECTIONS: usize = 16;
const CONNECTION_IO_BUDGET: Duration = Duration::from_secs(5);
const POLICY_CACHE_TTL: Duration = Duration::from_secs(3);
const MAX_REPLAY_NONCES: usize = 4096;
const REVOKE_TERMINATION_BUDGET: Duration = Duration::from_secs(3);

pub type ListenerAuditProvider =
    Arc<dyn Fn(&ReviewScope, String, u64, u16) -> BridgeResult<ListenerReport> + Send + Sync>;
pub type ReceiptSender = Arc<dyn Fn(u16, &[u8]) -> BridgeResult<()> + Send + Sync>;
pub type PolicyDriftVerifier =
    Arc<dyn Fn(&OwnerEnrollmentPayload) -> BridgeResult<()> + Send + Sync>;

pub(super) struct RevokeOutcome {
    pub sequence: u64,
    pub persisted: bool,
    pub termination_outcome: String,
}

#[derive(Default)]
struct ReplayCache {
    seen: HashMap<(String, String), u64>,
}

impl ReplayCache {
    fn check_and_record(
        &mut self,
        review_id: &str,
        nonce_hex: &str,
        expires_unix: u64,
        now: u64,
    ) -> BridgeResult<()> {
        self.seen.retain(|_, exp| *exp >= now);
        let key = (review_id.to_owned(), nonce_hex.to_owned());
        if self.seen.contains_key(&key) {
            return Err("windowsAuthorityReplay".into());
        }
        if self.seen.len() >= MAX_REPLAY_NONCES {
            return Err("windowsAuthorityBusy".into());
        }
        self.seen.insert(key, expires_unix);
        Ok(())
    }
}

pub struct AuthorityEngine {
    state_store: Mutex<AuthorityStateStore>,
    key_pair: Ed25519KeyPair,
    public_key: [u8; 32],
    state: Mutex<AuthorityPersistentState>,
    supervision: SupervisionManager,
    replay_cache: Mutex<ReplayCache>,
    policy_cache: Mutex<HashMap<String, Instant>>,
    listener_provider: ListenerAuditProvider,
    receipt_sender: ReceiptSender,
    policy_drift_verifier: PolicyDriftVerifier,
    #[cfg(test)]
    uses_custom_policy_verifier: bool,
}

impl AuthorityEngine {
    /// Production constructor: creates a new protected state directory and
    /// binds REAL Windows OS `sshd` policy drift enforcement and REAL Win32
    /// Job-owned process supervision (ZERO empty/no-op callbacks, C-F01).
    pub fn init_new(state_dir: PathBuf) -> BridgeResult<(Self, [u8; 32])> {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| "stateUnavailable")?;
        let key_pair =
            Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| "stateUnavailable")?;
        let public_key: [u8; 32] = key_pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| "stateUnavailable")?;
        let (state_store, initial) = AuthorityStateStore::init_new(&state_dir, pkcs8.as_ref())?;
        let engine = Self::from_parts(state_store, key_pair, public_key, initial);
        Ok((engine, public_key))
    }

    pub(super) fn try_open_exclusive(state_dir: PathBuf) -> Result<Self, OpenStateError> {
        let (state_store, pkcs8, state) = AuthorityStateStore::open_exclusive(&state_dir)?;
        let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8)
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        let public_key: [u8; 32] = key_pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| OpenStateError::Failed("stateUnavailable".into()))?;
        Ok(Self::from_parts(state_store, key_pair, public_key, state))
    }

    /// Production constructor: opens an existing protected state directory
    /// with exclusive lock, REAL Windows OS `sshd` policy drift enforcement,
    /// and REAL Win32 Job-owned process supervision (C-F01 + C-F02 + C-F04).
    pub fn open(state_dir: PathBuf) -> BridgeResult<Self> {
        Self::try_open_exclusive(state_dir).map_err(OpenStateError::into_code)
    }

    fn from_parts(
        state_store: AuthorityStateStore,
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
        // C-F01: Production ALWAYS uses real OS `sshd` service/binary/config
        // drift inspection (never `Ok(())`). Fails closed on missing sshd,
        // insufficient privileges, stopped service, or drifted effective policy.
        let policy_drift_verifier: PolicyDriftVerifier = Arc::new(|enrollment| {
            #[cfg(windows)]
            {
                verify_production_sshd_policy_drift(enrollment)
            }
            #[cfg(not(windows))]
            {
                let _ = enrollment;
                Err("targetUnsupported".into())
            }
        });
        Self {
            state_store: Mutex::new(state_store),
            key_pair,
            public_key,
            state: Mutex::new(state),
            supervision: SupervisionManager::new(),
            replay_cache: Mutex::new(ReplayCache::default()),
            policy_cache: Mutex::new(HashMap::new()),
            listener_provider,
            receipt_sender,
            policy_drift_verifier,
            #[cfg(test)]
            uses_custom_policy_verifier: false,
        }
    }

    /// Test-only hook injector strictly gated behind `#[cfg(test)]` so
    /// production binaries (`routespan-win-authority` and `proxyenv`) can NEVER
    /// substitute empty or mock callbacks (C-F01).
    #[cfg(test)]
    pub fn with_test_hooks(
        mut self,
        listener_provider: Option<ListenerAuditProvider>,
        receipt_sender: Option<ReceiptSender>,
        policy_drift_verifier: Option<PolicyDriftVerifier>,
    ) -> Self {
        if let Some(provider) = listener_provider {
            self.listener_provider = provider;
        }
        if let Some(sender) = receipt_sender {
            self.receipt_sender = sender;
        }
        if let Some(verifier) = policy_drift_verifier {
            self.policy_drift_verifier = verifier;
            self.uses_custom_policy_verifier = true;
        }
        self
    }

    #[cfg(all(windows, test))]
    pub(in super::super) fn with_private_dir<R>(
        &self,
        f: impl FnOnce(&super::super::safety::local_files::PrivateDirectory) -> R,
    ) -> R {
        let guard = self.state_store.lock().expect("state store lock");
        f(guard.private_directory())
    }

    #[cfg(test)]
    pub(in super::super) fn supervision(&self) -> &SupervisionManager {
        &self.supervision
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public_key
    }

    /// Checks policy drift OUTSIDE the `state` mutex with a short bounded cache
    /// (`POLICY_CACHE_TTL`). Any drift error clears the cache entry and
    /// immediately cuts off supervised processes for that review.
    fn check_policy_drift(&self, enrollment: &OwnerEnrollmentPayload) -> BridgeResult<()> {
        let cache_key = format!(
            "{}:{}:{}",
            enrollment.review_id, enrollment.revision, enrollment.deployment
        );
        #[cfg(test)]
        let use_cache = !self.uses_custom_policy_verifier;
        #[cfg(not(test))]
        let use_cache = true;
        if use_cache {
            if let Ok(cache) = self.policy_cache.lock() {
                if cache
                    .get(&cache_key)
                    .is_some_and(|checked_at| checked_at.elapsed() < POLICY_CACHE_TTL)
                {
                    return Ok(());
                }
            }
        }
        match (self.policy_drift_verifier)(enrollment) {
            Ok(()) => {
                if use_cache {
                    if let Ok(mut cache) = self.policy_cache.lock() {
                        cache.insert(cache_key, Instant::now());
                    }
                }
                Ok(())
            }
            Err(code) => {
                if let Ok(mut cache) = self.policy_cache.lock() {
                    cache.remove(&cache_key);
                }
                let scope = ReviewScope {
                    review: enrollment.review_id.clone(),
                    revision: enrollment.revision,
                    deployment: enrollment.deployment,
                };
                let _ = self
                    .supervision
                    .terminate_all_for_review(&scope, Instant::now() + REVOKE_TERMINATION_BUDGET);
                Err(code)
            }
        }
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
        let mut next = state.clone();
        next.reviews.push(AuthorityReviewRecord {
            enrollment: payload,
            sequence: 1,
            revoked: false,
        });
        self.state_store
            .lock()
            .map_err(|_| "stateUnavailable")?
            .save_state(&next)?;
        *state = next;
        Ok(bundle)
    }

    pub fn revoke(&self, review_id: &str) -> BridgeResult<u64> {
        self.revoke_with_outcome(review_id)
            .map(|outcome| outcome.sequence)
    }

    pub(super) fn revoke_with_outcome(&self, review_id: &str) -> BridgeResult<RevokeOutcome> {
        let (scope, sequence) = {
            let mut state = self.state.lock().map_err(|_| "stateUnavailable")?;
            let mut next = state.clone();
            let entry = next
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
            self.state_store
                .lock()
                .map_err(|_| "stateUnavailable")?
                .save_state(&next)?;
            *state = next;
            (scope, seq)
        };
        if let Ok(mut cache) = self.policy_cache.lock() {
            cache.clear();
        }
        let outcome = self
            .supervision
            .terminate_all_for_review(&scope, Instant::now() + REVOKE_TERMINATION_BUDGET);
        Ok(RevokeOutcome {
            sequence,
            persisted: true,
            termination_outcome: outcome.status_label().into(),
        })
    }

    pub fn sweep_expired_deadlines(&self, now_unix: u64) -> usize {
        self.supervision.sweep_expired_deadlines(now_unix)
    }

    pub fn handle_request(&self, request: AuthorityWireRequest) -> AuthorityWireResponse {
        match self.dispatch(request) {
            Ok(response) => response,
            Err(code) => AuthorityWireResponse::Error { code },
        }
    }

    fn handle_admin_request(
        &self,
        expected_token_hex: &str,
        request: AdminWireRequest,
    ) -> AdminWireResponse {
        match request {
            AdminWireRequest::Revoke {
                version,
                token_hex,
                review_id,
            } => {
                if version != 1
                    || !constant_time_eq(token_hex.as_bytes(), expected_token_hex.as_bytes())
                {
                    return AdminWireResponse::Error {
                        code: "windowsAuthorityUnauthorized".into(),
                    };
                }
                match self.revoke_with_outcome(&review_id) {
                    Ok(outcome) => AdminWireResponse::Revoked {
                        review_id,
                        sequence: outcome.sequence,
                        persisted: outcome.persisted,
                        termination_outcome: outcome.termination_outcome,
                    },
                    Err(code) => AdminWireResponse::Error { code },
                }
            }
            AdminWireRequest::Enroll {
                version,
                token_hex,
                payload,
            } => {
                if version != 1
                    || !constant_time_eq(token_hex.as_bytes(), expected_token_hex.as_bytes())
                {
                    return AdminWireResponse::Error {
                        code: "windowsAuthorityUnauthorized".into(),
                    };
                }
                match self.enroll(*payload) {
                    Ok(bundle) => AdminWireResponse::Enrolled { bundle },
                    Err(code) => AdminWireResponse::Error { code },
                }
            }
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
                version,
                review,
                issuer_key_hex,
                challenge_hex,
                lease_sha256_hex,
            } => {
                if version != PROTOCOL_VERSION {
                    return Err("windowsAuthorityProtocolMismatch".into());
                }
                if decode_hex_32(&issuer_key_hex)? != self.public_key {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let challenge = decode_hex_32(&challenge_hex)?;
                let lease_sha256 = decode_hex_32(&lease_sha256_hex)?;
                let (enrollment, initial_revoked) = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &review)?;
                    (entry.enrollment.clone(), entry.revoked)
                };
                // Check policy drift OUTSIDE the state mutex!
                if !initial_revoked {
                    self.check_policy_drift(&enrollment)?;
                }
                // Re-read authoritative state AFTER drift check so concurrent
                // revocation linearizes strictly ahead of status signing.
                let (sequence, revoked, expires) = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &review)?;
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
            AuthorityWireRequest::Authenticated { proof, op } => {
                // Step 1: Authorize caller identity, review scope, generation,
                // purpose, payload digest, expiry window, and anti-replay nonce
                // BEFORE performing ANY side effect (C-F03).
                let op_review = op.review().clone();
                let (enrollment, revoked) = {
                    let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let entry = Self::find_review(&state, &op_review)?;
                    (entry.enrollment.clone(), entry.revoked)
                };
                let expected_client_key = decode_hex_32(&enrollment.client_public_key_hex)
                    .map_err(|_| "windowsAuthorityUnauthorized")?;
                verify_privileged_proof(&proof, &op, &expected_client_key, now)?;
                self.replay_cache
                    .lock()
                    .map_err(|_| "stateUnavailable")?
                    .check_and_record(
                        &op_review.review,
                        &proof.nonce_hex,
                        proof.expires_unix,
                        now,
                    )?;

                // Step 2: Execute verified privileged operation.
                self.dispatch_privileged(*op, enrollment, revoked, now)
            }
        }
    }

    fn dispatch_privileged(
        &self,
        op: PrivilegedWireOp,
        enrollment: OwnerEnrollmentPayload,
        revoked: bool,
        now: u64,
    ) -> BridgeResult<AuthorityWireResponse> {
        match op {
            PrivilegedWireOp::IssueLease { scope, ttl_secs } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                self.check_policy_drift(&enrollment)?;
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
                // Linearize final revocation + sequence check under state mutex.
                let state = self.state.lock().map_err(|_| "stateUnavailable")?;
                let entry = Self::find_review(&state, &scope.review)?;
                if entry.revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                let lease = Lease {
                    scope,
                    gateway_ports: entry.enrollment.gateway_ports.clone(),
                    issued: now,
                    expires,
                    changes_blocked_until: expires,
                    minimum_status_sequence: entry.sequence,
                };
                let record = sign_record(&self.key_pair, LEASE_DOMAIN, &lease)?;
                Ok(AuthorityWireResponse::Lease(record))
            }
            PrivilegedWireOp::ListenerAudit {
                review,
                nonce_hex,
                generation,
                port,
            } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                if port < enrollment.remote_port_min || port > enrollment.remote_port_max {
                    return Err("invalidPort".into());
                }
                self.check_policy_drift(&enrollment)?;
                let report = (self.listener_provider)(&review, nonce_hex, generation, port)?;
                let record = sign_record(&self.key_pair, LISTENER_AUDIT_DOMAIN, &report)?;
                Ok(AuthorityWireResponse::ListenerAudit(record))
            }
            PrivilegedWireOp::SendReceipt {
                review: _,
                generation: _,
                remote_port,
                receipt_hex,
            } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                if remote_port < enrollment.remote_port_min
                    || remote_port > enrollment.remote_port_max
                {
                    return Err("invalidPort".into());
                }
                self.check_policy_drift(&enrollment)?;
                let receipt =
                    hex::decode(&receipt_hex).map_err(|_| "windowsForwardReceiptInvalid")?;
                if receipt.is_empty() || receipt.len() > 256 {
                    return Err("windowsForwardReceiptInvalid".into());
                }
                (self.receipt_sender)(remote_port, &receipt)?;
                Ok(AuthorityWireResponse::ReceiptSent { delivered: true })
            }
            PrivilegedWireOp::RegisterShell { .. } => {
                // C-F03: Never accept arbitrary caller-supplied PIDs or unowned
                // external shell claims to fabricate a ShellSupervisionReceipt!
                Err("windowsSupervisionOwnershipRequired".into())
            }
            PrivilegedWireOp::SpawnSupervisedShell {
                review,
                generation,
                attempt_hex,
                shell,
                remote_port,
                protocol,
                working_dir,
                deadline_unix,
            } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                if remote_port < enrollment.remote_port_min
                    || remote_port > enrollment.remote_port_max
                {
                    return Err("invalidPort".into());
                }
                self.check_policy_drift(&enrollment)?;
                let capped_deadline = deadline_unix
                    .min(enrollment.expires_at)
                    .min(now.saturating_add(MAX_LEASE_SECONDS));
                if capped_deadline <= now {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let parsed_shell =
                    RemoteWindowsShell::parse(&shell).ok_or("windowsTerminalShellUnsupported")?;
                let parsed_protocol = match protocol.to_ascii_lowercase().as_str() {
                    "http" => ProxyProtocol::Http,
                    "socks5" => ProxyProtocol::Socks5,
                    "mixed" => ProxyProtocol::Mixed,
                    _ => return Err("invalidRequest".into()),
                };
                let receipt = self.supervision.spawn_owned_shell(
                    review,
                    generation,
                    attempt_hex,
                    parsed_shell,
                    remote_port,
                    parsed_protocol,
                    working_dir.as_deref(),
                    capped_deadline,
                )?;
                let record = sign_record(&self.key_pair, SHELL_SUPERVISION_DOMAIN, &receipt)?;
                Ok(AuthorityWireResponse::ShellSupervision(record))
            }
            PrivilegedWireOp::TerminateShell {
                review,
                generation,
                attempt_hex,
            } => {
                // C-F03: Execute real Job termination FIRST and ONLY sign
                // `terminated: true` after verified `process_exited && job_empty`.
                let (receipt_opt, outcome) = self.supervision.terminate_attempt(
                    &review,
                    generation,
                    &attempt_hex,
                    Instant::now() + REVOKE_TERMINATION_BUDGET,
                )?;
                match (receipt_opt, outcome) {
                    (Some(receipt), TerminationOutcome::Terminated { .. }) => {
                        let record =
                            sign_record(&self.key_pair, SHELL_SUPERVISION_DOMAIN, &receipt)?;
                        Ok(AuthorityWireResponse::ShellSupervision(record))
                    }
                    _ => Err("windowsManagedTerminalCleanupIncomplete".into()),
                }
            }
        }
    }
}

struct ActiveConnSlot {
    counter: Arc<AtomicUsize>,
}

impl ActiveConnSlot {
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= MAX_CONCURRENT_CONNECTIONS {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    })
                }
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for ActiveConnSlot {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct AuthorityServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    engine: Arc<AuthorityEngine>,
    accept_thread: Option<JoinHandle<()>>,
    admin_thread: Option<JoinHandle<()>>,
    watchdog_thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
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

        let admin_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .map_err(|_| "windowsAuthorityUnavailable")?;
        let admin_addr = admin_listener
            .local_addr()
            .map_err(|_| "windowsAuthorityUnavailable")?;
        admin_listener
            .set_nonblocking(true)
            .map_err(|_| "windowsAuthorityUnavailable")?;
        let mut admin_token = [0u8; 32];
        getrandom::fill(&mut admin_token).map_err(|_| "stateUnavailable")?;
        let admin_token_hex = hex::encode(admin_token);
        #[cfg(windows)]
        engine
            .state_store
            .lock()
            .map_err(|_| "stateUnavailable")?
            .write_admin_endpoint(&AdminEndpointDescriptor {
                version: 1,
                addr: admin_addr.to_string(),
                pid: std::process::id(),
                token_hex: admin_token_hex.clone(),
            })?;

        let stop = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let workers = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_engine = Arc::clone(&engine);
        let accept_conns = Arc::clone(&active_conns);
        let accept_workers = Arc::clone(&workers);
        let accept_thread = thread::Builder::new()
            .name("routespan-win-authority-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let Some(slot) = ActiveConnSlot::try_acquire(&accept_conns) else {
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                                if let Ok(bytes) =
                                    serde_json::to_vec(&AuthorityWireResponse::Error {
                                        code: "windowsAuthorityBusy".into(),
                                    })
                                {
                                    let _ = write_frame(&mut stream, &bytes);
                                }
                                continue;
                            };
                            let _ = stream.set_nonblocking(false);
                            let req_engine = Arc::clone(&accept_engine);
                            if let Ok(handle) = thread::Builder::new()
                                .name("routespan-win-authority-conn".into())
                                .spawn(move || {
                                    let _slot = slot;
                                    let deadline = Instant::now() + CONNECTION_IO_BUDGET;
                                    if let Ok(frame) = read_frame_deadline(&mut stream, deadline) {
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
                                            if let Some(remaining) =
                                                deadline.checked_duration_since(Instant::now())
                                            {
                                                let _ = stream.set_write_timeout(Some(remaining));
                                                let _ = write_frame(&mut stream, &bytes);
                                            }
                                        }
                                    }
                                })
                            {
                                if let Ok(mut list) = accept_workers.lock() {
                                    list.retain(|item| !item.is_finished());
                                    list.push(handle);
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|_| "windowsAuthorityUnavailable")?;

        let admin_stop = Arc::clone(&stop);
        let admin_engine = Arc::clone(&engine);
        let admin_thread = thread::Builder::new()
            .name("routespan-win-authority-admin".into())
            .spawn(move || {
                while !admin_stop.load(Ordering::Acquire) {
                    match admin_listener.accept() {
                        Ok((mut stream, peer)) => {
                            if !peer.ip().is_loopback() {
                                continue;
                            }
                            let _ = stream.set_nonblocking(false);
                            let deadline = Instant::now() + CONNECTION_IO_BUDGET;
                            if let Ok(frame) = read_frame_deadline(&mut stream, deadline) {
                                let response =
                                    match serde_json::from_slice::<AdminWireRequest>(&frame) {
                                        Ok(request) => admin_engine
                                            .handle_admin_request(&admin_token_hex, request),
                                        Err(_) => AdminWireResponse::Error {
                                            code: "invalidRequest".into(),
                                        },
                                    };
                                if let Ok(bytes) = serde_json::to_vec(&response) {
                                    if let Some(remaining) =
                                        deadline.checked_duration_since(Instant::now())
                                    {
                                        let _ = stream.set_write_timeout(Some(remaining));
                                        let _ = write_frame(&mut stream, &bytes);
                                    }
                                }
                            }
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
            admin_thread: Some(admin_thread),
            watchdog_thread: Some(watchdog_thread),
            workers,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.admin_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.watchdog_thread.take() {
            let _ = handle.join();
        }
        if let Ok(mut list) = self.workers.lock() {
            for handle in list.drain(..) {
                let _ = handle.join();
            }
        }
        self.engine
            .supervision
            .terminate_all_on_shutdown(Instant::now() + REVOKE_TERMINATION_BUDGET);
        #[cfg(windows)]
        if let Ok(store) = self.engine.state_store.lock() {
            store.clear_admin_endpoint();
        }
    }
}

impl Drop for AuthorityServer {
    fn drop(&mut self) {
        self.stop();
    }
}
