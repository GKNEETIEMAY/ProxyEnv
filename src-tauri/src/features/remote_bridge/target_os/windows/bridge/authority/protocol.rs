//! Wire protocol types, signed record helpers, framing, and read-only
//! out-of-band enrollment verification for the Windows owner authority.

use super::super::safety::{
    local_files::PrivateDirectory,
    policy::{
        lifecycle::{HistoryKey, OwnedRecord, StatusResponse},
        LeaseScope, PolicyIssuer, ReviewScope, MAX_PAYLOAD, MAX_STATUS_SECONDS,
    },
};
use crate::features::remote_bridge::{base64_bytes, ssh, BridgeResult};
use ring::signature::{Ed25519KeyPair, UnparsedPublicKey, ED25519};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const ENROLLMENT_DOMAIN: &[u8] = b"RouteSpan/windows-owner-enrollment/v1\0";
pub const LISTENER_AUDIT_DOMAIN: &[u8] = b"RouteSpan/windows-listener-audit/v1\0";
pub const SHELL_SUPERVISION_DOMAIN: &[u8] = b"RouteSpan/windows-shell-supervision/v1\0";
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

pub(super) fn read_frame<R: Read>(stream: &mut R) -> io::Result<Vec<u8>> {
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

/// Reads a bounded wire frame enforcing a strict total absolute deadline across
/// all chunks (prevents slow-loris connections from pinning worker slots).
pub(super) fn read_frame_deadline(
    stream: &mut std::net::TcpStream,
    deadline: std::time::Instant,
) -> io::Result<Vec<u8>> {
    let read_exact_until = |stream: &mut std::net::TcpStream, buf: &mut [u8]| -> io::Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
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
