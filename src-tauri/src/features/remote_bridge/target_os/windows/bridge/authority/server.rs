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
use super::policy::SshSourceContextEvidence;
#[cfg(windows)]
use super::policy::{enumerate_local_loopback_listeners, verify_production_sshd_policy_drift};
use super::source_context::AttestedSourceCache;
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
use crate::features::{
    proxy::ProxyProtocol,
    remote_bridge::{
        recovery::target_finalize::{
            FinalizeAcceptanceReceipt, FinalizeItemReceipt, FinalizeReceiptStatus,
            OneShotFinalizePlan, TargetFinalizeAction, TargetFinalizeInspectItemResult,
            TargetFinalizeInspectReply, TargetFinalizeInspectRequestItem, FINALIZE_PLAN_VERSION,
            MAX_FINALIZE_PLAN_TTL_SECS, TARGET_FINALIZE_INSPECT_DOMAIN,
            TARGET_FINALIZE_RECEIPT_DOMAIN,
        },
        BridgeResult,
    },
};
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
pub type PolicyDriftVerifier = Arc<
    dyn Fn(&OwnerEnrollmentPayload, u64, &SshSourceContextEvidence) -> BridgeResult<()>
        + Send
        + Sync,
>;
pub type SshSourceContextProvider =
    Arc<dyn Fn(&OwnerEnrollmentPayload, u64) -> SshSourceContextEvidence + Send + Sync>;
pub type TargetFinalizeInspector = Arc<
    dyn Fn(&[TargetFinalizeInspectRequestItem], u64) -> BridgeResult<TargetFinalizeInspectReply>
        + Send
        + Sync,
>;
pub type TargetFinalizeExecutor = Arc<
    dyn Fn(
            &OneShotFinalizePlan,
            u64,
        ) -> BridgeResult<(FinalizeReceiptStatus, Vec<FinalizeItemReceipt>)>
        + Send
        + Sync,
>;

/// Complete composite key for short-lived effective `sshd` policy cache (C-R05).
/// Prevents cross-reuse across different source addresses, target addresses,
/// accounts, SSH ports, service instances, config digests, generations, or leases.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PolicyCacheKey {
    review_id: String,
    revision: u64,
    deployment: u64,
    account: String,
    ssh_port: u16,
    target_addr: String,
    source_addr: String,
    service_instance_id: String,
    sshd_config_digest: String,
    generation: u64,
    lease_binding: String,
}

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
    policy_cache: Mutex<HashMap<PolicyCacheKey, Instant>>,
    attested_sources: Arc<Mutex<AttestedSourceCache>>,
    listener_provider: ListenerAuditProvider,
    receipt_sender: ReceiptSender,
    policy_drift_verifier: PolicyDriftVerifier,
    source_context_provider: SshSourceContextProvider,
    finalize_inspector: TargetFinalizeInspector,
    finalize_executor: TargetFinalizeExecutor,
    finalize_consumed_nonces: Mutex<std::collections::HashSet<String>>,
    finalize_tasks: Arc<Mutex<HashMap<String, FinalizeAcceptanceReceipt>>>,
    #[cfg(test)]
    policy_cache_enabled: bool,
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
        // C-F01 + C-R05: Production ALWAYS uses real OS `sshd` service/binary/config
        // drift inspection bound to a server-verified SSH connection context (never
        // `Ok(())` and never hardcoded `"127.0.0.1"`). Fails closed when server-side
        // actual SSH peer context cannot be proven.
        let policy_drift_verifier: PolicyDriftVerifier =
            Arc::new(|enrollment, generation, source_context| {
                #[cfg(windows)]
                {
                    verify_production_sshd_policy_drift(enrollment, generation, source_context)
                }
                #[cfg(not(windows))]
                {
                    let _ = (enrollment, generation, source_context);
                    Err("targetUnsupported".into())
                }
            });
        let attested_sources = Arc::new(Mutex::new(AttestedSourceCache::default()));
        let attested_for_provider = Arc::clone(&attested_sources);
        // DF-D (R05 / F28 / F29): Production source context provider tries real
        // read-only Scheme A1 OS corroboration FIRST, then falls back ONLY to
        // live-service-instance-bound Scheme A2 admin attestation when explicitly
        // attested for the running sshd instance. Always fails closed when unverified.
        let source_context_provider: SshSourceContextProvider =
            Arc::new(move |enrollment, generation| {
                let now = unix_now();
                #[cfg(windows)]
                {
                    let a1 = super::source_context::collect_live_windows_openssh_source_context(
                        enrollment, generation, now,
                    );
                    if matches!(a1, SshSourceContextEvidence::Verified(_)) {
                        return a1;
                    }
                    let live_instance =
                        super::source_context::query_live_sshd_service_instance_id();
                    let Ok(mut cache) = attested_for_provider.lock() else {
                        return SshSourceContextEvidence::Unverified {
                            reason: "attested_source_cache_unavailable",
                        };
                    };
                    cache.lookup_with_live_instance(
                        enrollment,
                        generation,
                        live_instance.as_deref(),
                        now,
                    )
                }
                #[cfg(not(windows))]
                {
                    let Ok(mut cache) = attested_for_provider.lock() else {
                        return SshSourceContextEvidence::Unverified {
                            reason: "attested_source_cache_unavailable",
                        };
                    };
                    cache.lookup(enrollment, generation, now)
                }
            });
        let finalize_tasks: Arc<Mutex<HashMap<String, FinalizeAcceptanceReceipt>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let finalize_inspector: TargetFinalizeInspector = Arc::new(|items, now| {
            #[cfg(windows)]
            {
                inspect_production_windows_finalize_resources(items, now)
            }
            #[cfg(not(windows))]
            {
                let _ = (items, now);
                Err("targetUnsupported".into())
            }
        });
        let finalize_executor: TargetFinalizeExecutor = Arc::new(|plan, now| {
            #[cfg(windows)]
            {
                execute_production_windows_finalize_plan(plan, now)
            }
            #[cfg(not(windows))]
            {
                let _ = (plan, now);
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
            attested_sources,
            listener_provider,
            receipt_sender,
            policy_drift_verifier,
            source_context_provider,
            finalize_inspector,
            finalize_executor,
            finalize_consumed_nonces: Mutex::new(std::collections::HashSet::new()),
            finalize_tasks,
            #[cfg(test)]
            policy_cache_enabled: true,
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
            self.policy_cache_enabled = false;
        }
        self
    }

    #[cfg(test)]
    pub fn with_test_source_context_provider(
        mut self,
        provider: SshSourceContextProvider,
        enable_policy_cache: bool,
    ) -> Self {
        self.source_context_provider = provider;
        self.policy_cache_enabled = enable_policy_cache;
        self
    }

    #[cfg(test)]
    pub fn with_test_finalize_hooks(
        mut self,
        inspector: Option<TargetFinalizeInspector>,
        executor: Option<TargetFinalizeExecutor>,
    ) -> Self {
        if let Some(inspector) = inspector {
            self.finalize_inspector = inspector;
        }
        if let Some(executor) = executor {
            self.finalize_executor = executor;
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
    /// (`POLICY_CACHE_TTL`) strictly keyed by verified server-side connection
    /// context `(review, account, ssh_port, target_addr, source_addr,
    /// service_instance_id, sshd_config_digest, generation, lease_binding)`.
    /// Unverified source contexts NEVER hit or populate the cache (C-R05).
    fn check_policy_drift(
        &self,
        enrollment: &OwnerEnrollmentPayload,
        generation: u64,
        lease_binding: &str,
    ) -> BridgeResult<()> {
        let source_context = (self.source_context_provider)(enrollment, generation);
        let cache_key = match &source_context {
            SshSourceContextEvidence::Verified(ctx) => {
                if let Err(code) = ctx.validate_for_enrollment(enrollment, generation) {
                    self.invalidate_policy_cache_and_supervision(enrollment);
                    return Err(code);
                }
                Some(PolicyCacheKey {
                    review_id: enrollment.review_id.clone(),
                    revision: enrollment.revision,
                    deployment: enrollment.deployment,
                    account: ctx.account.to_ascii_lowercase(),
                    ssh_port: ctx.ssh_port,
                    target_addr: ctx.target_addr.to_ascii_lowercase(),
                    source_addr: ctx.source_addr.to_ascii_lowercase(),
                    service_instance_id: ctx.service_instance_id.clone(),
                    sshd_config_digest: enrollment.sshd_config_digest.to_ascii_lowercase(),
                    generation,
                    lease_binding: lease_binding.to_owned(),
                })
            }
            SshSourceContextEvidence::Unverified { .. } => None,
        };
        #[cfg(test)]
        let use_cache = self.policy_cache_enabled;
        #[cfg(not(test))]
        let use_cache = true;
        if use_cache {
            if let Some(ref key) = cache_key {
                if let Ok(cache) = self.policy_cache.lock() {
                    if cache
                        .get(key)
                        .is_some_and(|checked_at| checked_at.elapsed() < POLICY_CACHE_TTL)
                    {
                        return Ok(());
                    }
                }
            }
        }
        match (self.policy_drift_verifier)(enrollment, generation, &source_context) {
            Ok(()) => {
                if use_cache {
                    if let Some(key) = cache_key {
                        if let Ok(mut cache) = self.policy_cache.lock() {
                            cache.retain(|_, checked_at| checked_at.elapsed() < POLICY_CACHE_TTL);
                            cache.insert(key, Instant::now());
                        }
                    }
                }
                Ok(())
            }
            Err(code) => {
                self.invalidate_policy_cache_and_supervision(enrollment);
                Err(code)
            }
        }
    }

    fn invalidate_policy_cache_and_supervision(&self, enrollment: &OwnerEnrollmentPayload) {
        if let Ok(mut cache) = self.policy_cache.lock() {
            cache.retain(|key, _| key.review_id != enrollment.review_id);
        }
        let scope = ReviewScope {
            review: enrollment.review_id.clone(),
            revision: enrollment.revision,
            deployment: enrollment.deployment,
        };
        let _ = self
            .supervision
            .terminate_all_for_review(&scope, Instant::now() + REVOKE_TERMINATION_BUDGET);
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
            last_status_issued: None,
            last_status_expires: None,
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
            AdminWireRequest::AttestSshSource {
                version,
                token_hex,
                review_id,
                service_instance_id,
                target_addr,
                ssh_port,
                account,
                source_addr,
                generation,
                ttl_secs,
            } => {
                if version != 1
                    || !constant_time_eq(token_hex.as_bytes(), expected_token_hex.as_bytes())
                {
                    return AdminWireResponse::Error {
                        code: "windowsAuthorityUnauthorized".into(),
                    };
                }
                let enrollment = {
                    let Ok(state) = self.state.lock() else {
                        return AdminWireResponse::Error {
                            code: "stateUnavailable".into(),
                        };
                    };
                    match state
                        .reviews
                        .iter()
                        .find(|r| r.enrollment.review_id == review_id && !r.revoked)
                    {
                        Some(rec) => rec.enrollment.clone(),
                        None => {
                            return AdminWireResponse::Error {
                                code: "windowsForwardPolicyUnreviewed".into(),
                            };
                        }
                    }
                };
                let context = super::policy::VerifiedSshConnectionContext {
                    service_instance_id,
                    target_addr,
                    ssh_port,
                    account,
                    source_addr,
                    generation,
                };
                if let Err(code) = context.validate_for_enrollment(&enrollment, generation) {
                    return AdminWireResponse::Error { code };
                }
                let Ok(mut cache) = self.attested_sources.lock() else {
                    return AdminWireResponse::Error {
                        code: "stateUnavailable".into(),
                    };
                };
                let now = unix_now();
                let clamped_ttl =
                    ttl_secs.clamp(1, super::source_context::MAX_ATTESTATION_TTL_SECS);
                cache.record(&review_id, context, clamped_ttl, now);
                AdminWireResponse::Attested {
                    review_id,
                    generation,
                    expires_unix: now.saturating_add(clamped_ttl),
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
                    self.check_policy_drift(&enrollment, 0, &lease_sha256_hex)?;
                }
                // Re-read authoritative state AFTER drift check so concurrent
                // revocation linearizes strictly ahead of status signing.
                // Advance & persist `sequence` whenever an active status window
                // advances so repeated reconnects, dual-lane establishment, or
                // background status refreshes never equivocate under one sequence.
                let (sequence, revoked, expires) = {
                    let mut state = self.state.lock().map_err(|_| "stateUnavailable")?;
                    let mut next = state.clone();
                    let entry = next
                        .reviews
                        .iter_mut()
                        .find(|item| {
                            item.enrollment.review_id == review.review
                                && item.enrollment.revision == review.revision
                                && item.enrollment.deployment == review.deployment
                        })
                        .ok_or("windowsForwardPolicyDenied")?;
                    let expires = now
                        .saturating_add(MAX_STATUS_SECONDS)
                        .min(entry.enrollment.expires_at);
                    if !entry.revoked {
                        let window_advanced = entry.last_status_issued.is_some()
                            && (entry.last_status_issued != Some(now)
                                || entry.last_status_expires != Some(expires));
                        if window_advanced {
                            entry.sequence = entry.sequence.saturating_add(1);
                        }
                        if window_advanced || entry.last_status_issued.is_none() {
                            entry.last_status_issued = Some(now);
                            entry.last_status_expires = Some(expires);
                            let out = (entry.sequence, entry.revoked, expires);
                            self.state_store
                                .lock()
                                .map_err(|_| "stateUnavailable")?
                                .save_state(&next)?;
                            *state = next;
                            out
                        } else {
                            (entry.sequence, entry.revoked, expires)
                        }
                    } else {
                        (entry.sequence, entry.revoked, expires)
                    }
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
                self.check_policy_drift(&enrollment, scope.generation, "")?;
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
                self.check_policy_drift(&enrollment, generation, "")?;
                let report = (self.listener_provider)(&review, nonce_hex, generation, port)?;
                let record = sign_record(&self.key_pair, LISTENER_AUDIT_DOMAIN, &report)?;
                Ok(AuthorityWireResponse::ListenerAudit(record))
            }
            PrivilegedWireOp::SendReceipt {
                review: _,
                generation,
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
                self.check_policy_drift(&enrollment, generation, "")?;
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
                self.check_policy_drift(&enrollment, generation, "")?;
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
            PrivilegedWireOp::InspectTargetFinalize {
                review: _,
                generation: _,
                items,
            } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                if !(enrollment.valid_from..enrollment.expires_at).contains(&now) {
                    return Err("windowsForwardPolicyDenied".into());
                }
                let mut reply = (self.finalize_inspector)(&items, now)?;
                reply.authorization_active = true;
                let record = sign_record(&self.key_pair, TARGET_FINALIZE_INSPECT_DOMAIN, &reply)?;
                Ok(AuthorityWireResponse::TargetFinalizeInspect(record))
            }
            PrivilegedWireOp::ExecuteTargetFinalize {
                review: _,
                generation: _,
                plan,
            } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                if !(enrollment.valid_from..enrollment.expires_at).contains(&now) {
                    return Err("windowsForwardPolicyDenied".into());
                }
                if plan.version != FINALIZE_PLAN_VERSION
                    || plan.items.is_empty()
                    || plan.plan_sha256 != plan.compute_digest()?
                {
                    return Err("finalizePlanTampered".into());
                }
                if plan.expires_at < plan.issued_at
                    || plan.expires_at - plan.issued_at > MAX_FINALIZE_PLAN_TTL_SECS
                    || now < plan.issued_at
                    || now > plan.expires_at
                {
                    return Err("finalizePlanExpired".into());
                }
                if !plan.account.eq_ignore_ascii_case(&enrollment.account) {
                    return Err("finalizeIdentityMismatch".into());
                }
                for item in &plan.items {
                    item.action.validate()?;
                }
                {
                    let mut nonces = self
                        .finalize_consumed_nonces
                        .lock()
                        .map_err(|_| "stateUnavailable")?;
                    if !nonces.insert(plan.nonce.clone()) {
                        return Err("finalizePlanReplayed".into());
                    }
                }
                let mut task_nonce = [0u8; 8];
                getrandom::fill(&mut task_nonce).map_err(|_| "stateUnavailable")?;
                let task_id = format!("task-{}", hex::encode(task_nonce));
                let (status, item_outcomes) = (self.finalize_executor)(&plan, now)?;
                let mut receipt = FinalizeAcceptanceReceipt {
                    plan_id: plan.plan_id.clone(),
                    nonce: plan.nonce.clone(),
                    task_id: task_id.clone(),
                    accepted_at: now,
                    status,
                    item_outcomes,
                    receipt_digest: String::new(),
                    signer_public_key_hex: None,
                    signature_hex: None,
                };
                receipt.sign_with(&self.key_pair)?;
                if let Ok(mut tasks) = self.finalize_tasks.lock() {
                    tasks.insert(task_id, receipt.clone());
                }
                let record = sign_record(&self.key_pair, TARGET_FINALIZE_RECEIPT_DOMAIN, &receipt)?;
                Ok(AuthorityWireResponse::TargetFinalizeReceipt(record))
            }
            PrivilegedWireOp::QueryTargetFinalizeStatus {
                review: _,
                generation: _,
                task_id,
            } => {
                if revoked {
                    return Err("windowsForwardPolicyRevoked".into());
                }
                let receipt = self
                    .finalize_tasks
                    .lock()
                    .map_err(|_| "stateUnavailable")?
                    .get(&task_id)
                    .cloned()
                    .ok_or("finalizeTaskNotFound")?;
                let record = sign_record(&self.key_pair, TARGET_FINALIZE_RECEIPT_DOMAIN, &receipt)?;
                Ok(AuthorityWireResponse::TargetFinalizeReceipt(record))
            }
        }
    }
}

#[cfg(windows)]
fn run_local_windows_ps_readonly(script: &str) -> BridgeResult<String> {
    use std::os::windows::process::CommandExt;
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for u in script.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let encoded = crate::features::remote_bridge::base64_bytes(&bytes);
    let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let output = std::process::Command::new(ps)
        .creation_flags(0x08000000)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encoded,
        ])
        .output()
        .map_err(|_| "processFailed")?;
    if !output.status.success() {
        return Err("readFailed".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "readFailed".into())
}

#[cfg(windows)]
fn inspect_production_windows_finalize_resources(
    items: &[TargetFinalizeInspectRequestItem],
    now: u64,
) -> BridgeResult<TargetFinalizeInspectReply> {
    use crate::features::remote_bridge::recovery::ManagedResourceKind;
    let is_elevated = run_local_windows_ps_readonly(
        "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
    )
    .map(|s| s.trim().eq_ignore_ascii_case("true"))
    .unwrap_or(false);

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let safe_scope = item
            .scope
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '{' | '}'));
        if !safe_scope || item.scope.is_empty() {
            out.push(TargetFinalizeInspectItemResult {
                resource_id: item.resource_id.clone(),
                observed_ok: false,
                privileged: is_elevated,
                in_use_by_others: false,
                current_value: None,
                reason: Some("invalidRequest".into()),
            });
            continue;
        }
        let result = match item.kind {
            ManagedResourceKind::FirewallRule => {
                let script = format!(
                    "$r = Get-NetFirewallRule -DisplayName '{}' -ErrorAction SilentlyContinue | Select-Object -First 1; if ($null -eq $r) {{ 'ABSENT' }} else {{ $pf = ($r | Get-NetFirewallPortFilter -ErrorAction SilentlyContinue | Select-Object -First 1).LocalPort; 'PRESENT:port=' + $pf + ';profile=' + $r.Profile }}",
                    item.scope
                );
                run_local_windows_ps_readonly(&script).map(|raw| {
                    let t = raw.trim();
                    if t == "ABSENT" {
                        None
                    } else {
                        Some(t.trim_start_matches("PRESENT:").to_owned())
                    }
                })
            }
            ManagedResourceKind::SshdServiceState => {
                run_local_windows_ps_readonly(
                    "$s = Get-Service -Name sshd -ErrorAction SilentlyContinue; if ($null -eq $s) { 'ABSENT' } else { $s.Status.ToString() }",
                )
                .map(|raw| {
                    let t = raw.trim();
                    if t == "ABSENT" {
                        None
                    } else {
                        Some(t.to_ascii_lowercase())
                    }
                })
            }
            ManagedResourceKind::SshdStartupType => {
                run_local_windows_ps_readonly(
                    "$s = Get-Service -Name sshd -ErrorAction SilentlyContinue; if ($null -eq $s) { 'ABSENT' } else { $s.StartType.ToString() }",
                )
                .map(|raw| {
                    let t = raw.trim();
                    if t == "ABSENT" {
                        None
                    } else {
                        Some(t.to_ascii_lowercase())
                    }
                })
            }
            ManagedResourceKind::NetworkProfileCategory => {
                let script = format!(
                    "$p = Get-NetConnectionProfile -ErrorAction SilentlyContinue | Where-Object {{ $_.InterfaceAlias -eq '{}' -or $_.InterfaceIndex.ToString() -eq '{}' }} | Select-Object -First 1; if ($null -eq $p) {{ 'ABSENT' }} else {{ $p.NetworkCategory.ToString() }}",
                    item.scope, item.scope
                );
                run_local_windows_ps_readonly(&script).map(|raw| {
                    let t = raw.trim();
                    if t == "ABSENT" {
                        None
                    } else {
                        Some(t.to_ascii_lowercase())
                    }
                })
            }
            ManagedResourceKind::OpenSshServerInstall => {
                run_local_windows_ps_readonly(
                    "$c = Get-WindowsCapability -Online -Name 'OpenSSH.Server*' -ErrorAction SilentlyContinue | Select-Object -First 1; if ($null -eq $c) { 'ABSENT' } else { $c.State.ToString() }",
                )
                .map(|raw| {
                    let t = raw.trim();
                    if t.eq_ignore_ascii_case("NotPresent") || t == "ABSENT" {
                        None
                    } else {
                        Some(t.to_ascii_lowercase())
                    }
                })
            }
            _ => Err("unsupported".into()),
        };
        match result {
            Ok(current_value) => out.push(TargetFinalizeInspectItemResult {
                resource_id: item.resource_id.clone(),
                observed_ok: true,
                privileged: is_elevated,
                in_use_by_others: false,
                current_value,
                reason: None,
            }),
            Err(code) => out.push(TargetFinalizeInspectItemResult {
                resource_id: item.resource_id.clone(),
                observed_ok: false,
                privileged: is_elevated,
                in_use_by_others: false,
                current_value: None,
                reason: Some(code),
            }),
        }
    }
    Ok(TargetFinalizeInspectReply {
        observed_at: now,
        authorization_active: true,
        items: out,
    })
}

/// Strictly allowlisted production Windows one-shot target finalize executor:
/// NEVER accepts arbitrary shell strings; ONLY executes validated
/// `TargetFinalizeAction` variants and returns `AcceptedPendingExecution` for
/// link-severing operations dispatched locally so the authority's signed receipt
/// reaches the client BEFORE SSH drops (DF-CLOSE-03 / R-06).
#[cfg(windows)]
fn execute_production_windows_finalize_plan(
    plan: &OneShotFinalizePlan,
    _now: u64,
) -> BridgeResult<(FinalizeReceiptStatus, Vec<FinalizeItemReceipt>)> {
    let is_elevated = run_local_windows_ps_readonly(
        "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
    )
    .map(|s| s.trim().eq_ignore_ascii_case("true"))
    .unwrap_or(false);
    if !is_elevated {
        return Ok((
            FinalizeReceiptStatus::Rejected {
                reason: "privilegeRequired".into(),
            },
            plan.items
                .iter()
                .map(|i| FinalizeItemReceipt {
                    resource_id: i.resource_id.clone(),
                    verified: false,
                    verified_after: None,
                    reason: Some("privilegeRequired".into()),
                })
                .collect(),
        ));
    }
    let mut scripts: Vec<(String, String)> = Vec::with_capacity(plan.items.len());
    for item in &plan.items {
        item.action.validate()?;
        let cmd = match &item.action {
            TargetFinalizeAction::RemoveManagedFirewallRule { rule_name, .. } => {
                format!("Remove-NetFirewallRule -DisplayName '{rule_name}' -ErrorAction Stop")
            }
            TargetFinalizeAction::RestoreNetworkProfileCategory {
                interface_guid,
                target_category,
            } => {
                let cat = match target_category {
                    crate::features::remote_bridge::recovery::model::NetworkDisplayCategory::Public => "Public",
                    crate::features::remote_bridge::recovery::model::NetworkDisplayCategory::Private => "Private",
                    crate::features::remote_bridge::recovery::model::NetworkDisplayCategory::DomainAuthenticated => {
                        return Err("domainProfileManagedByAd".into());
                    }
                    crate::features::remote_bridge::recovery::model::NetworkDisplayCategory::Unknown => {
                        return Err("unknownOriginalSnapshot".into());
                    }
                };
                format!("Set-NetConnectionProfile -InterfaceAlias '{interface_guid}' -NetworkCategory {cat} -ErrorAction Stop")
            }
            TargetFinalizeAction::StopSshdService { .. } => {
                "Stop-Service -Name sshd -ErrorAction Stop".to_owned()
            }
            TargetFinalizeAction::RestoreSshdStartupType { target_startup, .. } => {
                let st = match target_startup {
                    crate::features::remote_bridge::recovery::model::StartupDisplayType::Manual => "Manual",
                    crate::features::remote_bridge::recovery::model::StartupDisplayType::Disabled => "Disabled",
                    crate::features::remote_bridge::recovery::model::StartupDisplayType::Automatic => "Automatic",
                    crate::features::remote_bridge::recovery::model::StartupDisplayType::Unknown => {
                        return Err("unknownOriginalSnapshot".into());
                    }
                };
                format!("Set-Service -Name sshd -StartupType {st} -ErrorAction Stop")
            }
            TargetFinalizeAction::UninstallOpenSshServer { capability_name } => {
                format!("Remove-WindowsCapability -Online -Name '{capability_name}' -ErrorAction Stop | Out-Null")
            }
        };
        scripts.push((item.resource_id.clone(), cmd));
    }
    // Dispatch link-severing target actions asynchronously AFTER returning the
    // Ed25519-signed `AcceptedPendingExecution` receipt so the acknowledgement
    // reaches the client before the network/firewall/sshd link drops.
    let detached = scripts.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        for (_resource_id, cmd) in detached {
            let _ = run_local_windows_ps_readonly(&cmd);
        }
    });
    let outcomes = scripts
        .into_iter()
        .map(|(resource_id, _)| FinalizeItemReceipt {
            resource_id,
            verified: false,
            verified_after: None,
            reason: Some("acceptedPendingExecution".into()),
        })
        .collect();
    Ok((FinalizeReceiptStatus::AcceptedPendingExecution, outcomes))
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
