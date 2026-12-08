//! Production client for the independent owner authority status responder,
//! lease issuer, listener auditor, and target-side shell supervision channel.

use super::super::safety::{
    policy::{
        lifecycle::{OwnedRecord, StatusRequest, StatusResponse, StatusSource, StatusUnavailable},
        LeaseScope, ReviewScope, MAX_LEASE_SECONDS,
    },
    ListenerReport,
};
use super::protocol::{
    read_frame, verify_record, write_frame, AuthorityWireRequest, AuthorityWireResponse,
    ShellSupervisionReceipt, LISTENER_AUDIT_DOMAIN, SHELL_SUPERVISION_DOMAIN,
};
use crate::features::remote_bridge::BridgeResult;
use std::{
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

pub struct AuthorityClient {
    endpoint: SocketAddr,
    issuer_key: [u8; 32],
}

impl AuthorityClient {
    pub fn new(endpoint: SocketAddr, issuer_key: [u8; 32]) -> Self {
        Self {
            endpoint,
            issuer_key,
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
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let raw = serde_json::to_vec(request).map_err(|_| "stateUnavailable")?;
        write_frame(&mut stream, &raw).map_err(|_| "windowsAuthorityUnavailable")?;
        let reply = read_frame(&mut stream).map_err(|_| "windowsAuthorityUnavailable")?;
        let parsed: AuthorityWireResponse =
            serde_json::from_slice(&reply).map_err(|_| "windowsAuthorityUnavailable")?;
        if let AuthorityWireResponse::Error { code } = parsed {
            return Err(code);
        }
        Ok(parsed)
    }

    pub fn request_lease(
        &mut self,
        scope: &LeaseScope,
        ttl_secs: u64,
        deadline: Instant,
    ) -> BridgeResult<OwnedRecord> {
        let clamped_ttl = ttl_secs.clamp(1, MAX_LEASE_SECONDS);
        match self.exchange(
            &AuthorityWireRequest::IssueLease {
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
        match self.exchange(
            &AuthorityWireRequest::ListenerAudit {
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
        remote_port: u16,
        expected_receipt: &[u8],
        deadline: Instant,
    ) -> BridgeResult<()> {
        match self.exchange(
            &AuthorityWireRequest::SendReceipt {
                review: review.clone(),
                remote_port,
                receipt_hex: hex::encode(expected_receipt),
            },
            deadline,
        )? {
            AuthorityWireResponse::ReceiptSent { delivered: true } => Ok(()),
            _ => Err("windowsForwardReceiptInvalid".into()),
        }
    }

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
        match self.exchange(
            &AuthorityWireRequest::RegisterShell {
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

    pub fn terminate_shell_supervision(
        &mut self,
        review: &ReviewScope,
        generation: u64,
        attempt_hex: &str,
        deadline: Instant,
    ) -> BridgeResult<ShellSupervisionReceipt> {
        match self.exchange(
            &AuthorityWireRequest::TerminateShell {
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
}

impl StatusSource for AuthorityClient {
    fn query(&mut self, request: &StatusRequest<'_>) -> Result<StatusResponse, StatusUnavailable> {
        if request.key.issuer_key != self.issuer_key {
            return Err(StatusUnavailable);
        }
        let wire = AuthorityWireRequest::Status {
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
