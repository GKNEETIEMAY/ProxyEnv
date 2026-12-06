//! Independent Windows device-owner authorization, enrollment store, status
//! responder client, and deployable single-device authority engine (C02).
//!
//! Security boundary:
//! - Enrollment records are accepted ONLY when signed by an Ed25519 issuer key
//!   pinned out-of-band in the protected local application data root.
//! - Ordinary RouteSpan UI, IPC callers, SSH configs, and remote SSH login
//!   outputs can NEVER mint enrollments, leases, status proofs, or listener
//!   audits.
//! - `REVIEWED_TEST_HOSTS` remains empty; real device activation requires
//!   explicit maintainer approval and independent out-of-band enrollment.

use super::safety::{
    local_files::PrivateDirectory,
    policy::{
        lifecycle::{
            FreshnessProof, HistoryKey, OwnedRecord, StatusRequest, StatusResponse, StatusSource,
            StatusUnavailable, FRESHNESS_DOMAIN,
        },
        Lease, LeaseScope, PolicyIssuer, ReviewScope, Status, LEASE_DOMAIN, MAX_LEASE_SECONDS,
        MAX_PAYLOAD, MAX_STATUS_SECONDS, STATUS_DOMAIN,
    },
    ListenerReport,
};
use crate::features::remote_bridge::{base64_bytes, ssh, BridgeResult};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const ENROLLMENT_DOMAIN: &[u8] = b"RouteSpan/windows-owner-enrollment/v1\0";
pub const LISTENER_AUDIT_DOMAIN: &[u8] = b"RouteSpan/windows-listener-audit/v1\0";
pub const SHELL_SUPERVISION_DOMAIN: &[u8] = b"RouteSpan/windows-shell-supervision/v1\0";
const MAX_WIRE_BYTES: usize = 16 * 1024;
const MAX_ENROLLMENT_FILE_BYTES: usize = 16 * 1024;
const ED25519_BLOB_PREFIX: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

pub fn sign_record<T: Serialize>(
    key_pair: &Ed25519KeyPair,
    domain: &[u8],
    value: &T,
) -> BridgeResult<OwnedRecord> {
    let payload = serde_json::to_vec(value).map_err(|_| "windowsForwardPolicyDenied")?;
    if payload.len() > MAX_PAYLOAD {
        return Err("windowsForwardPolicyDenied".into());
    }
    let message = [domain, payload.as_slice()].concat();
    let signature = key_pair.sign(&message).as_ref().to_vec();
    Ok(OwnedRecord { payload, signature })
}

pub fn verify_record<T: DeserializeOwned>(
    public_key: &[u8; 32],
    domain: &[u8],
    record: &OwnedRecord,
) -> BridgeResult<T> {
    if record.payload.len() > MAX_PAYLOAD || record.signature.len() != 64 {
        return Err("windowsForwardPolicyDenied".into());
    }
    let message = [domain, record.payload.as_slice()].concat();
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&message, &record.signature)
        .map_err(|_| "windowsForwardPolicyDenied")?;
    serde_json::from_slice(&record.payload).map_err(|_| "windowsForwardPolicyDenied".into())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OwnerEnrollmentPayload {
    pub version: u8,
    pub review_id: String,
    pub revision: u64,
    pub deployment: u64,
    pub host: String,
    pub account: String,
    pub ssh_port: u16,
    pub host_key_sha256_hex: String,
    pub host_public_blob_hex: String,
    pub revoked_host_blobs_hex: Vec<String>,
    pub gateway_ports: String,
    pub remote_port_min: u16,
    pub remote_port_max: u16,
    pub capabilities: Vec<String>,
    pub valid_from: u64,
    pub expires_at: u64,
    pub status_endpoint: String,
    pub sshd_service_digest: String,
    pub sshd_config_digest: String,
    pub max_worst_case_cutoff_secs: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SignedEnrollmentBundle {
    pub issuer_public_key_hex: String,
    pub record: OwnedRecord,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TrustedIssuersFile {
    pub version: u8,
    pub issuers: Vec<TrustedIssuerEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TrustedIssuerEntry {
    pub label: String,
    pub public_key_hex: String,
}

/// Verified, owned enrollment materialized from an out-of-band signed record
/// checked against a pinned trusted issuer key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrolledHost {
    pub review_id: String,
    pub host: String,
    pub account: String,
    pub ssh_port: u16,
    pub host_key_sha256: [u8; 32],
    pub host_public_blob: Vec<u8>,
    pub revoked_host_blobs: Vec<Vec<u8>>,
    pub remote_port_min: u16,
    pub remote_port_max: u16,
    pub valid_from: u64,
    pub expires_at: u64,
    pub issuer: PolicyIssuer,
    pub status_endpoint: SocketAddr,
    pub sshd_service_digest: String,
    pub sshd_config_digest: String,
    pub max_worst_case_cutoff_secs: u64,
}

impl EnrolledHost {
    pub fn review_scope(&self) -> ReviewScope {
        ReviewScope {
            review: self.review_id.clone(),
            revision: self.issuer.revision,
            deployment: self.issuer.deployment,
        }
    }

    pub fn history_key(&self) -> HistoryKey {
        HistoryKey {
            issuer_key: self.issuer.key,
            review: self.review_scope(),
        }
    }

    pub fn known_hosts_line(&self) -> BridgeResult<String> {
        if !self.host_public_blob.starts_with(ED25519_BLOB_PREFIX)
            || self.host_public_blob.len() != ED25519_BLOB_PREFIX.len() + 32
        {
            return Err("hostKey".into());
        }
        let label = if self.ssh_port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.ssh_port)
        };
        Ok(format!(
            "{label} ssh-ed25519 {}",
            base64_bytes(&self.host_public_blob)
        ))
    }

    pub fn check_port(&self, remote_port: u16) -> BridgeResult<()> {
        if self.remote_port_min < 1024
            || remote_port < self.remote_port_min
            || remote_port > self.remote_port_max
        {
            return Err("invalidPort".into());
        }
        Ok(())
    }

    pub fn check_active_window(&self, now: u64) -> BridgeResult<()> {
        if !(self.valid_from..self.expires_at).contains(&now) {
            return Err("windowsForwardPolicyDenied".into());
        }
        Ok(())
    }

    pub fn verify_bundle(
        bundle: &SignedEnrollmentBundle,
        trusted_issuer_keys: &[[u8; 32]],
    ) -> BridgeResult<Self> {
        let issuer_key = decode_hex_32(&bundle.issuer_public_key_hex)?;
        if !trusted_issuer_keys.contains(&issuer_key) {
            return Err("windowsForwardPolicyUnreviewed".into());
        }
        let payload: OwnerEnrollmentPayload =
            verify_record(&issuer_key, ENROLLMENT_DOMAIN, &bundle.record)?;
        if payload.version != 1
            || payload.review_id.is_empty()
            || payload.review_id.len() > 64
            || payload.revision == 0
            || payload.deployment == 0
            || !ssh::safe_host(&payload.host)
            || !ssh::safe_ssh_user(&payload.account)
            || payload.ssh_port == 0
            || payload.gateway_ports != "no"
            || payload.remote_port_min < 1024
            || payload.remote_port_min > payload.remote_port_max
            || payload.valid_from >= payload.expires_at
            || payload.capabilities != ["network"]
            || payload.sshd_service_digest.len() != 64
            || payload.sshd_config_digest.len() != 64
            || payload.max_worst_case_cutoff_secs == 0
            || payload.max_worst_case_cutoff_secs > MAX_STATUS_SECONDS
        {
            return Err("windowsForwardPolicyDenied".into());
        }
        let host_key_sha256 = decode_hex_32(&payload.host_key_sha256_hex)?;
        let host_public_blob = hex::decode(&payload.host_public_blob_hex).map_err(|_| "hostKey")?;
        if !host_public_blob.starts_with(ED25519_BLOB_PREFIX)
            || host_public_blob.len() != ED25519_BLOB_PREFIX.len() + 32
            || <[u8; 32]>::from(Sha256::digest(&host_public_blob)) != host_key_sha256
        {
            return Err("hostKey".into());
        }
        if payload.revoked_host_blobs_hex.len() > 64 {
            return Err("hostKey".into());
        }
        let mut revoked_host_blobs = Vec::with_capacity(payload.revoked_host_blobs_hex.len());
        for hex_blob in &payload.revoked_host_blobs_hex {
            let blob = hex::decode(hex_blob).map_err(|_| "hostKey")?;
            if !blob.starts_with(ED25519_BLOB_PREFIX)
                || blob.len() != ED25519_BLOB_PREFIX.len() + 32
            {
                return Err("hostKey".into());
            }
            if blob == host_public_blob {
                return Err("hostKeyChanged".into());
            }
            revoked_host_blobs.push(blob);
        }
        let status_endpoint: SocketAddr = payload
            .status_endpoint
            .parse()
            .map_err(|_| "windowsForwardPolicyDenied")?;
        if status_endpoint.port() == 0 {
            return Err("windowsForwardPolicyDenied".into());
        }
        Ok(Self {
            review_id: payload.review_id,
            host: payload.host,
            account: payload.account,
            ssh_port: payload.ssh_port,
            host_key_sha256,
            host_public_blob,
            revoked_host_blobs,
            remote_port_min: payload.remote_port_min,
            remote_port_max: payload.remote_port_max,
            valid_from: payload.valid_from,
            expires_at: payload.expires_at,
            issuer: PolicyIssuer {
                key: issuer_key,
                revision: payload.revision,
                deployment: payload.deployment,
            },
            status_endpoint,
            sshd_service_digest: payload.sshd_service_digest,
            sshd_config_digest: payload.sshd_config_digest,
            max_worst_case_cutoff_secs: payload.max_worst_case_cutoff_secs,
        })
    }
}

pub fn production_data_root() -> BridgeResult<PathBuf> {
    let base = dirs::data_local_dir().ok_or("stateUnavailable")?;
    Ok(base.join("ProxyEnv").join("windows-production"))
}

pub fn production_history_dir(root: &Path) -> PathBuf {
    root.join("history")
}

pub fn production_frozen_root(root: &Path) -> PathBuf {
    root.join("frozen")
}

/// Read-only loader for owner-signed enrollment bundles in the protected local
/// application data root. Never creates or trusts unapproved directories.
pub struct EnrollmentStore {
    root: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrollmentLookup {
    Unreviewed,
    Expired,
    Approved,
}

impl EnrollmentStore {
    pub fn open_production() -> BridgeResult<Self> {
        Ok(Self {
            root: production_data_root()?,
        })
    }

    pub fn open_at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn load_trusted_issuers(&self) -> BridgeResult<Vec<[u8; 32]>> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        #[cfg(windows)]
        let _dir = PrivateDirectory::new(
            &self.root,
            false,
            windows::Win32::Foundation::GENERIC_READ.0,
        )
        .map_err(|_| "windowsForwardPolicyUnreviewed")?;
        let issuers_path = self.root.join("trusted-issuers.json");
        if !issuers_path.exists() {
            return Ok(Vec::new());
        }
        let metadata =
            fs::symlink_metadata(&issuers_path).map_err(|_| "windowsForwardPolicyUnreviewed")?;
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() as usize > MAX_ENROLLMENT_FILE_BYTES
        {
            return Err("windowsForwardPolicyUnreviewed".into());
        }
        let bytes = fs::read(&issuers_path).map_err(|_| "windowsForwardPolicyUnreviewed")?;
        let file: TrustedIssuersFile =
            serde_json::from_slice(&bytes).map_err(|_| "windowsForwardPolicyUnreviewed")?;
        if file.version != 1 {
            return Err("windowsForwardPolicyUnreviewed".into());
        }
        let mut keys = Vec::with_capacity(file.issuers.len());
        for entry in file.issuers {
            keys.push(decode_hex_32(&entry.public_key_hex)?);
        }
        Ok(keys)
    }

    pub fn load_all(&self) -> BridgeResult<Vec<EnrolledHost>> {
        let trusted_keys = self.load_trusted_issuers()?;
        if trusted_keys.is_empty() {
            return Ok(Vec::new());
        }
        let dir = self.root.join("enrollments");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        #[cfg(windows)]
        let _verified_dir =
            PrivateDirectory::new(&dir, false, windows::Win32::Foundation::GENERIC_READ.0)
                .map_err(|_| "windowsForwardPolicyUnreviewed")?;
        let mut results = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|_| "windowsForwardPolicyUnreviewed")? {
            let entry = entry.map_err(|_| "windowsForwardPolicyUnreviewed")?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let metadata =
                fs::symlink_metadata(&path).map_err(|_| "windowsForwardPolicyUnreviewed")?;
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.len() as usize > MAX_ENROLLMENT_FILE_BYTES
            {
                return Err("windowsForwardPolicyUnreviewed".into());
            }
            let bytes = fs::read(&path).map_err(|_| "windowsForwardPolicyUnreviewed")?;
            let bundle: SignedEnrollmentBundle =
                serde_json::from_slice(&bytes).map_err(|_| "windowsForwardPolicyDenied")?;
            results.push(EnrolledHost::verify_bundle(&bundle, &trusted_keys)?);
        }
        Ok(results)
    }

    pub fn find_for_endpoint(
        &self,
        host: &str,
        account: &str,
        ssh_port: u16,
        now: u64,
    ) -> BridgeResult<Option<EnrolledHost>> {
        let all = self.load_all()?;
        let mut matches = all.into_iter().filter(|item| {
            item.host.eq_ignore_ascii_case(host)
                && item.account.eq_ignore_ascii_case(account)
                && item.ssh_port == ssh_port
        });
        let Some(found) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err("windowsForwardPolicyUnreviewed".into());
        }
        found.check_active_window(now)?;
        Ok(Some(found))
    }

    pub fn inspect_endpoint_approval(
        &self,
        host: &str,
        account: &str,
        ssh_port: u16,
        now: u64,
    ) -> EnrollmentLookup {
        let Ok(all) = self.load_all() else {
            return EnrollmentLookup::Unreviewed;
        };
        let mut matches = all.into_iter().filter(|item| {
            item.host.eq_ignore_ascii_case(host)
                && item.account.eq_ignore_ascii_case(account)
                && item.ssh_port == ssh_port
        });
        let Some(found) = matches.next() else {
            return EnrollmentLookup::Unreviewed;
        };
        if matches.next().is_some() {
            return EnrollmentLookup::Unreviewed;
        }
        if found.check_active_window(now).is_ok() {
            EnrollmentLookup::Approved
        } else {
            EnrollmentLookup::Expired
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellSupervisionReceipt {
    pub version: u8,
    pub review: ReviewScope,
    pub generation: u64,
    pub attempt_hex: String,
    pub shell: String,
    pub deadline_unix: u64,
    pub supervised_pid: Option<u32>,
    pub terminated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum AuthorityWireRequest {
    Status {
        review: ReviewScope,
        issuer_key_hex: String,
        challenge_hex: String,
        lease_sha256_hex: String,
    },
    IssueLease {
        scope: LeaseScope,
        ttl_secs: u64,
    },
    ListenerAudit {
        review: ReviewScope,
        nonce_hex: String,
        generation: u64,
        port: u16,
    },
    SendReceipt {
        review: ReviewScope,
        remote_port: u16,
        receipt_hex: String,
    },
    RegisterShell {
        review: ReviewScope,
        generation: u64,
        attempt_hex: String,
        shell: String,
        deadline_unix: u64,
        pid: Option<u32>,
    },
    TerminateShell {
        review: ReviewScope,
        generation: u64,
        attempt_hex: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum AuthorityWireResponse {
    Status(StatusResponse),
    Lease(OwnedRecord),
    ListenerAudit(OwnedRecord),
    ReceiptSent { delivered: bool },
    ShellSupervision(OwnedRecord),
    Error { code: String },
}

fn write_frame<W: Write>(stream: &mut W, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wire frame exceeds limit",
        ));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(bytes)?;
    stream.flush()
}

fn read_frame<R: Read>(stream: &mut R) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_WIRE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid wire frame length",
        ));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

/// Real production client for the independent owner authority status responder,
/// lease issuer, listener auditor, and target-side shell supervision channel.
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

// ============================================================================
// Deployable Single-Device Owner Authority Engine (Option B candidate)
// ============================================================================

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReviewRecord {
    pub enrollment: OwnerEnrollmentPayload,
    pub sequence: u64,
    pub revoked: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityPersistentState {
    pub version: u8,
    pub reviews: Vec<AuthorityReviewRecord>,
}

#[derive(Clone, Debug)]
struct ActiveSupervision {
    review: ReviewScope,
    generation: u64,
    attempt_hex: String,
    shell: String,
    deadline_unix: u64,
    pid: Option<u32>,
    terminated: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshdPolicyInspection {
    pub sshd_path: String,
    pub sshd_binary_sha256: String,
    pub sshd_config_sha256: String,
    pub service_running: bool,
    pub gateway_ports: String,
    pub allow_tcp_forwarding: String,
    pub permit_listen: String,
    pub policy_compliant: bool,
}

/// Independent Windows OpenSSH server policy inspection run under the owner's
/// administrative context (never trusted from ordinary SSH login output).
#[cfg(windows)]
pub fn inspect_local_sshd_policy(
    account: &str,
    source_addr: &str,
) -> BridgeResult<SshdPolicyInspection> {
    use std::process::Command;

    if !ssh::safe_ssh_user(account) || !ssh::safe_host(source_addr) {
        return Err("sshConfigUnsafe".into());
    }
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let sshd_path = PathBuf::from(&system_root).join("System32\\OpenSSH\\sshd.exe");
    let binary_bytes = fs::read(&sshd_path).map_err(|_| "sshMissing")?;
    let sshd_binary_sha256 = hex::encode(Sha256::digest(&binary_bytes));

    let program_data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    let config_path = PathBuf::from(&program_data).join("ssh\\sshd_config");
    let config_bytes = fs::read(&config_path).map_err(|_| "sshConfigMissing")?;
    let sshd_config_sha256 = hex::encode(Sha256::digest(&config_bytes));

    let sc_output = Command::new(PathBuf::from(&system_root).join("System32\\sc.exe"))
        .args(["queryex", "sshd"])
        .output()
        .map_err(|_| "processFailed")?;
    let sc_text = String::from_utf8_lossy(&sc_output.stdout).to_ascii_uppercase();
    let service_running = sc_output.status.success() && sc_text.contains("RUNNING");

    let effective = Command::new(&sshd_path)
        .args([
            "-T",
            "-C",
            &format!("user={account},addr={source_addr},laddr=127.0.0.1,lport=22"),
        ])
        .output()
        .map_err(|_| "sshConfigUnsafe")?;
    if !effective.status.success() {
        return Err("sshConfigUnsafe".into());
    }
    let text = String::from_utf8_lossy(&effective.stdout);
    let mut gateway_ports = String::from("unknown");
    let mut allow_tcp_forwarding = String::from("unknown");
    let mut permit_listen = String::from("any");
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(' ') {
            match key.trim().to_ascii_lowercase().as_str() {
                "gatewayports" => gateway_ports = value.trim().to_ascii_lowercase(),
                "allowtcpforwarding" => allow_tcp_forwarding = value.trim().to_ascii_lowercase(),
                "permitlisten" => permit_listen = value.trim().to_owned(),
                _ => {}
            }
        }
    }
    let policy_compliant = service_running
        && gateway_ports == "no"
        && matches!(allow_tcp_forwarding.as_str(), "yes" | "remote");
    Ok(SshdPolicyInspection {
        sshd_path: sshd_path.to_string_lossy().into_owned(),
        sshd_binary_sha256,
        sshd_config_sha256,
        service_running,
        gateway_ports,
        allow_tcp_forwarding,
        permit_listen,
        policy_compliant,
    })
}

/// Complete IPv4 + IPv6 loopback TCP listener enumeration executed on the
/// target host under owner authority context.
#[cfg(windows)]
pub fn enumerate_local_loopback_listeners(
    nonce_hex: String,
    generation: u64,
    port: u16,
) -> ListenerReport {
    use netstat2::{
        get_sockets_info, AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState,
    };

    let mut addresses = Vec::new();
    let ipv4_complete = match get_sockets_info(AddressFamilyFlags::IPV4, ProtocolFlags::TCP) {
        Ok(sockets) => {
            for socket in sockets {
                if let ProtocolSocketInfo::Tcp(tcp) = socket.protocol_socket_info {
                    if tcp.state == TcpState::Listen && tcp.local_port == port {
                        let ip = tcp.local_addr;
                        if !addresses.contains(&ip) {
                            addresses.push(ip);
                        }
                    }
                }
            }
            true
        }
        Err(_) => false,
    };
    let ipv6_complete = match get_sockets_info(AddressFamilyFlags::IPV6, ProtocolFlags::TCP) {
        Ok(sockets) => {
            for socket in sockets {
                if let ProtocolSocketInfo::Tcp(tcp) = socket.protocol_socket_info {
                    if tcp.state == TcpState::Listen && tcp.local_port == port {
                        let ip = tcp.local_addr;
                        if !addresses.contains(&ip) {
                            addresses.push(ip);
                        }
                    }
                }
            }
            true
        }
        Err(_) => false,
    };
    ListenerReport {
        version: 1,
        nonce: nonce_hex,
        generation,
        port,
        ipv4_complete,
        ipv6_complete,
        addresses,
    }
}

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

fn decode_hex_32(value: &str) -> BridgeResult<[u8; 32]> {
    let bytes = hex::decode(value).map_err(|_| "windowsForwardPolicyDenied")?;
    bytes
        .try_into()
        .map_err(|_| "windowsForwardPolicyDenied".into())
}

fn write_atomic_file(path: &Path, bytes: &[u8]) -> BridgeResult<()> {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let temp = path.with_extension(format!("tmp-{}", hex::encode(nonce)));
    {
        let mut file = fs::File::create(&temp).map_err(|_| "stateUnavailable")?;
        file.write_all(bytes).map_err(|_| "stateUnavailable")?;
        file.sync_all().map_err(|_| "stateUnavailable")?;
    }
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path).map_err(|_| "stateUnavailable")?;
    Ok(())
}

fn save_authority_state(state_dir: &Path, state: &AuthorityPersistentState) -> BridgeResult<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|_| "stateUnavailable")?;
    write_atomic_file(&state_dir.join("authority-state.json"), &bytes)
}

fn load_authority_state(state_dir: &Path) -> BridgeResult<AuthorityPersistentState> {
    let bytes = fs::read(state_dir.join("authority-state.json")).map_err(|_| "stateUnavailable")?;
    let state: AuthorityPersistentState =
        serde_json::from_slice(&bytes).map_err(|_| "stateUnavailable")?;
    if state.version != 1 {
        return Err("stateUnavailable".into());
    }
    Ok(state)
}

/// CLI entry point invoked by the standalone deployable `routespan-win-authority` binary.
#[cfg(windows)]
pub fn run_authority_cli(args: &[String]) -> BridgeResult<()> {
    let flag = |name: &str| -> Option<String> {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    match args.first().map(String::as_str) {
        Some("init-key") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let (_engine, pub_key) = AuthorityEngine::init_new(state_dir)?;
            let pub_hex = hex::encode(pub_key);
            let fp = hex::encode(Sha256::digest(pub_key));
            println!(
                "{}",
                serde_json::json!({
                    "issuerPublicKeyHex": pub_hex,
                    "issuerFingerprintSha256": fp,
                })
            );
            Ok(())
        }
        Some("inspect-sshd") => {
            let account = flag("--account").ok_or("missing --account")?;
            let source_addr = flag("--source-addr").unwrap_or_else(|| "127.0.0.1".into());
            let inspection = inspect_local_sshd_policy(&account, &source_addr)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&inspection).map_err(|_| "stateUnavailable")?
            );
            Ok(())
        }
        Some("enroll") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let input_path = PathBuf::from(flag("--input").ok_or("missing --input")?);
            let output_path = PathBuf::from(flag("--output").ok_or("missing --output")?);
            let bytes = fs::read(&input_path).map_err(|_| "sshConfigMissing")?;
            let payload: OwnerEnrollmentPayload =
                serde_json::from_slice(&bytes).map_err(|_| "invalidRequest")?;
            let engine = AuthorityEngine::open(state_dir)?;
            let bundle = engine.enroll(payload)?;
            let out = serde_json::to_vec_pretty(&bundle).map_err(|_| "stateUnavailable")?;
            write_atomic_file(&output_path, &out)?;
            println!(
                "{}",
                serde_json::json!({
                    "enrolled": true,
                    "issuerPublicKeyHex": bundle.issuer_public_key_hex,
                })
            );
            Ok(())
        }
        Some("revoke") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let review_id = flag("--review-id").ok_or("missing --review-id")?;
            let engine = AuthorityEngine::open(state_dir)?;
            let sequence = engine.revoke(&review_id)?;
            println!(
                "{}",
                serde_json::json!({
                    "revoked": true,
                    "reviewId": review_id,
                    "sequence": sequence,
                })
            );
            Ok(())
        }
        Some("serve") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let bind: SocketAddr = flag("--bind")
                .unwrap_or_else(|| "127.0.0.1:47891".into())
                .parse()
                .map_err(|_| "invalidRequest")?;
            let engine = Arc::new(AuthorityEngine::open(state_dir)?);
            let server = AuthorityServer::start(bind, engine)?;
            println!(
                "{}",
                serde_json::json!({
                    "listening": server.addr().to_string(),
                    "status": "ready",
                })
            );
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        _ => Err(
            "usage: routespan-win-authority <init-key|inspect-sshd|enroll|revoke|serve> [flags]"
                .into(),
        ),
    }
}
