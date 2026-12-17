//! Authenticated client for the independent owner authority status responder,
//! lease issuer, listener auditor, and target-side shell supervision channel,
//! plus the owner-only local admin IPC client (C-F02 + C-F03).

use super::super::safety::{
    local_files::PrivateDirectory,
    policy::{
        lifecycle::{OwnedRecord, StatusRequest, StatusResponse, StatusSource, StatusUnavailable},
        LeaseScope, ReviewScope, MAX_LEASE_SECONDS,
    },
    ListenerReport,
};
use super::protocol::{
    read_frame_deadline, sign_privileged_request, unix_now, verify_record, write_frame,
    AdminWireRequest, AdminWireResponse, AuthorityWireRequest, AuthorityWireResponse,
    OwnerEnrollmentPayload, PrivilegedWireOp, ShellSupervisionReceipt, SignedEnrollmentBundle,
    LISTENER_AUDIT_DOMAIN, PROTOCOL_VERSION, SHELL_SUPERVISION_DOMAIN,
};
#[cfg(windows)]
use super::state::read_admin_endpoint;
use crate::features::remote_bridge::BridgeResult;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::{
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const CLIENT_AUTH_KEY_FILE: &str = "client-auth.pkcs8";
const MAX_CLIENT_KEY_BYTES: usize = 4096;

/// Initializes a protected Ed25519 client request-signing keypair inside the
/// client's `PrivateDirectory` (never readable by other OS accounts or SSH
/// users) and returns its 32-byte public key for out-of-band enrollment.
#[cfg(windows)]
pub fn init_client_auth_key(data_root: &Path) -> BridgeResult<[u8; 32]> {
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};

    let dir = if data_root.exists() {
        PrivateDirectory::new(data_root, false, GENERIC_READ.0 | GENERIC_WRITE.0)
            .map_err(|_| "stateUnavailable")?
    } else {
        PrivateDirectory::new(data_root, true, GENERIC_READ.0 | GENERIC_WRITE.0)
            .map_err(|_| "stateUnavailable")?
    };
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| "stateUnavailable")?;
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| "stateUnavailable")?;
    let public_key: [u8; 32] = key_pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| "stateUnavailable")?;
    let replace = dir.path().join(CLIENT_AUTH_KEY_FILE).exists();
    dir.write_atomic(CLIENT_AUTH_KEY_FILE, pkcs8.as_ref(), replace)
        .map_err(|_| "stateUnavailable")?;
    Ok(public_key)
}

/// Loads the client's protected Ed25519 request-signing keypair from the
/// verified `PrivateDirectory`, checking that its public key matches the
/// enrolled `expected_public_key`. Fails closed on missing/mismatched keys.
#[cfg(windows)]
pub fn load_verified_client_auth_key(
    data_root: &Path,
    expected_public_key: &[u8; 32],
) -> BridgeResult<Arc<Ed25519KeyPair>> {
    use windows::Win32::Foundation::GENERIC_READ;

    let dir = PrivateDirectory::new(data_root, false, GENERIC_READ.0)
        .map_err(|_| "windowsAuthorityUnauthorized")?;
    let pkcs8 = dir
        .read_verified(CLIENT_AUTH_KEY_FILE, MAX_CLIENT_KEY_BYTES)
        .map_err(|_| "windowsAuthorityUnauthorized")?;
    let key_pair =
        Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| "windowsAuthorityUnauthorized")?;
    if key_pair.public_key().as_ref() != expected_public_key {
        return Err("windowsAuthorityUnauthorized".into());
    }
    Ok(Arc::new(key_pair))
}

pub struct AuthorityClient {
    endpoint: SocketAddr,
    issuer_key: [u8; 32],
    client_key: Option<Arc<Ed25519KeyPair>>,
}

impl AuthorityClient {
    /// Creates a read-only status responder client (can only query `Status`,
    /// never invoke privileged lease/audit/receipt/supervision operations).
    pub fn new(endpoint: SocketAddr, issuer_key: [u8; 32]) -> Self {
        Self {
            endpoint,
            issuer_key,
            client_key: None,
        }
    }

    /// Creates an authenticated client holding the enrollment-pinned Ed25519
    /// request-signing keypair required for privileged operations (C-F03).
    pub fn new_authenticated(
        endpoint: SocketAddr,
        issuer_key: [u8; 32],
        client_key: Arc<Ed25519KeyPair>,
    ) -> Self {
        Self {
            endpoint,
            issuer_key,
            client_key: Some(client_key),
        }
    }

    fn exchange(
        &self,
        request: &AuthorityWireRequest,
        deadline: Instant,
    ) -> BridgeResult<AuthorityWireResponse> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or("sshTimeout")?;
        let timeout = remaining.min(Duration::from_secs(10));
        let mut stream = TcpStream::connect_timeout(&self.endpoint, timeout)
            .map_err(|_| "windowsAuthorityUnavailable")?;
        let _ = stream.set_write_timeout(Some(timeout));
        let raw = serde_json::to_vec(request).map_err(|_| "stateUnavailable")?;
        write_frame(&mut stream, &raw).map_err(|_| "windowsAuthorityUnavailable")?;
        let reply = read_frame_deadline(&mut stream, deadline)
            .map_err(|_| "windowsAuthorityUnavailable")?;
        let parsed: AuthorityWireResponse =
            serde_json::from_slice(&reply).map_err(|_| "windowsAuthorityUnavailable")?;
        if let AuthorityWireResponse::Error { code } = parsed {
            return Err(code);
        }
        Ok(parsed)
    }

    fn exchange_privileged(
        &self,
        op: PrivilegedWireOp,
        deadline: Instant,
    ) -> BridgeResult<AuthorityWireResponse> {
        let client_key = self
            .client_key
            .as_deref()
            .ok_or("windowsAuthorityUnauthorized")?;
        let envelope = sign_privileged_request(client_key, op, unix_now())?;
        self.exchange(&envelope, deadline)
    }

    pub fn request_lease(
        &mut self,
        scope: &LeaseScope,
        ttl_secs: u64,
        deadline: Instant,
    ) -> BridgeResult<OwnedRecord> {
        let clamped_ttl = ttl_secs.clamp(1, MAX_LEASE_SECONDS);
        match self.exchange_privileged(
            PrivilegedWireOp::IssueLease {
                scope: scope.clone(),
                ttl_secs: clamped_ttl,
            },
            deadline,
        )? {
            AuthorityWireResponse::Lease(record) => Ok(record),
            _ => Err("windowsForwardPolicyDenied".into()),
        }
    }

    pub fn query_listener_audit(
        &mut self,
        review: &ReviewScope,
        nonce_hex: &str,
        generation: u64,
        port: u16,
        deadline: Instant,
    ) -> BridgeResult<Vec<u8>> {
        match self.exchange_privileged(
            PrivilegedWireOp::ListenerAudit {
                review: review.clone(),
                nonce_hex: nonce_hex.to_owned(),
                generation,
                port,
            },
            deadline,
        )? {
            AuthorityWireResponse::ListenerAudit(record) => {
                // Verify independent authority signature before passing raw
                // ListenerReport JSON to safety::Verification::listener_report.
                let _report: ListenerReport =
                    verify_record(&self.issuer_key, LISTENER_AUDIT_DOMAIN, &record)?;
                Ok(record.payload)
            }
            _ => Err("unsafeBinding".into()),
        }
    }

    pub fn send_forward_receipt(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        remote_port: u16,
        expected_receipt: &[u8],
        deadline: Instant,
    ) -> BridgeResult<()> {
        match self.exchange_privileged(
            PrivilegedWireOp::SendReceipt {
                review: review.clone(),
                generation,
                remote_port,
                receipt_hex: hex::encode(expected_receipt),
            },
            deadline,
        )? {
            AuthorityWireResponse::ReceiptSent { delivered: true } => Ok(()),
            _ => Err("windowsForwardReceiptInvalid".into()),
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn register_shell_supervision(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        attempt_hex: &str,
        shell: &str,
        deadline_unix: u64,
        pid: Option<u32>,
        deadline: Instant,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        match self.exchange_privileged(
            PrivilegedWireOp::RegisterShell {
                review: review.clone(),
                generation,
                attempt_hex: attempt_hex.to_owned(),
                shell: shell.to_owned(),
                deadline_unix,
                pid,
            },
            deadline,
        )? {
            AuthorityWireResponse::ShellSupervision(record) => {
                let receipt: ShellSupervisionReceipt =
                    verify_record(&self.issuer_key, SHELL_SUPERVISION_DOMAIN, &record)?;
                if receipt.version != 1
                    || receipt.review != *review
                    || receipt.generation != generation
                    || receipt.attempt_hex != attempt_hex
                    || receipt.shell != shell
                    || receipt.terminated
                {
                    return Err("windowsManagedTerminalUnavailable".into());
                }
                Ok(receipt)
            }
            _ => Err("windowsManagedTerminalUnavailable".into()),
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_supervised_shell(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        attempt_hex: &str,
        shell: &str,
        remote_port: u16,
        protocol: &str,
        working_dir: Option<&str>,
        deadline_unix: u64,
        deadline: Instant,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        match self.exchange_privileged(
            PrivilegedWireOp::SpawnSupervisedShell {
                review: review.clone(),
                generation,
                attempt_hex: attempt_hex.to_owned(),
                shell: shell.to_owned(),
                remote_port,
                protocol: protocol.to_owned(),
                working_dir: working_dir.map(str::to_owned),
                deadline_unix,
            },
            deadline,
        )? {
            AuthorityWireResponse::ShellSupervision(record) => {
                let receipt: ShellSupervisionReceipt =
                    verify_record(&self.issuer_key, SHELL_SUPERVISION_DOMAIN, &record)?;
                if receipt.version != 1
                    || receipt.review != *review
                    || receipt.generation != generation
                    || receipt.attempt_hex != attempt_hex
                    || receipt.shell != shell
                    || receipt.terminated
                {
                    return Err("windowsManagedTerminalUnavailable".into());
                }
                Ok(receipt)
            }
            _ => Err("windowsManagedTerminalUnavailable".into()),
        }
    }

    pub fn terminate_shell_supervision(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        attempt_hex: &str,
        deadline: Instant,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        match self.exchange_privileged(
            PrivilegedWireOp::TerminateShell {
                review: review.clone(),
                generation,
                attempt_hex: attempt_hex.to_owned(),
            },
            deadline,
        )? {
            AuthorityWireResponse::ShellSupervision(record) => {
                let receipt: ShellSupervisionReceipt =
                    verify_record(&self.issuer_key, SHELL_SUPERVISION_DOMAIN, &record)?;
                if receipt.version != 1
                    || receipt.review != *review
                    || receipt.generation != generation
                    || receipt.attempt_hex != attempt_hex
                    || !receipt.terminated
                {
                    return Err("windowsManagedTerminalCleanupIncomplete".into());
                }
                Ok(receipt)
            }
            _ => Err("windowsManagedTerminalCleanupIncomplete".into()),
        }
    }

    /// Queries real live state of Windows privileged target resources via the
    /// authenticated Ed25519 owner authority (DF-CLOSE-03 / R-01 / R-06).
    pub fn inspect_target_finalize(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        items: Vec<
            crate::features::remote_bridge::recovery::target_finalize::TargetFinalizeInspectRequestItem,
        >,
        deadline: Instant,
    ) -> BridgeResult<
        crate::features::remote_bridge::recovery::target_finalize::TargetFinalizeInspectReply,
    > {
        use crate::features::remote_bridge::recovery::target_finalize::{
            TargetFinalizeInspectReply, TARGET_FINALIZE_INSPECT_DOMAIN,
        };
        match self.exchange_privileged(
            PrivilegedWireOp::InspectTargetFinalize {
                review: review.clone(),
                generation,
                items,
            },
            deadline,
        )? {
            AuthorityWireResponse::TargetFinalizeInspect(record) => {
                let reply: TargetFinalizeInspectReply =
                    verify_record(&self.issuer_key, TARGET_FINALIZE_INSPECT_DOMAIN, &record)?;
                Ok(reply)
            }
            _ => Err("windowsAuthorityUnavailable".into()),
        }
    }

    /// Dispatches a signed, single-use, allowlisted `OneShotFinalizePlan` to
    /// the authenticated Windows owner authority and verifies its Ed25519
    /// signed receipt before returning (DF-CLOSE-03 / R-01 / R-06).
    pub fn execute_target_finalize(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        plan: crate::features::remote_bridge::recovery::target_finalize::OneShotFinalizePlan,
        deadline: Instant,
    ) -> BridgeResult<
        crate::features::remote_bridge::recovery::target_finalize::FinalizeAcceptanceReceipt,
    > {
        use crate::features::remote_bridge::recovery::target_finalize::{
            FinalizeAcceptanceReceipt, TARGET_FINALIZE_RECEIPT_DOMAIN,
        };
        match self.exchange_privileged(
            PrivilegedWireOp::ExecuteTargetFinalize {
                review: review.clone(),
                generation,
                plan,
            },
            deadline,
        )? {
            AuthorityWireResponse::TargetFinalizeReceipt(record) => {
                let receipt: FinalizeAcceptanceReceipt =
                    verify_record(&self.issuer_key, TARGET_FINALIZE_RECEIPT_DOMAIN, &record)?;
                receipt.verify_signed(&self.issuer_key)?;
                Ok(receipt)
            }
            _ => Err("windowsAuthorityUnavailable".into()),
        }
    }

    /// Queries the status of a previously accepted detached target finalize
    /// task (e.g. after SSH link drop + reconnect) and verifies its Ed25519
    /// signed receipt (DF-CLOSE-03 / R-06).
    #[allow(dead_code)]
    pub fn query_target_finalize_status(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        task_id: &str,
        deadline: Instant,
    ) -> BridgeResult<
        crate::features::remote_bridge::recovery::target_finalize::FinalizeAcceptanceReceipt,
    > {
        use crate::features::remote_bridge::recovery::target_finalize::{
            FinalizeAcceptanceReceipt, TARGET_FINALIZE_RECEIPT_DOMAIN,
        };
        match self.exchange_privileged(
            PrivilegedWireOp::QueryTargetFinalizeStatus {
                review: review.clone(),
                generation,
                task_id: task_id.to_owned(),
            },
            deadline,
        )? {
            AuthorityWireResponse::TargetFinalizeReceipt(record) => {
                let receipt: FinalizeAcceptanceReceipt =
                    verify_record(&self.issuer_key, TARGET_FINALIZE_RECEIPT_DOMAIN, &record)?;
                receipt.verify_signed(&self.issuer_key)?;
                Ok(receipt)
            }
            _ => Err("windowsAuthorityUnavailable".into()),
        }
    }
}

impl StatusSource for AuthorityClient {
    fn query(&mut self, request: &StatusRequest<'_>) -> Result<StatusResponse, StatusUnavailable> {
        if request.key.issuer_key != self.issuer_key {
            return Err(StatusUnavailable);
        }
        let wire = AuthorityWireRequest::Status {
            version: PROTOCOL_VERSION,
            review: request.key.review.clone(),
            issuer_key_hex: hex::encode(request.key.issuer_key),
            challenge_hex: hex::encode(request.challenge),
            lease_sha256_hex: hex::encode(request.lease_sha256),
        };
        match self.exchange(&wire, request.deadline) {
            Ok(AuthorityWireResponse::Status(response)) => Ok(response),
            _ => Err(StatusUnavailable),
        }
    }
}

/// Owner-only local management client used by `routespan-win-authority` CLI
/// commands (`revoke`, `enroll`) when a live `serve` instance holds the
/// exclusive `authority.lock` (C-F02).
#[cfg(windows)]
pub(super) struct AdminClient {
    addr: SocketAddr,
    token_hex: String,
}

#[cfg(windows)]
pub(super) struct AdminRevokeReply {
    pub sequence: u64,
    pub persisted: bool,
    pub termination_outcome: String,
}

#[cfg(windows)]
impl AdminClient {
    pub(super) fn open(state_dir: &Path) -> BridgeResult<Self> {
        let descriptor = read_admin_endpoint(state_dir)?;
        let addr: SocketAddr = descriptor
            .addr
            .parse()
            .map_err(|_| "windowsAuthorityAdminUnavailable")?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err("windowsAuthorityAdminUnavailable".into());
        }
        Ok(Self {
            addr,
            token_hex: descriptor.token_hex,
        })
    }

    fn exchange(
        &self,
        request: &AdminWireRequest,
        deadline: Instant,
    ) -> BridgeResult<AdminWireResponse> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or("sshTimeout")?;
        let timeout = remaining.min(Duration::from_secs(5));
        let mut stream = TcpStream::connect_timeout(&self.addr, timeout)
            .map_err(|_| "windowsAuthorityAdminUnavailable")?;
        let _ = stream.set_write_timeout(Some(timeout));
        let raw = serde_json::to_vec(request).map_err(|_| "stateUnavailable")?;
        write_frame(&mut stream, &raw).map_err(|_| "windowsAuthorityAdminUnavailable")?;
        let reply = read_frame_deadline(&mut stream, deadline)
            .map_err(|_| "windowsAuthorityAdminUnavailable")?;
        let parsed: AdminWireResponse =
            serde_json::from_slice(&reply).map_err(|_| "windowsAuthorityAdminUnavailable")?;
        if let AdminWireResponse::Error { code } = parsed {
            return Err(code);
        }
        Ok(parsed)
    }

    pub(super) fn revoke(
        &self,
        review_id: &str,
        deadline: Instant,
    ) -> BridgeResult<AdminRevokeReply> {
        match self.exchange(
            &AdminWireRequest::Revoke {
                version: 1,
                token_hex: self.token_hex.clone(),
                review_id: review_id.to_owned(),
            },
            deadline,
        )? {
            AdminWireResponse::Revoked {
                review_id: returned_id,
                sequence,
                persisted,
                termination_outcome,
            } if returned_id == review_id && persisted => Ok(AdminRevokeReply {
                sequence,
                persisted,
                termination_outcome,
            }),
            _ => Err("windowsAuthorityAdminUnavailable".into()),
        }
    }

    pub(super) fn enroll(
        &self,
        payload: OwnerEnrollmentPayload,
        deadline: Instant,
    ) -> BridgeResult<SignedEnrollmentBundle> {
        match self.exchange(
            &AdminWireRequest::Enroll {
                version: 1,
                token_hex: self.token_hex.clone(),
                payload: Box::new(payload),
            },
            deadline,
        )? {
            AdminWireResponse::Enrolled { bundle } => Ok(bundle),
            _ => Err("windowsAuthorityAdminUnavailable".into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn attest_ssh_source(
        &self,
        review_id: &str,
        service_instance_id: &str,
        target_addr: &str,
        ssh_port: u16,
        account: &str,
        source_addr: &str,
        generation: u64,
        ttl_secs: u64,
        deadline: Instant,
    ) -> BridgeResult<u64> {
        match self.exchange(
            &AdminWireRequest::AttestSshSource {
                version: 1,
                token_hex: self.token_hex.clone(),
                review_id: review_id.to_owned(),
                service_instance_id: service_instance_id.to_owned(),
                target_addr: target_addr.to_owned(),
                ssh_port,
                account: account.to_owned(),
                source_addr: source_addr.to_owned(),
                generation,
                ttl_secs,
            },
            deadline,
        )? {
            AdminWireResponse::Attested { expires_unix, .. } => Ok(expires_unix),
            _ => Err("windowsAuthorityAdminUnavailable".into()),
        }
    }
}
