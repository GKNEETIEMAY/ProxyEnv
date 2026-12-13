//! Windows desktop device-owner enrollment manager (D-F02 / T11).
//!
//! Security invariants:
//! - Single-device desktop owner authorization only (never enterprise center).
//! - NEVER exposes or exports client private keys (only public key hex + SHA-256 fingerprint).
//! - NEVER self-approves `V0.3.0_WINDOWS_DESKTOP_PRODUCTION_DECISION.md` §3.2
//!   and NEVER modifies `REVIEWED_TEST_HOSTS`.
//! - NEVER treats SSH password knowledge as long-term device authorization.
//! - Preserves local anti-rollback `PolicyStorage` history on local removal so
//!   revoked reviews cannot be replayed.

use super::{
    client::{init_client_auth_key, CLIENT_AUTH_KEY_FILE},
    protocol::{
        decode_hex_32, production_history_dir, EnrolledHost, EnrollmentLookup, EnrollmentStore,
        SignedEnrollmentBundle, TrustedIssuerEntry, TrustedIssuersFile,
    },
};
use crate::features::remote_bridge::{
    target_os::windows_bridge::{
        handshake::openssh_sha256_fingerprint,
        safety::{local_files::PrivateDirectory, policy_storage::PolicyStorage},
    },
    BridgeResult,
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_CLIENT_KEY_BYTES: usize = 4096;
const MAX_ISSUERS_BYTES: usize = 16 * 1024;
const TRUSTED_ISSUERS_FILE: &str = "trusted-issuers.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeySummary {
    pub public_key_hex: String,
    pub fingerprint_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsEnrollmentStatus {
    pub client_key_initialized: bool,
    pub client_public_key_hex: Option<String>,
    pub client_key_fingerprint: Option<String>,
    pub approval_state: &'static str,
    pub review_id: Option<String>,
    pub host_key_fingerprint: Option<String>,
    pub capabilities: Vec<String>,
    pub expires_at: Option<u64>,
    /// True until maintainer formally signs off §3.2 in V0.3.0_WINDOWS_DESKTOP_PRODUCTION_DECISION.md.
    pub maintainer_approval_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedEnrollmentSummary {
    pub review_id: String,
    pub host: String,
    pub account: String,
    pub ssh_port: u16,
    pub host_key_fingerprint: String,
    pub capabilities: Vec<String>,
    pub expires_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRemovalOutcome {
    pub review_id: String,
    pub local_record_removed: bool,
    pub policy_history_preserved: bool,
    pub target_revoke_command: String,
}

fn read_client_public_key_if_present(data_root: &Path) -> Option<[u8; 32]> {
    use windows::Win32::Foundation::GENERIC_READ;
    if !data_root.exists() {
        return None;
    }
    let dir = PrivateDirectory::new(data_root, false, GENERIC_READ.0).ok()?;
    let pkcs8 = dir
        .read_verified(CLIENT_AUTH_KEY_FILE, MAX_CLIENT_KEY_BYTES)
        .ok()?;
    let kp = Ed25519KeyPair::from_pkcs8(&pkcs8).ok()?;
    kp.public_key().as_ref().try_into().ok()
}

pub fn initialize_client_key(data_root: &Path) -> BridgeResult<ClientKeySummary> {
    if let Some(parent) = data_root.parent() {
        std::fs::create_dir_all(parent).map_err(|_| "stateUnavailable")?;
    }
    let pub_key = init_client_auth_key(data_root)?;
    Ok(ClientKeySummary {
        public_key_hex: hex::encode(pub_key),
        fingerprint_sha256: hex::encode(Sha256::digest(pub_key)),
    })
}

pub fn inspect_enrollment_status(
    data_root: &Path,
    host: &str,
    account: &str,
    ssh_port: u16,
    now: u64,
) -> WindowsEnrollmentStatus {
    let client_pub = read_client_public_key_if_present(data_root);
    let client_public_key_hex = client_pub.map(hex::encode);
    let client_key_fingerprint = client_pub.map(|k| hex::encode(Sha256::digest(k)));

    let store = EnrollmentStore::open_at(data_root.to_path_buf());
    let lookup = store.inspect_endpoint_approval(host, account, ssh_port, now);
    let matched = store.load_all().ok().and_then(|all| {
        let mut iter = all.into_iter().filter(|e| {
            e.host.eq_ignore_ascii_case(host)
                && e.account.eq_ignore_ascii_case(account)
                && e.ssh_port == ssh_port
        });
        let first = iter.next()?;
        if iter.next().is_some() {
            return None;
        }
        Some(first)
    });

    let mut approval_state = match lookup {
        EnrollmentLookup::Approved => "approved",
        EnrollmentLookup::Expired => "expired",
        EnrollmentLookup::Unreviewed => "unreviewed",
    };

    if let Some(enrolled) = &matched {
        let history_dir = production_history_dir(data_root);
        if let Ok(storage) = PolicyStorage::open(&history_dir) {
            if storage.is_review_revoked(&enrolled.review_scope()) {
                approval_state = "revoked";
            }
        }
    }

    WindowsEnrollmentStatus {
        client_key_initialized: client_pub.is_some(),
        client_public_key_hex,
        client_key_fingerprint,
        approval_state,
        review_id: matched.as_ref().map(|m| m.review_id.clone()),
        host_key_fingerprint: matched
            .as_ref()
            .map(|m| openssh_sha256_fingerprint(&m.host_public_blob)),
        capabilities: matched
            .as_ref()
            .map(|m| m.capabilities.clone())
            .unwrap_or_default(),
        expires_at: matched.as_ref().map(|m| m.expires_at),
        maintainer_approval_pending: true,
    }
}

fn safe_review_filename(review_id: &str) -> BridgeResult<String> {
    if review_id.is_empty()
        || review_id.len() > 64
        || !review_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || review_id.contains("..")
    {
        return Err("invalidRequest".into());
    }
    Ok(format!("{review_id}.json"))
}

/// Explicitly imports a target-owner-signed `SignedEnrollmentBundle` into the
/// protected `PrivateDirectory`, verifying signature, issuer key, client key
/// match, endpoint identity match, active window, and anti-rollback history.
#[allow(clippy::too_many_arguments)]
pub fn import_owner_enrollment_bundle(
    data_root: &Path,
    issuer_label: &str,
    expected_issuer_public_key_hex: &str,
    bundle_json: &str,
    expected_host: &str,
    expected_account: &str,
    expected_ssh_port: u16,
    now: u64,
) -> BridgeResult<ImportedEnrollmentSummary> {
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};

    let label = issuer_label.trim();
    if label.is_empty() || label.len() > 64 || label.chars().any(char::is_control) {
        return Err("invalidRequest".into());
    }
    let expected_issuer_key = decode_hex_32(expected_issuer_public_key_hex.trim())?;
    let local_client_pub =
        read_client_public_key_if_present(data_root).ok_or("windowsAuthorityUnauthorized")?;

    let bundle: SignedEnrollmentBundle =
        serde_json::from_str(bundle_json).map_err(|_| "windowsForwardPolicyDenied")?;
    let bundle_issuer_key = decode_hex_32(&bundle.issuer_public_key_hex)?;
    if bundle_issuer_key != expected_issuer_key {
        return Err("windowsForwardPolicyDenied".into());
    }

    let enrolled = EnrolledHost::verify_bundle(&bundle, &[expected_issuer_key])?;
    if !enrolled.host.eq_ignore_ascii_case(expected_host)
        || !enrolled.account.eq_ignore_ascii_case(expected_account)
        || enrolled.ssh_port != expected_ssh_port
    {
        return Err("windowsForwardPolicyDenied".into());
    }
    if enrolled.client_public_key != local_client_pub {
        return Err("windowsAuthorityUnauthorized".into());
    }
    enrolled.check_active_window(now)?;

    // Reject importing a bundle whose review scope is already revoked in local anti-rollback history.
    let history_dir = production_history_dir(data_root);
    if let Ok(storage) = PolicyStorage::open(&history_dir) {
        if storage.is_review_revoked(&enrolled.review_scope()) {
            return Err("windowsForwardPolicyRevoked".into());
        }
    }

    if let Some(parent) = data_root.parent() {
        std::fs::create_dir_all(parent).map_err(|_| "stateUnavailable")?;
    }
    let root_dir = PrivateDirectory::new(
        data_root,
        !data_root.exists(),
        GENERIC_READ.0 | GENERIC_WRITE.0,
    )
    .map_err(|_| "stateUnavailable")?;

    // Merge trusted issuer atomically without dropping other pinned issuers.
    let mut issuers_file = if data_root.join(TRUSTED_ISSUERS_FILE).exists() {
        let bytes = root_dir
            .read_verified(TRUSTED_ISSUERS_FILE, MAX_ISSUERS_BYTES)
            .map_err(|_| "stateUnavailable")?;
        serde_json::from_slice::<TrustedIssuersFile>(&bytes)
            .map_err(|_| "windowsForwardPolicyDenied")?
    } else {
        TrustedIssuersFile {
            version: 1,
            issuers: Vec::new(),
        }
    };
    let issuer_hex = hex::encode(expected_issuer_key);
    if !issuers_file
        .issuers
        .iter()
        .any(|entry| entry.public_key_hex.eq_ignore_ascii_case(&issuer_hex))
    {
        issuers_file.issuers.push(TrustedIssuerEntry {
            label: label.to_owned(),
            public_key_hex: issuer_hex,
        });
    }
    let issuers_bytes = serde_json::to_vec_pretty(&issuers_file).map_err(|_| "stateUnavailable")?;
    let replace_issuers = data_root.join(TRUSTED_ISSUERS_FILE).exists();
    root_dir
        .write_atomic(TRUSTED_ISSUERS_FILE, &issuers_bytes, replace_issuers)
        .map_err(|_| "writeFailed")?;

    let enrollments_path = data_root.join("enrollments");
    let enrollments_dir = PrivateDirectory::new(
        &enrollments_path,
        !enrollments_path.exists(),
        GENERIC_READ.0 | GENERIC_WRITE.0,
    )
    .map_err(|_| "stateUnavailable")?;
    let filename = safe_review_filename(&enrolled.review_id)?;
    let bundle_bytes = serde_json::to_vec_pretty(&bundle).map_err(|_| "stateUnavailable")?;
    let replace_bundle = enrollments_path.join(&filename).exists();
    enrollments_dir
        .write_atomic(&filename, &bundle_bytes, replace_bundle)
        .map_err(|_| "writeFailed")?;

    Ok(ImportedEnrollmentSummary {
        review_id: enrolled.review_id,
        host: enrolled.host,
        account: enrolled.account,
        ssh_port: enrolled.ssh_port,
        host_key_fingerprint: openssh_sha256_fingerprint(&enrolled.host_public_blob),
        capabilities: enrolled.capabilities,
        expires_at: enrolled.expires_at,
    })
}

/// Removes a locally imported enrollment file while preserving anti-rollback
/// `PolicyStorage` history and returning the exact target-side revoke command.
pub fn remove_local_enrollment(
    data_root: &Path,
    review_id: &str,
) -> BridgeResult<LocalRemovalOutcome> {
    let filename = safe_review_filename(review_id)?;
    let path = data_root.join("enrollments").join(&filename);
    let mut removed = false;
    if path.exists() {
        let meta = std::fs::symlink_metadata(&path).map_err(|_| "unsafePath")?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("unsafePath".into());
        }
        std::fs::remove_file(&path).map_err(|_| "writeFailed")?;
        removed = true;
    }
    Ok(LocalRemovalOutcome {
        review_id: review_id.to_owned(),
        local_record_removed: removed,
        policy_history_preserved: true,
        target_revoke_command: format!(
            "routespan-win-authority revoke --state-dir <STATE_DIR> --review-id {review_id}"
        ),
    })
}
