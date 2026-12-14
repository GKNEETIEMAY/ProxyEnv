//! Controlled Windows OpenSSH handshake verification and trust-equivalence
//! boundary (C03).
//!
//! Responsibilities:
//! - Prove that freezing to a single owner-approved Ed25519 host key preserves
//!   the user's and organization's stricter OpenSSH trust constraints
//!   (StrictHostKeyChecking, HostKeyAlgorithms, user/global known_hosts,
//!   RevokedHostKeys, CA/KRL fail-closed rejection).
//! - Enforce the supported first-version production authentication boundary
//!   (validated local non-symlink IdentityFile for publickey auth; never
//!   password fallback, never agent forwarding, never writing secrets to disk).
//! - Parse local system OpenSSH client `-v` stderr diagnostics (never remote
//!   stdout or echo) to confirm exact approved host-key match and publickey
//!   authentication before minting `ssh::VerifiedHostIdentity`.

use super::{
    authority::EnrolledHost,
    safety::{
        frozen::{FrozenProfile, HostTrustEvidence},
        frozen_resources::FrozenResources,
    },
};
use crate::features::remote_bridge::{
    base64_bytes,
    ssh::{BoundTarget, HandshakePurpose, VerifiedHostIdentity},
    target_os::windows::allows_direct_probe,
    BridgeResult,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

const MAX_KNOWN_HOSTS_READ_BYTES: u64 = 512 * 1024;
const MAX_VERBOSE_STDERR_BYTES: usize = 32 * 1024;

/// Computes OpenSSH's exact `SHA256:<unpadded-base64>` host key fingerprint
/// for a binary wire-format public key blob.
pub(super) fn openssh_sha256_fingerprint(public_blob: &[u8]) -> String {
    let digest = Sha256::digest(public_blob);
    let encoded = base64_bytes(&digest);
    format!("SHA256:{}", encoded.trim_end_matches('='))
}

/// Verifies that freezing to the owner-approved Ed25519 host key does not
/// weaken the user's/organization's raw effective OpenSSH trust configuration.
/// Rejects unsupported CA, KRL, HostKeyAlias, conflicting known_hosts keys,
/// revoked keys, or HostKeyAlgorithms policies that exclude `ssh-ed25519`.
pub(super) fn verify_host_trust_equivalence(
    effective_ssh_config: &str,
    host: &str,
    port: u16,
    approved_public_blob: &[u8],
    approved_sha256: [u8; 32],
) -> BridgeResult<()> {
    if <[u8; 32]>::from(Sha256::digest(approved_public_blob)) != approved_sha256 {
        return Err("hostKey".into());
    }
    if !allows_direct_probe(effective_ssh_config) {
        return Err("sshConfigUnsafe".into());
    }

    let mut user_known_hosts: Vec<String> = Vec::new();
    let mut global_known_hosts: Vec<String> = Vec::new();
    let mut revoked_files: Vec<String> = Vec::new();

    for line in effective_ssh_config.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "localforward" | "remoteforward" | "dynamicforward" | "stdioforward" => {
                return Err("sshConfigUnsafe".into());
            }
            "tunnel" if !matches!(value.to_ascii_lowercase().as_str(), "no" | "false") => {
                return Err("sshConfigUnsafe".into());
            }
            "hostkeyalias"
                if !value.is_empty()
                    && !value.eq_ignore_ascii_case("none")
                    && !value.eq_ignore_ascii_case(host) =>
            {
                return Err("sshConfigUnsafe".into());
            }
            "hostkeyalgorithms" => {
                // Respect stricter org/user algorithm policies: if ssh-ed25519 is
                // not allowed by effective HostKeyAlgorithms, fail closed.
                let allows_ed25519 = value
                    .split(',')
                    .map(|alg| alg.trim().to_ascii_lowercase())
                    .any(|alg| alg == "ssh-ed25519");
                if !value.is_empty() && !allows_ed25519 {
                    return Err("sshConfigUnsafe".into());
                }
            }
            "userknownhostsfile" => {
                for entry in value.split_whitespace() {
                    if !entry.eq_ignore_ascii_case("none") {
                        user_known_hosts.push(entry.trim_matches('"').to_owned());
                    }
                }
            }
            "globalknownhostsfile" => {
                for entry in value.split_whitespace() {
                    if !entry.eq_ignore_ascii_case("none") {
                        global_known_hosts.push(entry.trim_matches('"').to_owned());
                    }
                }
            }
            "revokedhostkeys" if !value.is_empty() && !value.eq_ignore_ascii_case("none") => {
                revoked_files.push(value.trim_matches('"').to_owned());
            }
            _ => {}
        }
    }

    let approved_b64 = base64_bytes(approved_public_blob);
    for raw_path in &revoked_files {
        let Some(path) = expand_ssh_path(raw_path) else {
            return Err("sshConfigUnsafe".into());
        };
        if path.exists() {
            let text = read_bounded_text(&path).map_err(|_| "sshConfigUnsafe")?;
            if text.contains(&approved_b64) {
                return Err("hostKeyChanged".into());
            }
            // Any configured KRL / RevokedHostKeys file cannot be proved equivalent
            // inside a single-key frozen known_hosts file.
            return Err("sshConfigUnsafe".into());
        }
    }

    let host_label = if port == 22 {
        host.to_ascii_lowercase()
    } else {
        format!("[{}]:{}", host.to_ascii_lowercase(), port)
    };
    for raw_path in user_known_hosts.iter().chain(&global_known_hosts) {
        let Some(path) = expand_ssh_path(raw_path) else {
            continue;
        };
        if !path.exists() {
            continue;
        }
        let text = read_bounded_text(&path).map_err(|_| "sshConfigUnsafe")?;
        check_known_hosts_file_equivalence(&text, &host_label, &approved_b64)?;
    }

    Ok(())
}

fn check_known_hosts_file_equivalence(
    text: &str,
    host_label: &str,
    approved_ed25519_b64: &str,
) -> BridgeResult<()> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let (marker, patterns, key_type, key_data) = if first.starts_with('@') {
            let Some(patterns) = parts.next() else {
                continue;
            };
            let Some(key_type) = parts.next() else {
                continue;
            };
            let Some(key_data) = parts.next() else {
                continue;
            };
            (Some(first), patterns, key_type, key_data)
        } else {
            let Some(key_type) = parts.next() else {
                continue;
            };
            let Some(key_data) = parts.next() else {
                continue;
            };
            (None, first, key_type, key_data)
        };

        let host_matches = patterns.split(',').any(|pattern| {
            let pattern = pattern.trim().to_ascii_lowercase();
            pattern == host_label || pattern == "*"
        });
        if !host_matches {
            continue;
        }
        if let Some(marker) = marker {
            if marker.eq_ignore_ascii_case("@revoked") {
                if key_data == approved_ed25519_b64 {
                    return Err("hostKeyChanged".into());
                }
                return Err("sshConfigUnsafe".into());
            }
            if marker.eq_ignore_ascii_case("@cert-authority") {
                // CA trust constraints cannot be proved equivalent in a single-key frozen file.
                return Err("sshConfigUnsafe".into());
            }
            continue;
        }
        // Existing known_hosts record for this exact host/port with a DIFFERENT
        // ssh-ed25519 key means host key mismatch/change -> block!
        if key_type == "ssh-ed25519" && key_data != approved_ed25519_b64 {
            return Err("hostKeyChanged".into());
        }
    }
    Ok(())
}

/// Validates that the target has a safe, non-symlink local `IdentityFile`
/// suitable for frozen non-interactive `publickey` authentication.
/// Password-only or agent-only paths are explicitly rejected in v0.3.0 C.
pub(super) fn verify_production_identity_file(target: &BoundTarget) -> BridgeResult<PathBuf> {
    let raw = target.identity_file().ok_or("windowsAuthUnsupported")?;
    let path = PathBuf::from(raw);
    let metadata = fs::symlink_metadata(&path).map_err(|_| "identityFileInvalid")?;
    if !path.is_absolute() || !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err("identityFileInvalid".into());
    }
    let text = path.to_string_lossy();
    if text.is_empty()
        || text.starts_with('~')
        || text.chars().any(char::is_control)
        || text.contains(['\n', '\r', '"', '\0', '%'])
    {
        return Err("identityFileInvalid".into());
    }
    Ok(path)
}

/// Builds a frozen OpenSSH profile for the enrolled Windows target, attaching
/// ONLY the single validated `IdentityFile` while keeping every strict host-key
/// and hardening directive locked down.
pub(super) fn build_production_frozen_profile(
    enrolled: &EnrolledHost,
    directory: &Path,
    identity_file: &Path,
) -> BridgeResult<FrozenProfile> {
    let dir_str = directory
        .to_str()
        .ok_or("sshConfigUnsafe")?
        .replace('\\', "/");
    let known_hosts = format!("{}\n", enrolled.known_hosts_line()?);
    let revoked_refs: Vec<&[u8]> = enrolled
        .revoked_host_blobs
        .iter()
        .map(Vec::as_slice)
        .collect();
    let mut profile = FrozenProfile::build(
        (&enrolled.host, &enrolled.account, enrolled.ssh_port),
        enrolled.host_key_sha256,
        HostTrustEvidence {
            reviewed_public_blob: &enrolled.host_public_blob,
            known_hosts: Some(&known_hosts),
            revoked_blobs: Some(&revoked_refs),
        },
        &dir_str,
    )?;
    let identity_str = identity_file
        .to_str()
        .ok_or("identityFileInvalid")?
        .replace('\\', "/");
    if !profile.config.contains("\nIdentityFile none\n") {
        return Err("sshConfigUnsafe".into());
    }
    profile.config = profile.config.replacen(
        "\nIdentityFile none\n",
        &format!("\nIdentityFile \"{identity_str}\"\n"),
        1,
    );
    Ok(profile)
}

/// Parses **local OpenSSH client `-v` stderr** (never remote stdout) to confirm:
/// 1. No host-key change, revocation, interactive prompt, or auth failure.
/// 2. Server host key matches the exact approved Ed25519 SHA256 fingerprint.
/// 3. OpenSSH verified the host matches the frozen single-entry known_hosts.
/// 4. Public-key authentication completed locally.
pub(super) fn verify_openssh_verbose_handshake_stderr(
    stderr: &str,
    host: &str,
    expected_fingerprint: &str,
) -> BridgeResult<()> {
    if stderr.len() > MAX_VERBOSE_STDERR_BYTES {
        return Err("hostKey".into());
    }
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("remote host identification has changed")
        || (lower.contains("offending") && lower.contains("known_hosts"))
        || (lower.contains("revoked")
            && (lower.contains("host key")
                || lower.contains("certificate")
                || lower.contains("key")))
    {
        return Err("hostKeyChanged".into());
    }
    if lower.contains("host key verification failed")
        || lower.contains("are you sure you want to continue connecting")
    {
        return Err("hostKey".into());
    }
    if lower.contains("permission denied") || lower.contains("authentication failed") {
        return Err("sshAuth".into());
    }

    let expected_server_key = format!("server host key: ssh-ed25519 {}", expected_fingerprint);
    let expected_host_match = format!(
        "host '{}' is known and matches the ed25519 host key.",
        host.to_ascii_lowercase()
    );
    let expected_auth_prefix = format!("authenticated to {} (", host.to_ascii_lowercase());

    let mut saw_server_key = false;
    let mut saw_known_match = false;
    let mut saw_publickey_auth = false;

    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        // Only accept local OpenSSH debug1 lines emitted by the trusted client.
        if !line.starts_with("debug1:") {
            continue;
        }
        let body = line["debug1:".len()..].trim();
        let body_lower = body.to_ascii_lowercase();
        if body_lower.starts_with("server host key:") {
            if body.eq_ignore_ascii_case(&expected_server_key) {
                saw_server_key = true;
            } else {
                // Any mismatched host key immediately fails closed.
                return Err("hostKeyChanged".into());
            }
        } else if body_lower == expected_host_match {
            saw_known_match = true;
        } else if body_lower.starts_with(&expected_auth_prefix)
            && body_lower.contains("using \"publickey\"")
        {
            saw_publickey_auth = true;
        }
    }

    if !saw_server_key || !saw_known_match {
        return Err("hostKey".into());
    }
    if !saw_publickey_auth {
        return Err("sshAuth".into());
    }
    Ok(())
}

/// Complete controlled handshake verification and private issuance of
/// `ssh::VerifiedHostIdentity`. Validates frozen files on disk BEFORE minting.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_and_issue_host_identity<'a>(
    target: &'a BoundTarget,
    enrolled: &EnrolledHost,
    effective_ssh_config: &str,
    frozen_resources: &mut FrozenResources,
    stderr_transcript: &str,
    generation: u64,
    purpose: HandshakePurpose,
    process_id: u32,
    expires_at: Instant,
) -> BridgeResult<VerifiedHostIdentity<'a>> {
    verify_host_trust_equivalence(
        effective_ssh_config,
        &enrolled.host,
        enrolled.ssh_port,
        &enrolled.host_public_blob,
        enrolled.host_key_sha256,
    )?;
    frozen_resources.validate().map_err(|_| "sshConfigUnsafe")?;
    let expected_fp = openssh_sha256_fingerprint(&enrolled.host_public_blob);
    verify_openssh_verbose_handshake_stderr(stderr_transcript, &enrolled.host, &expected_fp)?;
    VerifiedHostIdentity::issue_from_verified_handshake(
        target,
        generation,
        enrolled.host_key_sha256,
        purpose,
        process_id,
        expires_at,
    )
}

fn expand_ssh_path(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    if let Some(suffix) = raw
        .strip_prefix("~/")
        .or_else(|| raw.strip_prefix("~\\"))
        .or_else(|| raw.strip_prefix("%d/"))
        .or_else(|| raw.strip_prefix("%d\\"))
    {
        Some(dirs::home_dir()?.join(suffix))
    } else {
        Some(PathBuf::from(raw))
    }
}

fn read_bounded_text(path: &Path) -> std::io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_KNOWN_HOSTS_READ_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "known_hosts file invalid or oversized",
        ));
    }
    fs::read_to_string(path)
}

/// Resolves the target Windows OpenSSH `authorized_keys` path based on whether
/// the target account belongs to the local Administrators group (D-F04 / T13).
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn resolve_windows_authorized_keys_path(
    account_is_admin: bool,
    user_home: &Path,
    program_data: &Path,
) -> PathBuf {
    if account_is_admin {
        program_data
            .join("ssh")
            .join("administrators_authorized_keys")
    } else {
        user_home.join(".ssh").join("authorized_keys")
    }
}

/// Validates and formats a dedicated RouteSpan-managed Ed25519 public key line
/// for surgical append/removal. Rejects private keys, passwords, forced
/// commands/options, control characters, or non-Ed25519 keys (D-F04 / T13).
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn format_managed_authorized_key_line(
    public_key_line: &str,
    tag: &str,
) -> BridgeResult<(String, String)> {
    let trimmed = public_key_line.trim();
    let tag = tag.trim();
    if trimmed.is_empty()
        || tag.is_empty()
        || !tag.starts_with("routespan-managed-")
        || trimmed.chars().any(char::is_control)
        || tag.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalidRequest".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("private key") || lower.contains("command=") {
        return Err("windowsAuthUnsupported".into());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 2 || parts[0] != "ssh-ed25519" {
        return Err("windowsAuthUnsupported".into());
    }
    let blob = parts[1];
    if blob.len() < 40
        || blob.len() > 256
        || !blob
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
    {
        return Err("windowsAuthUnsupported".into());
    }
    let canonical = format!("ssh-ed25519 {blob} {tag}");
    let checksum = hex::encode(Sha256::digest(canonical.as_bytes()));
    Ok((canonical, checksum))
}

fn verify_regular_non_symlink(path: &Path) -> BridgeResult<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("unsafePath".into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err("unsafePath".into());
            }
        }
    }
    Ok(())
}

/// Appends ONLY a dedicated RouteSpan-managed Ed25519 public key entry without
/// overwriting or altering any existing authorized_keys entries (D-F04 / T13).
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn append_managed_authorized_key(
    path: &Path,
    public_key_line: &str,
    tag: &str,
) -> BridgeResult<(String, String, bool)> {
    verify_regular_non_symlink(path)?;
    let (canonical, checksum) = format_managed_authorized_key_line(public_key_line, tag)?;
    let existing = if path.exists() {
        read_bounded_text(path).map_err(|_| "readFailed")?
    } else {
        String::new()
    };
    if existing.lines().any(|line| line.trim() == canonical) {
        return Ok((canonical, checksum, false));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| "writeFailed")?;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&canonical);
    updated.push('\n');
    fs::write(path, updated.as_bytes()).map_err(|_| "writeFailed")?;
    Ok((canonical, checksum, true))
}

/// Surgically removes ONLY the exact unmodified RouteSpan-managed public key
/// line matching `canonical` + `expected_checksum` (CAS), preserving every
/// pre-existing key in the file (D-F04 / T13).
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn remove_managed_authorized_key_cas(
    path: &Path,
    canonical: &str,
    expected_checksum: &str,
) -> BridgeResult<bool> {
    verify_regular_non_symlink(path)?;
    if hex::encode(Sha256::digest(canonical.as_bytes())) != expected_checksum {
        return Err("configConflict".into());
    }
    if !path.exists() {
        return Ok(false);
    }
    let existing = read_bounded_text(path).map_err(|_| "readFailed")?;
    let mut removed = false;
    let mut kept = Vec::new();
    for line in existing.lines() {
        if line == canonical && !removed {
            removed = true;
            continue;
        }
        kept.push(line);
    }
    if !removed {
        return Ok(false);
    }
    let mut rewritten = kept.join("\n");
    if !rewritten.is_empty() {
        rewritten.push('\n');
    }
    fs::write(path, rewritten.as_bytes()).map_err(|_| "writeFailed")?;
    Ok(true)
}

/// Transactional production entry point for adding a dedicated RouteSpan
/// Ed25519 key to `authorized_keys`: `record_intent` -> write -> readback
/// verify -> `mark_applied` (rolling back on readback mismatch) (DF-A R03 / F01 / F14).
#[allow(clippy::too_many_arguments)]
pub(in crate::features::remote_bridge) fn install_managed_authorized_key_transactional(
    journal: &crate::features::remote_bridge::recovery::RecoveryJournal,
    device_id: &str,
    host_fingerprint: &str,
    account: &str,
    session_id: &str,
    generation: u64,
    authorized_keys_path: &Path,
    account_is_admin: bool,
    public_key_line: &str,
    tag: &str,
    now: u64,
) -> BridgeResult<(String, String, bool)> {
    use crate::features::remote_bridge::recovery::{
        ManagedResourceKind, OriginalValue, ResourceOwnership, TargetPlatformKind, UndoAction,
    };
    let (canonical, checksum) = format_managed_authorized_key_line(public_key_line, tag)?;
    let resource_id = format!("auth-key:{}:{}", account, &checksum[..12]);
    let scope = if account_is_admin {
        format!("administrators_authorized_keys:{tag}")
    } else {
        format!("authorized_keys:{tag}")
    };
    // 1. Persist pre-write snapshot & intent BEFORE modifying the file (F02).
    journal.record_intent(
        device_id,
        host_fingerprint,
        account,
        TargetPlatformKind::Windows,
        session_id,
        generation,
        &resource_id,
        ManagedResourceKind::DedicatedAuthorizedKey,
        &scope,
        OriginalValue::Absent,
        &canonical,
        ResourceOwnership::ManagedBySession,
        Vec::new(),
        true,
        UndoAction::RemoveLine,
        Some(if account_is_admin {
            "adminSharedAuthorizedKeys".to_owned()
        } else {
            "userAuthorizedKeys".to_owned()
        }),
        None,
        now,
    )?;
    // 2. Append surgically without disturbing existing keys.
    let (written, verified_checksum, added) =
        append_managed_authorized_key(authorized_keys_path, public_key_line, tag)?;
    // 3. Readback verification before marking Applied.
    let readback = read_bounded_text(authorized_keys_path).map_err(|_| "readFailed")?;
    if !readback.lines().any(|line| line.trim() == written) {
        let _ =
            remove_managed_authorized_key_cas(authorized_keys_path, &written, &verified_checksum);
        return Err("writeRolledBack".into());
    }
    journal.mark_applied(
        device_id,
        TargetPlatformKind::Windows,
        &resource_id,
        &written,
        now,
    )?;
    Ok((written, verified_checksum, added))
}

/// Transactional production entry point for revoking a dedicated RouteSpan
/// Ed25519 key from `authorized_keys` and marking the journal record `Restored`.
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn revoke_managed_authorized_key_transactional(
    journal: &crate::features::remote_bridge::recovery::RecoveryJournal,
    device_id: &str,
    account: &str,
    authorized_keys_path: &Path,
    canonical: &str,
    expected_checksum: &str,
    now: u64,
) -> BridgeResult<bool> {
    let removed =
        remove_managed_authorized_key_cas(authorized_keys_path, canonical, expected_checksum)?;
    let resource_id = format!(
        "auth-key:{}:{}",
        account,
        &expected_checksum[..12.min(expected_checksum.len())]
    );
    let _ = journal.mark_restored(
        device_id,
        crate::features::remote_bridge::recovery::TargetPlatformKind::Windows,
        &resource_id,
        now,
    );
    Ok(removed)
}

/// Verified existing-account dedicated SSH public-key initialization outcome (DF-D R06 / F27).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::features::remote_bridge) struct DedicatedKeyInitOutcome {
    pub authorized_keys_path: PathBuf,
    pub canonical_line: String,
    pub checksum: String,
    pub added_new_entry: bool,
}

/// Complete, bounded existing-account dedicated SSH key initialization flow (DF-D R06 / F27):
/// 1. Requires verified host key SHA-256 match (rejects mismatch BEFORE any write).
/// 2. Resolves exact `authorized_keys` vs `administrators_authorized_keys` path for
///    the existing Windows account (never creates a new OS user, never stores passwords,
///    never copies any private key to the target).
/// 3. Persists pre-write intent -> appends ONLY the dedicated Ed25519 public key ->
///    reads back -> marks Applied.
/// 4. Runs real public-key authentication verification (`verify_publickey_auth`); if
///    verification fails, rolls back ONLY the newly added line via CAS while keeping
///    all pre-existing owner keys and ACLs intact.
#[allow(dead_code, clippy::too_many_arguments)]
pub(in crate::features::remote_bridge) fn initialize_dedicated_ssh_key_for_existing_account<F>(
    journal: &crate::features::remote_bridge::recovery::RecoveryJournal,
    device_id: &str,
    observed_host_key_sha256: [u8; 32],
    expected_host_key_sha256: [u8; 32],
    account: &str,
    account_is_admin: bool,
    user_home: &Path,
    program_data: &Path,
    session_id: &str,
    generation: u64,
    dedicated_public_key_line: &str,
    tag: &str,
    now: u64,
    verify_publickey_auth: F,
) -> BridgeResult<DedicatedKeyInitOutcome>
where
    F: FnOnce(&str) -> BridgeResult<()>,
{
    if observed_host_key_sha256 != expected_host_key_sha256 {
        return Err("hostKeyChanged".into());
    }
    if !crate::features::remote_bridge::ssh::safe_ssh_user(account) {
        return Err("invalidRequest".into());
    }
    let host_fp = format!("SHA256:{}", hex::encode(expected_host_key_sha256));
    let auth_keys_path =
        resolve_windows_authorized_keys_path(account_is_admin, user_home, program_data);

    let (canonical_line, checksum, added_new_entry) = install_managed_authorized_key_transactional(
        journal,
        device_id,
        &host_fp,
        account,
        session_id,
        generation,
        &auth_keys_path,
        account_is_admin,
        dedicated_public_key_line,
        tag,
        now,
    )?;

    if let Err(auth_err) = verify_publickey_auth(&canonical_line) {
        if added_new_entry {
            let _ = revoke_managed_authorized_key_transactional(
                journal,
                device_id,
                account,
                &auth_keys_path,
                &canonical_line,
                &checksum,
                now.saturating_add(1),
            );
        }
        return Err(auth_err);
    }

    Ok(DedicatedKeyInitOutcome {
        authorized_keys_path: auth_keys_path,
        canonical_line,
        checksum,
        added_new_entry,
    })
}
