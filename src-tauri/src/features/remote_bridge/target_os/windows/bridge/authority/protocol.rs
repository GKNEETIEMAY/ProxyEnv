//! Wire protocol types (v2 authenticated scope), signed record helpers,
//! bounded deadline framing, and read-only out-of-band enrollment verification
//! for the Windows owner authority (C-F03).

use super::super::safety::{
    local_files::PrivateDirectory,
    policy::{
        lifecycle::{HistoryKey, OwnedRecord, StatusResponse},
        LeaseScope, PolicyIssuer, ReviewScope, MAX_PAYLOAD, MAX_STATUS_SECONDS,
    },
};
use crate::features::remote_bridge::{base64_bytes, ssh, BridgeResult};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub const ENROLLMENT_DOMAIN: &[u8] = b"RouteSpan/windows-owner-enrollment/v1\0";
pub const LISTENER_AUDIT_DOMAIN: &[u8] = b"RouteSpan/windows-listener-audit/v1\0";
pub const SHELL_SUPERVISION_DOMAIN: &[u8] = b"RouteSpan/windows-shell-supervision/v1\0";
pub const REQUEST_AUTH_DOMAIN: &[u8] = b"RouteSpan/windows-authority-request-auth/v2\0";
pub const PROTOCOL_VERSION: u8 = 2;
pub(super) const MAX_REQUEST_PROOF_TTL_SECS: u64 = 60;
pub(super) const MAX_REQUEST_CLOCK_SKEW_SECS: u64 = 10;
pub(super) const MAX_WIRE_BYTES: usize = 16 * 1024;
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

pub(super) fn decode_hex_32(value: &str) -> BridgeResult<[u8; 32]> {
    let bytes = hex::decode(value).map_err(|_| "windowsForwardPolicyDenied")?;
    bytes
        .try_into()
        .map_err(|_| "windowsForwardPolicyDenied".into())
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
    /// Out-of-band pinned Ed25519 public key of the authorized RouteSpan client
    /// required to authenticate all privileged authority wire requests (C-F03).
    pub client_public_key_hex: String,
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
    pub client_public_key: [u8; 32],
    pub remote_port_min: u16,
    pub remote_port_max: u16,
    pub capabilities: Vec<String>,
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

    #[allow(dead_code)]
    pub fn allows_network(&self) -> bool {
        self.capabilities.iter().any(|c| c == "network")
    }

    #[allow(dead_code)]
    pub fn allows_ai(&self) -> bool {
        self.capabilities.iter().any(|c| c == "ai")
    }

    fn capabilities_valid(caps: &[String]) -> bool {
        if caps.is_empty() || caps.len() > 2 {
            return false;
        }
        let mut seen_network = false;
        let mut seen_ai = false;
        for cap in caps {
            match cap.as_str() {
                "network" if !seen_network => seen_network = true,
                "ai" if !seen_ai => seen_ai = true,
                _ => return false,
            }
        }
        true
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
            || !Self::capabilities_valid(&payload.capabilities)
            || payload.sshd_service_digest.len() != 64
            || payload.sshd_config_digest.len() != 64
            || payload.max_worst_case_cutoff_secs == 0
            || payload.max_worst_case_cutoff_secs > MAX_STATUS_SECONDS
        {
            return Err("windowsForwardPolicyDenied".into());
        }
        let host_key_sha256 = decode_hex_32(&payload.host_key_sha256_hex)?;
        let client_public_key = decode_hex_32(&payload.client_public_key_hex)?;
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
            client_public_key,
            remote_port_min: payload.remote_port_min,
            remote_port_max: payload.remote_port_max,
            capabilities: payload.capabilities,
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

/// Cryptographic client authentication proof binding every privileged wire
/// request to the pinned client key, review scope, session generation, exact
/// operation purpose, payload digest, expiry window, and single-use nonce (C-F03).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestAuthProof {
    pub version: u8,
    pub client_public_key_hex: String,
    pub review: ReviewScope,
    pub generation: u64,
    pub purpose: String,
    pub nonce_hex: String,
    pub issued_unix: u64,
    pub expires_unix: u64,
    pub op_sha256_hex: String,
    pub signature_hex: String,
}

#[derive(Serialize)]
struct RequestAuthSigningView<'a> {
    version: u8,
    client_public_key_hex: &'a str,
    review: &'a ReviewScope,
    generation: u64,
    purpose: &'a str,
    nonce_hex: &'a str,
    issued_unix: u64,
    expires_unix: u64,
    op_sha256_hex: &'a str,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum PrivilegedWireOp {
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
        generation: u64,
        remote_port: u16,
        receipt_hex: String,
    },
    SpawnSupervisedShell {
        review: ReviewScope,
        generation: u64,
        attempt_hex: String,
        shell: String,
        remote_port: u16,
        protocol: String,
        working_dir: Option<String>,
        deadline_unix: u64,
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
    InspectTargetFinalize {
        review: ReviewScope,
        generation: u64,
        items: Vec<
            crate::features::remote_bridge::recovery::target_finalize::TargetFinalizeInspectRequestItem,
        >,
    },
    ExecuteTargetFinalize {
        review: ReviewScope,
        generation: u64,
        plan: crate::features::remote_bridge::recovery::target_finalize::OneShotFinalizePlan,
    },
    QueryTargetFinalizeStatus {
        review: ReviewScope,
        generation: u64,
        task_id: String,
    },
}

impl PrivilegedWireOp {
    pub(super) fn purpose_tag(&self) -> &'static str {
        match self {
            Self::IssueLease { .. } => "issueLease",
            Self::ListenerAudit { .. } => "listenerAudit",
            Self::SendReceipt { .. } => "sendReceipt",
            Self::SpawnSupervisedShell { .. } => "spawnSupervisedShell",
            Self::RegisterShell { .. } => "registerShell",
            Self::TerminateShell { .. } => "terminateShell",
            Self::InspectTargetFinalize { .. } => "inspectTargetFinalize",
            Self::ExecuteTargetFinalize { .. } => "executeTargetFinalize",
            Self::QueryTargetFinalizeStatus { .. } => "queryTargetFinalizeStatus",
        }
    }

    pub(super) fn review(&self) -> &ReviewScope {
        match self {
            Self::IssueLease { scope, .. } => &scope.review,
            Self::ListenerAudit { review, .. }
            | Self::SendReceipt { review, .. }
            | Self::SpawnSupervisedShell { review, .. }
            | Self::RegisterShell { review, .. }
            | Self::TerminateShell { review, .. }
            | Self::InspectTargetFinalize { review, .. }
            | Self::ExecuteTargetFinalize { review, .. }
            | Self::QueryTargetFinalizeStatus { review, .. } => review,
        }
    }

    pub(super) fn generation(&self) -> u64 {
        match self {
            Self::IssueLease { scope, .. } => scope.generation,
            Self::ListenerAudit { generation, .. }
            | Self::SendReceipt { generation, .. }
            | Self::SpawnSupervisedShell { generation, .. }
            | Self::RegisterShell { generation, .. }
            | Self::TerminateShell { generation, .. }
            | Self::InspectTargetFinalize { generation, .. }
            | Self::ExecuteTargetFinalize { generation, .. }
            | Self::QueryTargetFinalizeStatus { generation, .. } => *generation,
        }
    }
}

pub(in super::super) fn sign_privileged_request(
    client_key: &Ed25519KeyPair,
    op: PrivilegedWireOp,
    now_unix: u64,
) -> BridgeResult<AuthorityWireRequest> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let nonce_hex = hex::encode(nonce);
    let client_public_key_hex = hex::encode(client_key.public_key().as_ref());
    let op_bytes = serde_json::to_vec(&op).map_err(|_| "stateUnavailable")?;
    let op_sha256_hex = hex::encode(Sha256::digest(&op_bytes));
    let purpose = op.purpose_tag().to_owned();
    let review = op.review().clone();
    let generation = op.generation();
    let expires_unix = now_unix.saturating_add(30);
    let signing_view = RequestAuthSigningView {
        version: PROTOCOL_VERSION,
        client_public_key_hex: &client_public_key_hex,
        review: &review,
        generation,
        purpose: &purpose,
        nonce_hex: &nonce_hex,
        issued_unix: now_unix,
        expires_unix,
        op_sha256_hex: &op_sha256_hex,
    };
    let canonical = serde_json::to_vec(&signing_view).map_err(|_| "stateUnavailable")?;
    let msg = [REQUEST_AUTH_DOMAIN, canonical.as_slice()].concat();
    let signature_hex = hex::encode(client_key.sign(&msg).as_ref());
    Ok(AuthorityWireRequest::Authenticated {
        proof: RequestAuthProof {
            version: PROTOCOL_VERSION,
            client_public_key_hex,
            review,
            generation,
            purpose,
            nonce_hex,
            issued_unix: now_unix,
            expires_unix,
            op_sha256_hex,
            signature_hex,
        },
        op: Box::new(op),
    })
}

pub(super) fn verify_privileged_proof(
    proof: &RequestAuthProof,
    op: &PrivilegedWireOp,
    expected_client_key: &[u8; 32],
    now_unix: u64,
) -> BridgeResult<()> {
    if proof.version != PROTOCOL_VERSION
        || proof.nonce_hex.len() != 32
        || !proof.nonce_hex.bytes().all(|b| b.is_ascii_hexdigit())
        || proof.purpose != op.purpose_tag()
        || proof.review != *op.review()
        || proof.generation != op.generation()
    {
        return Err("windowsAuthorityUnauthorized".into());
    }
    if proof.expires_unix <= proof.issued_unix
        || proof.expires_unix - proof.issued_unix > MAX_REQUEST_PROOF_TTL_SECS
        || now_unix > proof.expires_unix
        || proof.issued_unix > now_unix.saturating_add(MAX_REQUEST_CLOCK_SKEW_SECS)
    {
        return Err("windowsAuthorityUnauthorized".into());
    }
    let presented_key =
        decode_hex_32(&proof.client_public_key_hex).map_err(|_| "windowsAuthorityUnauthorized")?;
    if presented_key != *expected_client_key {
        return Err("windowsAuthorityUnauthorized".into());
    }
    let op_bytes = serde_json::to_vec(op).map_err(|_| "windowsAuthorityUnauthorized")?;
    let expected_op_sha = hex::encode(Sha256::digest(&op_bytes));
    if !proof.op_sha256_hex.eq_ignore_ascii_case(&expected_op_sha) {
        return Err("windowsAuthorityUnauthorized".into());
    }
    let sig_bytes =
        hex::decode(&proof.signature_hex).map_err(|_| "windowsAuthorityUnauthorized")?;
    if sig_bytes.len() != 64 {
        return Err("windowsAuthorityUnauthorized".into());
    }
    let signing_view = RequestAuthSigningView {
        version: proof.version,
        client_public_key_hex: &proof.client_public_key_hex,
        review: &proof.review,
        generation: proof.generation,
        purpose: &proof.purpose,
        nonce_hex: &proof.nonce_hex,
        issued_unix: proof.issued_unix,
        expires_unix: proof.expires_unix,
        op_sha256_hex: &proof.op_sha256_hex,
    };
    let canonical =
        serde_json::to_vec(&signing_view).map_err(|_| "windowsAuthorityUnauthorized")?;
    let msg = [REQUEST_AUTH_DOMAIN, canonical.as_slice()].concat();
    UnparsedPublicKey::new(&ED25519, expected_client_key)
        .verify(&msg, &sig_bytes)
        .map_err(|_| "windowsAuthorityUnauthorized".into())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum AuthorityWireRequest {
    Status {
        version: u8,
        review: ReviewScope,
        issuer_key_hex: String,
        challenge_hex: String,
        lease_sha256_hex: String,
    },
    Authenticated {
        proof: RequestAuthProof,
        op: Box<PrivilegedWireOp>,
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
    TargetFinalizeInspect(OwnedRecord),
    TargetFinalizeReceipt(OwnedRecord),
    Error { code: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum AdminWireRequest {
    Revoke {
        version: u8,
        token_hex: String,
        review_id: String,
    },
    Enroll {
        version: u8,
        token_hex: String,
        payload: Box<OwnerEnrollmentPayload>,
    },
    AttestSshSource {
        version: u8,
        token_hex: String,
        review_id: String,
        service_instance_id: String,
        target_addr: String,
        ssh_port: u16,
        account: String,
        source_addr: String,
        generation: u64,
        ttl_secs: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum AdminWireResponse {
    Revoked {
        review_id: String,
        sequence: u64,
        persisted: bool,
        termination_outcome: String,
    },
    Enrolled {
        bundle: SignedEnrollmentBundle,
    },
    Attested {
        review_id: String,
        generation: u64,
        expires_unix: u64,
    },
    Error {
        code: String,
    },
}

pub(super) fn write_frame<W: Write>(stream: &mut W, bytes: &[u8]) -> io::Result<()> {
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

/// Reads a bounded wire frame enforcing a strict total absolute deadline across
/// all chunks (prevents slow-loris connections from pinning worker slots).
pub(super) fn read_frame_deadline(
    stream: &mut TcpStream,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    let read_exact_until = |stream: &mut TcpStream, buf: &mut [u8]| -> io::Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "frame deadline"))?;
            stream.set_read_timeout(Some(remaining))?;
            match stream.read(&mut buf[offset..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated frame",
                    ));
                }
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    };
    let mut len_buf = [0u8; 4];
    read_exact_until(stream, &mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_WIRE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid wire frame length",
        ));
    }
    let mut payload = vec![0u8; len];
    read_exact_until(stream, &mut payload)?;
    Ok(payload)
}
