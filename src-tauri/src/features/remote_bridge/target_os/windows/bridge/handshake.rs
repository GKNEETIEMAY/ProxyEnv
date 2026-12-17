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
    let lower = path
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('\\', "/");
    if lower.contains("/etc/ssh/")
        || lower.contains("ssh_host_")
        || path.to_string_lossy().chars().any(char::is_control)
    {
        return Err("unsafePath".into());
    }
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
    if let Some(parent) = path.parent() {
        if let Ok(meta) = fs::symlink_metadata(parent) {
            if meta.file_type().is_symlink() {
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
    }
    Ok(())
}

fn atomic_replace_local_text(path: &Path, content: &str) -> BridgeResult<()> {
    use std::io::Write;
    verify_regular_non_symlink(path)?;
    let parent = path.parent().ok_or("unsafePath")?;
    fs::create_dir_all(parent).map_err(|_| "writeFailed")?;
    verify_regular_non_symlink(path)?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let tmp_name = format!(
        ".{}.routespan-{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("authorized_keys"),
        hex::encode(nonce)
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|_| "writeFailed")?;
        file.write_all(content.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| "writeFailed")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("writeFailed".into());
    }
    Ok(())
}

/// Extracts the Ed25519 public key base64 blob from a valid `authorized_keys`
/// line (ignoring optional leading key options if present before `ssh-ed25519`).
fn extract_ed25519_key_blob(line: &str) -> Option<&str> {
    let trimmed = line.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    for window in parts.windows(2) {
        if window[0] == "ssh-ed25519" {
            let blob = window[1];
            if blob.len() >= 40
                && blob.len() <= 256
                && blob
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            {
                return Some(blob);
            }
        }
    }
    None
}

/// Checks whether `content` already contains a line with the same Ed25519 key
/// blob (even if its comment/tag differs). Returns that existing line if found.
pub(in crate::features::remote_bridge) fn find_existing_ed25519_key_line(
    content: &str,
    target_public_key_line: &str,
) -> Option<String> {
    let target_blob = extract_ed25519_key_blob(target_public_key_line)?;
    content.lines().find_map(|raw| {
        let cleaned = raw.trim().trim_start_matches('\u{feff}');
        (extract_ed25519_key_blob(cleaned) == Some(target_blob)).then(|| cleaned.to_owned())
    })
}

/// Computes updated `authorized_keys` content appending `canonical` while
/// preserving UTF-8 BOM (`\u{feff}`) and CRLF vs LF line endings.
fn append_line_preserving_format(existing: &str, canonical: &str) -> String {
    let line_ending = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut updated = existing.to_owned();
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push_str(line_ending);
    }
    updated.push_str(canonical);
    updated.push_str(line_ending);
    updated
}

/// Surgically removes ONLY the first exact unmodified `canonical` line from
/// `existing`, preserving UTF-8 BOM, CRLF vs LF line endings, and every other
/// line untouched. Returns `None` if the line was not present.
fn remove_exact_line_preserving_format(existing: &str, canonical: &str) -> Option<String> {
    let has_bom = existing.starts_with('\u{feff}');
    let body = existing.strip_prefix('\u{feff}').unwrap_or(existing);
    let line_ending = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let mut removed = false;
    let mut kept = Vec::new();
    for raw_line in body.lines() {
        let stripped = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if stripped == canonical && !removed {
            removed = true;
            continue;
        }
        kept.push(stripped);
    }
    if !removed {
        return None;
    }
    let mut rewritten = String::new();
    if has_bom {
        rewritten.push('\u{feff}');
    }
    if !kept.is_empty() {
        rewritten.push_str(&kept.join(line_ending));
        rewritten.push_str(line_ending);
    }
    Some(rewritten)
}

/// Probe result returned by a remote (or fixture) Windows `authorized_keys`
/// transport (DF-CLOSE-02 / R-01 / R-02 / R-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct RemoteAccountKeyProbe {
    pub account_sid: String,
    pub account_is_admin: bool,
    pub target_path: String,
    pub custom_authorized_keys_configured: bool,
    pub file_exists: bool,
    pub file_sha256: Option<String>,
    pub content: Option<String>,
    pub is_reparse_or_symlink: bool,
}

/// Real remote readback result distinguishing `Absent`, `Present`, and I/O errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::features::remote_bridge) enum RemoteAuthorizedKeysRead {
    Absent,
    Present { content: String, sha256: String },
}

/// Production transport abstraction for inspecting and atomically updating a
/// Windows target's `authorized_keys` / `administrators_authorized_keys`.
pub(in crate::features::remote_bridge) trait TargetAuthorizedKeysTransport:
    Send
{
    fn probe_account_and_authorized_keys(&mut self) -> BridgeResult<RemoteAccountKeyProbe>;
    fn read_authorized_keys(&mut self, remote_path: &str)
        -> BridgeResult<RemoteAuthorizedKeysRead>;
    fn write_authorized_keys_atomic_cas(
        &mut self,
        remote_path: &str,
        expected_sha256: Option<&str>,
        new_content: &str,
        admin_shared_file: bool,
    ) -> BridgeResult<String>;
}

/// Validates that a remote Windows `authorized_keys` path is strictly one of
/// the standard OpenSSH user or admin shared paths and contains no traversal or
/// shell metacharacters.
pub(in crate::features::remote_bridge) fn validate_windows_authorized_keys_remote_path(
    remote_path: &str,
) -> BridgeResult<()> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty()
        || trimmed.len() > 260
        || trimmed.chars().any(char::is_control)
        || trimmed.contains("..")
        || trimmed.contains(['\'', '"', '`', '$', ';', '|', '&', '<', '>'])
    {
        return Err("unsafePath".into());
    }
    let lower = trimmed.to_ascii_lowercase().replace('/', "\\");
    if lower.contains("\\etc\\ssh\\") || lower.contains("ssh_host_") {
        return Err("unsafePath".into());
    }
    let valid_leaf = lower.ends_with("\\.ssh\\authorized_keys")
        || lower.ends_with("\\ssh\\administrators_authorized_keys")
        || lower.ends_with("\\authorized_keys");
    if !valid_leaf {
        return Err("unsafePath".into());
    }
    Ok(())
}

#[cfg(windows)]
fn encode_powershell_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64_bytes(&bytes)
}

/// Real production SSH-backed transport for reading and atomically updating
/// `authorized_keys` / `administrators_authorized_keys` on the remote Windows
/// secondary device (NEVER mutates the primary device's local `~/.ssh`).
#[cfg(windows)]
pub(in crate::features::remote_bridge) struct SshWindowsAuthorizedKeysTransport {
    target_id: String,
    target_fingerprint: String,
}

#[cfg(windows)]
impl SshWindowsAuthorizedKeysTransport {
    pub(in crate::features::remote_bridge) fn new(
        target_id: impl Into<String>,
        target_fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            target_id: target_id.into(),
            target_fingerprint: target_fingerprint.into(),
        }
    }

    fn run_ps_json(&self, script: &str) -> BridgeResult<serde_json::Value> {
        let encoded = encode_powershell_utf16le_base64(script);
        let raw = crate::features::remote_bridge::ssh::run_bound_windows_powershell(
            &self.target_id,
            &self.target_fingerprint,
            &encoded,
            25,
        )?;
        let line = raw
            .lines()
            .rev()
            .find(|l| l.trim().starts_with('{'))
            .ok_or("remoteFailed")?;
        serde_json::from_str(line.trim()).map_err(|_| "remoteFailed".into())
    }
}

#[cfg(windows)]
impl TargetAuthorizedKeysTransport for SshWindowsAuthorizedKeysTransport {
    fn probe_account_and_authorized_keys(&mut self) -> BridgeResult<RemoteAccountKeyProbe> {
        let script = r#"
$ErrorActionPreference = 'Stop'
$id = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$sid = $id.User.Value
$isAdmin = $false
foreach ($g in $id.Groups) {
  if ($g.Value -eq 'S-1-5-32-544') { $isAdmin = $true; break }
}
$customAuthKeys = $false
$sshdCfg = Join-Path $env:ProgramData 'ssh\sshd_config'
if (Test-Path -LiteralPath $sshdCfg) {
  try {
    foreach ($ln in (Get-Content -LiteralPath $sshdCfg -ErrorAction Stop)) {
      $t = $ln.Trim()
      if ($t -eq '' -or $t.StartsWith('#')) { continue }
      if ($t -match '^(?i)AuthorizedKeysFile\s+(.+)$') {
        $val = $Matches[1].Trim().ToLowerInvariant()
        if ($val -ne '.ssh/authorized_keys' -and $val -ne '%programdata%/ssh/administrators_authorized_keys' -and $val -ne '.ssh/authorized_keys .ssh/authorized_keys2') {
          $customAuthKeys = $true
        }
      }
    }
  } catch { }
}
$targetPath = if ($isAdmin) { Join-Path $env:ProgramData 'ssh\administrators_authorized_keys' } else { Join-Path $env:USERPROFILE '.ssh\authorized_keys' }
$parentDir = Split-Path -Parent $targetPath
$isReparse = $false
if (Test-Path -LiteralPath $parentDir) {
  $pAttr = (Get-Item -LiteralPath $parentDir -Force).Attributes
  if (($pAttr -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) { $isReparse = $true }
}
$exists = $false
$sha = $null
$contentB64 = $null
if (-not $isReparse -and (Test-Path -LiteralPath $targetPath)) {
  $item = Get-Item -LiteralPath $targetPath -Force
  if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0 -or $item.PSIsContainer) {
    $isReparse = $true
  } elseif ($item.Length -gt 524288) {
    throw 'oversized'
  } else {
    $exists = $true
    $bytes = [System.IO.File]::ReadAllBytes($targetPath)
    $shaObj = [System.Security.Cryptography.SHA256]::Create()
    $sha = ([BitConverter]::ToString($shaObj.ComputeHash($bytes))).Replace('-', '').ToLowerInvariant()
    $contentB64 = [Convert]::ToBase64String($bytes)
  }
}
@{
  accountSid = $sid
  accountIsAdmin = $isAdmin
  targetPath = $targetPath
  customAuthorizedKeysConfigured = $customAuthKeys
  fileExists = $exists
  fileSha256 = $sha
  contentB64 = $contentB64
  isReparseOrSymlink = $isReparse
} | ConvertTo-Json -Compress
"#;
        let json = self.run_ps_json(script)?;
        let is_reparse = json["isReparseOrSymlink"].as_bool().unwrap_or(true);
        let content = match json["contentB64"].as_str() {
            Some(b64) if !b64.is_empty() => {
                let bytes = decode_base64_standard(b64).ok_or("remoteFailed")?;
                Some(String::from_utf8(bytes).map_err(|_| "remoteFailed")?)
            }
            _ => None,
        };
        Ok(RemoteAccountKeyProbe {
            account_sid: json["accountSid"].as_str().unwrap_or_default().to_owned(),
            account_is_admin: json["accountIsAdmin"].as_bool().unwrap_or(false),
            target_path: json["targetPath"].as_str().unwrap_or_default().to_owned(),
            custom_authorized_keys_configured: json["customAuthorizedKeysConfigured"]
                .as_bool()
                .unwrap_or(false),
            file_exists: json["fileExists"].as_bool().unwrap_or(false),
            file_sha256: json["fileSha256"].as_str().map(ToOwned::to_owned),
            content,
            is_reparse_or_symlink: is_reparse,
        })
    }

    fn read_authorized_keys(
        &mut self,
        remote_path: &str,
    ) -> BridgeResult<RemoteAuthorizedKeysRead> {
        validate_windows_authorized_keys_remote_path(remote_path)?;
        let path_b64 = base64_bytes(remote_path.as_bytes());
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
$targetPath = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{path_b64}'))
$parentDir = Split-Path -Parent $targetPath
if (Test-Path -LiteralPath $parentDir) {{
  $pAttr = (Get-Item -LiteralPath $parentDir -Force).Attributes
  if (($pAttr -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {{ throw 'unsafePath' }}
}}
if (-not (Test-Path -LiteralPath $targetPath)) {{
  @{{ exists = $false }} | ConvertTo-Json -Compress
  exit 0
}}
$item = Get-Item -LiteralPath $targetPath -Force
if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0 -or $item.PSIsContainer) {{ throw 'unsafePath' }}
if ($item.Length -gt 524288) {{ throw 'oversized' }}
$bytes = [System.IO.File]::ReadAllBytes($targetPath)
$shaObj = [System.Security.Cryptography.SHA256]::Create()
$sha = ([BitConverter]::ToString($shaObj.ComputeHash($bytes))).Replace('-', '').ToLowerInvariant()
@{{
  exists = $true
  sha256 = $sha
  contentB64 = [Convert]::ToBase64String($bytes)
}} | ConvertTo-Json -Compress
"#
        );
        let json = self.run_ps_json(&script)?;
        if !json["exists"].as_bool().unwrap_or(false) {
            return Ok(RemoteAuthorizedKeysRead::Absent);
        }
        let sha256 = json["sha256"]
            .as_str()
            .filter(|s| s.len() == 64)
            .ok_or("readFailed")?
            .to_owned();
        let b64 = json["contentB64"].as_str().ok_or("readFailed")?;
        let bytes = decode_base64_standard(b64).ok_or("readFailed")?;
        let content = String::from_utf8(bytes).map_err(|_| "readFailed")?;
        Ok(RemoteAuthorizedKeysRead::Present { content, sha256 })
    }

    fn write_authorized_keys_atomic_cas(
        &mut self,
        remote_path: &str,
        expected_sha256: Option<&str>,
        new_content: &str,
        admin_shared_file: bool,
    ) -> BridgeResult<String> {
        validate_windows_authorized_keys_remote_path(remote_path)?;
        let path_b64 = base64_bytes(remote_path.as_bytes());
        let content_b64 = base64_bytes(new_content.as_bytes());
        let expected_sha = expected_sha256.unwrap_or("");
        let admin_flag = if admin_shared_file { "$true" } else { "$false" };
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
$targetPath = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{path_b64}'))
$newBytes = [Convert]::FromBase64String('{content_b64}')
$expectedSha = '{expected_sha}'
$isAdminShared = {admin_flag}
$parentDir = Split-Path -Parent $targetPath
if (-not (Test-Path -LiteralPath $parentDir)) {{
  New-Item -ItemType Directory -Path $parentDir -Force | Out-Null
}}
$pAttr = (Get-Item -LiteralPath $parentDir -Force).Attributes
if (($pAttr -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {{ throw 'unsafePath' }}
$origAcl = $null
$exists = Test-Path -LiteralPath $targetPath
if ($exists) {{
  $item = Get-Item -LiteralPath $targetPath -Force
  if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0 -or $item.PSIsContainer) {{ throw 'unsafePath' }}
  $curBytes = [System.IO.File]::ReadAllBytes($targetPath)
  $shaObj = [System.Security.Cryptography.SHA256]::Create()
  $curSha = ([BitConverter]::ToString($shaObj.ComputeHash($curBytes))).Replace('-', '').ToLowerInvariant()
  if ($expectedSha -eq '' -or $curSha -ne $expectedSha) {{
    @{{ status = 'conflict' }} | ConvertTo-Json -Compress
    exit 0
  }}
  $origAcl = Get-Acl -LiteralPath $targetPath
}} else {{
  if ($expectedSha -ne '') {{
    @{{ status = 'conflict' }} | ConvertTo-Json -Compress
    exit 0
  }}
}}
$tmpPath = Join-Path $parentDir ('.routespan-' + [Guid]::NewGuid().ToString('N') + '.tmp')
try {{
  $fs = [System.IO.File]::Open($tmpPath, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
  try {{
    $fs.Write($newBytes, 0, $newBytes.Length)
    $fs.Flush($true)
  }} finally {{
    $fs.Dispose()
  }}
  if ($null -ne $origAcl) {{
    Set-Acl -LiteralPath $tmpPath -AclObject $origAcl
  }} elseif ($isAdminShared) {{
    $acl = New-Object System.Security.AccessControl.FileSecurity
    $acl.SetAccessRuleProtection($true, $false)
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule((New-Object System.Security.Principal.SecurityIdentifier('S-1-5-18')), 'FullControl', 'Allow')))
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule((New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-544')), 'FullControl', 'Allow')))
    Set-Acl -LiteralPath $tmpPath -AclObject $acl
  }} else {{
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl = New-Object System.Security.AccessControl.FileSecurity
    $acl.SetAccessRuleProtection($true, $false)
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sid, 'FullControl', 'Allow')))
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule((New-Object System.Security.Principal.SecurityIdentifier('S-1-5-18')), 'FullControl', 'Allow')))
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule((New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-544')), 'FullControl', 'Allow')))
    Set-Acl -LiteralPath $tmpPath -AclObject $acl
  }}
  if ($exists) {{
    [System.IO.File]::Replace($tmpPath, $targetPath, $null)
  }} else {{
    [System.IO.File]::Move($tmpPath, $targetPath)
  }}
}} catch {{
  if (Test-Path -LiteralPath $tmpPath) {{ Remove-Item -LiteralPath $tmpPath -Force -ErrorAction SilentlyContinue }}
  throw
}}
$finalBytes = [System.IO.File]::ReadAllBytes($targetPath)
$shaObj2 = [System.Security.Cryptography.SHA256]::Create()
$finalSha = ([BitConverter]::ToString($shaObj2.ComputeHash($finalBytes))).Replace('-', '').ToLowerInvariant()
@{{ status = 'ok'; sha256 = $finalSha }} | ConvertTo-Json -Compress
"#
        );
        let json = self.run_ps_json(&script)?;
        match json["status"].as_str() {
            Some("ok") => json["sha256"]
                .as_str()
                .filter(|s| s.len() == 64)
                .map(ToOwned::to_owned)
                .ok_or_else(|| "writeFailed".into()),
            Some("conflict") => Err("configConflict".into()),
            _ => Err("writeFailed".into()),
        }
    }
}

/// Local filesystem transport used for deterministic fixture testing (and
/// explicit local path overrides), using atomic temp-file + fsync + rename.
pub(in crate::features::remote_bridge) struct LocalFixtureAuthorizedKeysTransport {
    pub account_sid: String,
    pub account_is_admin: bool,
    pub target_path: PathBuf,
    pub custom_authorized_keys_configured: bool,
}

impl LocalFixtureAuthorizedKeysTransport {
    pub(in crate::features::remote_bridge) fn new(
        target_path: PathBuf,
        account_is_admin: bool,
    ) -> Self {
        Self {
            account_sid: if account_is_admin {
                "S-1-5-21-0-0-0-500".to_owned()
            } else {
                "S-1-5-21-0-0-0-1001".to_owned()
            },
            account_is_admin,
            target_path,
            custom_authorized_keys_configured: false,
        }
    }
}

impl TargetAuthorizedKeysTransport for LocalFixtureAuthorizedKeysTransport {
    fn probe_account_and_authorized_keys(&mut self) -> BridgeResult<RemoteAccountKeyProbe> {
        let is_reparse = verify_regular_non_symlink(&self.target_path).is_err();
        let (file_exists, file_sha256, content) = if !is_reparse && self.target_path.exists() {
            let text = read_bounded_text(&self.target_path).map_err(|_| "readFailed")?;
            let sha = hex::encode(Sha256::digest(text.as_bytes()));
            (true, Some(sha), Some(text))
        } else {
            (false, None, None)
        };
        Ok(RemoteAccountKeyProbe {
            account_sid: self.account_sid.clone(),
            account_is_admin: self.account_is_admin,
            target_path: self.target_path.to_string_lossy().into_owned(),
            custom_authorized_keys_configured: self.custom_authorized_keys_configured,
            file_exists,
            file_sha256,
            content,
            is_reparse_or_symlink: is_reparse,
        })
    }

    fn read_authorized_keys(
        &mut self,
        remote_path: &str,
    ) -> BridgeResult<RemoteAuthorizedKeysRead> {
        let path = Path::new(remote_path);
        verify_regular_non_symlink(path)?;
        if !path.exists() {
            return Ok(RemoteAuthorizedKeysRead::Absent);
        }
        let content = read_bounded_text(path).map_err(|_| "readFailed")?;
        let sha256 = hex::encode(Sha256::digest(content.as_bytes()));
        Ok(RemoteAuthorizedKeysRead::Present { content, sha256 })
    }

    fn write_authorized_keys_atomic_cas(
        &mut self,
        remote_path: &str,
        expected_sha256: Option<&str>,
        new_content: &str,
        _admin_shared_file: bool,
    ) -> BridgeResult<String> {
        let path = Path::new(remote_path);
        verify_regular_non_symlink(path)?;
        match (path.exists(), expected_sha256) {
            (true, Some(expected)) => {
                let current = read_bounded_text(path).map_err(|_| "readFailed")?;
                let actual = hex::encode(Sha256::digest(current.as_bytes()));
                if actual != expected {
                    return Err("configConflict".into());
                }
            }
            (true, None) | (false, Some(_)) => return Err("configConflict".into()),
            (false, None) => {}
        }
        atomic_replace_local_text(path, new_content)?;
        Ok(hex::encode(Sha256::digest(new_content.as_bytes())))
    }
}

#[cfg(windows)]
fn decode_base64_standard(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for (idx, chunk) in clean.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == clean.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else {
            let c = val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            if chunk[3] == b'=' {
                if !is_last {
                    return None;
                }
                out.push((b << 4) | (c >> 2));
            } else {
                let d = val(chunk[3])?;
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

/// Dedicated local Ed25519 keypair stored strictly inside `PrivateDirectory` on
/// the primary device. Private key bytes are never sent to the target device
/// and never placed in logs, journal files, or UI DTOs (DF-CLOSE-02 / R-02).
#[cfg(windows)]
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct DedicatedLocalKeypair {
    pub private_key_path: PathBuf,
    pub public_key_path: PathBuf,
    pub public_key_line: String,
    pub public_key_sha256: String,
}

#[cfg(windows)]
fn push_ssh_string(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
    buf.extend_from_slice(data);
}

#[cfg(windows)]
fn encode_openssh_ed25519_keypair(
    seed: &[u8; 32],
    comment: &str,
) -> BridgeResult<(String, String)> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let pair = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| "stateUnavailable")?;
    let pub_bytes = pair.public_key().as_ref();
    if pub_bytes.len() != 32 {
        return Err("stateUnavailable".into());
    }

    let mut pub_blob = Vec::with_capacity(64);
    push_ssh_string(&mut pub_blob, b"ssh-ed25519");
    push_ssh_string(&mut pub_blob, pub_bytes);
    let pub_b64 = base64_bytes(&pub_blob);
    let public_line = format!("ssh-ed25519 {pub_b64} {comment}");

    let mut check = [0u8; 4];
    getrandom::fill(&mut check).map_err(|_| "stateUnavailable")?;

    let mut priv_section = Vec::with_capacity(200);
    priv_section.extend_from_slice(&check);
    priv_section.extend_from_slice(&check);
    push_ssh_string(&mut priv_section, b"ssh-ed25519");
    push_ssh_string(&mut priv_section, pub_bytes);
    let mut secret_64 = zeroize::Zeroizing::new(Vec::with_capacity(64));
    secret_64.extend_from_slice(seed);
    secret_64.extend_from_slice(pub_bytes);
    push_ssh_string(&mut priv_section, &secret_64);
    push_ssh_string(&mut priv_section, comment.as_bytes());
    let mut pad = 1u8;
    while priv_section.len() % 8 != 0 {
        priv_section.push(pad);
        pad = pad.wrapping_add(1);
    }

    let mut wire = zeroize::Zeroizing::new(Vec::with_capacity(320));
    wire.extend_from_slice(b"openssh-key-v1\0");
    push_ssh_string(&mut wire, b"none");
    push_ssh_string(&mut wire, b"none");
    push_ssh_string(&mut wire, b"");
    wire.extend_from_slice(&1u32.to_be_bytes());
    push_ssh_string(&mut wire, &pub_blob);
    push_ssh_string(&mut wire, &priv_section);

    let encoded = zeroize::Zeroizing::new(base64_bytes(&wire));
    let mut pem = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
    for chunk in encoded.as_bytes().chunks(70) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            pem.push_str(line);
            pem.push('\n');
        }
    }
    pem.push_str("-----END OPENSSH PRIVATE KEY-----\n");
    Ok((pem, public_line))
}

/// Ensures a dedicated RouteSpan Ed25519 SSH keypair exists inside the NTFS
/// owner-protected `PrivateDirectory` on the primary device (DF-CLOSE-02 / R-02).
#[cfg(windows)]
#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn ensure_local_dedicated_ssh_keypair(
    private_dir: &super::safety::local_files::PrivateDirectory,
    key_name: &str,
    tag: &str,
) -> BridgeResult<DedicatedLocalKeypair> {
    if key_name.is_empty()
        || !key_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        || !tag.starts_with("routespan-managed-")
        || tag.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalidRequest".into());
    }
    let pub_name = format!("{key_name}.pub");
    let priv_path = private_dir.path().join(key_name);
    let pub_path = private_dir.path().join(&pub_name);

    if priv_path.exists() && pub_path.exists() {
        let _priv_bytes = private_dir
            .read_verified(key_name, 8192)
            .map_err(|_| "identityFileInvalid")?;
        let pub_bytes = private_dir
            .read_verified(&pub_name, 2048)
            .map_err(|_| "identityFileInvalid")?;
        let pub_text = String::from_utf8(pub_bytes).map_err(|_| "identityFileInvalid")?;
        let (canonical, checksum) = format_managed_authorized_key_line(&pub_text, tag)?;
        return Ok(DedicatedLocalKeypair {
            private_key_path: priv_path,
            public_key_path: pub_path,
            public_key_line: canonical,
            public_key_sha256: checksum,
        });
    }

    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *seed).map_err(|_| "stateUnavailable")?;
    let (pem, public_line) = encode_openssh_ed25519_keypair(&seed, tag)?;
    let (canonical, checksum) = format_managed_authorized_key_line(&public_line, tag)?;
    private_dir
        .write_atomic(key_name, pem.as_bytes(), priv_path.exists())
        .map_err(|_| "writeFailed")?;
    private_dir
        .write_atomic(
            &pub_name,
            format!("{canonical}\n").as_bytes(),
            pub_path.exists(),
        )
        .map_err(|_| "writeFailed")?;
    Ok(DedicatedLocalKeypair {
        private_key_path: priv_path,
        public_key_path: pub_path,
        public_key_line: canonical,
        public_key_sha256: checksum,
    })
}

/// Appends ONLY a dedicated RouteSpan-managed Ed25519 public key entry using
/// atomic temp-file + fsync + rename, preserving BOM & CRLF/LF and rejecting
/// duplicate Ed25519 key blobs (D-F04 / T13 / DF-CLOSE-02 R-02).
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
    if find_existing_ed25519_key_line(&existing, &canonical).is_some() {
        return Ok((canonical, checksum, false));
    }
    let updated = append_line_preserving_format(&existing, &canonical);
    atomic_replace_local_text(path, &updated)?;
    Ok((canonical, checksum, true))
}

/// Surgically removes ONLY the exact unmodified RouteSpan-managed public key
/// line matching `canonical` + `expected_checksum` (CAS) via atomic temp-file
/// + fsync + rename, preserving BOM, CRLF/LF, and every pre-existing key.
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
    let Some(rewritten) = remove_exact_line_preserving_format(&existing, canonical) else {
        return Ok(false);
    };
    atomic_replace_local_text(path, &rewritten)?;
    Ok(true)
}

/// Transactional transport-backed entry point for installing a dedicated
/// RouteSpan Ed25519 key into remote Windows `authorized_keys` /
/// `administrators_authorized_keys` (DF-CLOSE-02 / R-01 / R-02 / R-03 / R-04):
/// 1. Probes remote account SID, admin group (`S-1-5-32-544`), `sshd_config`,
///    and live `authorized_keys` BEFORE recording journal intent!
/// 2. Rejects symlinks/reparse points, custom `AuthorizedKeysFile`, or
///    unapproved `administrators_authorized_keys` writes.
/// 3. If the same Ed25519 key blob ALREADY exists, records it as
///    `OriginalValue::Known(existing)` + `ExternalManual` + `ManualOnly`
///    (NO duplicate write, NO automatic deletion on disconnect!).
/// 4. Otherwise records `RecoveryJournal::record_intent` BEFORE mutating,
///    writes via atomic CAS preserving CRLF/BOM/ACL, reads back remotely,
///    and propagates `mark_applied` errors (never swallowed).
#[allow(clippy::too_many_arguments)]
pub(in crate::features::remote_bridge) fn install_managed_authorized_key_via_transport(
    transport: &mut dyn TargetAuthorizedKeysTransport,
    journal: &crate::features::remote_bridge::recovery::RecoveryJournal,
    device_id: &str,
    host_fingerprint: &str,
    account: &str,
    session_id: &str,
    generation: u64,
    admin_shared_authorized: bool,
    public_key_line: &str,
    tag: &str,
    now: u64,
) -> BridgeResult<(String, String, bool, String)> {
    use crate::features::remote_bridge::recovery::{
        ManagedResourceKind, OriginalValue, ResourceOwnership, TargetPlatformKind, UndoAction,
    };
    let (canonical, checksum) = format_managed_authorized_key_line(public_key_line, tag)?;
    let probe = transport.probe_account_and_authorized_keys()?;
    if probe.is_reparse_or_symlink {
        return Err("unsafePath".into());
    }
    if probe.custom_authorized_keys_configured {
        return Err("authorizedKeysCustomConfigUnsupported".into());
    }
    if probe.account_is_admin && !admin_shared_authorized {
        return Err("adminSharedAuthorizedKeysApprovalRequired".into());
    }

    let resource_id = format!("auth-key:{}:{}", account, &checksum[..12]);
    let scope = if probe.account_is_admin {
        format!("administrators_authorized_keys:{tag}")
    } else {
        format!("authorized_keys:{tag}")
    };
    let approved_scope = Some(if probe.account_is_admin {
        "adminSharedAuthorizedKeys".to_owned()
    } else {
        "userAuthorizedKeys".to_owned()
    });
    let existing_content = probe.content.as_deref().unwrap_or("");

    // R-02: Detect pre-existing same Ed25519 key BEFORE recording intent or writing!
    if let Some(existing_line) = find_existing_ed25519_key_line(existing_content, &canonical) {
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
            OriginalValue::Known(existing_line.clone()),
            &existing_line,
            ResourceOwnership::ExternalManual,
            Vec::new(),
            false,
            UndoAction::ManualOnly,
            approved_scope,
            Some("Pre-existing SSH public key detected; RouteSpan will not remove it.".to_owned()),
            now,
        )?;
        journal.mark_applied(
            device_id,
            TargetPlatformKind::Windows,
            &resource_id,
            &existing_line,
            now,
        )?;
        return Ok((existing_line, checksum, false, probe.target_path));
    }

    // 1. Persist pre-write snapshot & intent BEFORE modifying the remote file.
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
        approved_scope,
        None,
        now,
    )?;

    // 2. Append surgically via atomic CAS preserving BOM/CRLF/ACL.
    let updated = append_line_preserving_format(existing_content, &canonical);
    let written_sha = transport.write_authorized_keys_atomic_cas(
        &probe.target_path,
        probe.file_sha256.as_deref(),
        &updated,
        probe.account_is_admin,
    )?;

    // 3. Real remote readback verification before marking Applied.
    let readback_ok = match transport.read_authorized_keys(&probe.target_path) {
        Ok(RemoteAuthorizedKeysRead::Present { content, .. }) => content
            .lines()
            .any(|line| line.trim().trim_start_matches('\u{feff}') == canonical),
        _ => false,
    };
    if !readback_ok {
        // Attempt surgical rollback of ONLY the newly added line and verify readback.
        if let Ok(RemoteAuthorizedKeysRead::Present { content, sha256 }) =
            transport.read_authorized_keys(&probe.target_path)
        {
            if let Some(reverted) = remove_exact_line_preserving_format(&content, &canonical) {
                if transport
                    .write_authorized_keys_atomic_cas(
                        &probe.target_path,
                        Some(&sha256),
                        &reverted,
                        probe.account_is_admin,
                    )
                    .is_ok()
                {
                    if let Ok(RemoteAuthorizedKeysRead::Present {
                        content: post_rb, ..
                    }) = transport.read_authorized_keys(&probe.target_path)
                    {
                        if !post_rb
                            .lines()
                            .any(|line| line.trim().trim_start_matches('\u{feff}') == canonical)
                        {
                            let _ = journal.mark_restored(
                                device_id,
                                TargetPlatformKind::Windows,
                                &resource_id,
                                now,
                            );
                        }
                    }
                }
            }
        }
        let _ = written_sha;
        return Err("writeRolledBack".into());
    }

    journal.mark_applied(
        device_id,
        TargetPlatformKind::Windows,
        &resource_id,
        &canonical,
        now,
    )?;
    Ok((canonical, checksum, true, probe.target_path))
}

/// Transactional transport-backed revocation: removes ONLY the exact unmodified
/// RouteSpan-managed line via atomic CAS, verifies remote readback confirms the
/// line is actually absent, and ONLY THEN marks the journal record `Restored`!
/// If rollback or readback fails, the record remains `Pending` (NEVER `Restored`).
#[allow(clippy::too_many_arguments)]
pub(in crate::features::remote_bridge) fn revoke_managed_authorized_key_via_transport(
    transport: &mut dyn TargetAuthorizedKeysTransport,
    journal: &crate::features::remote_bridge::recovery::RecoveryJournal,
    device_id: &str,
    account: &str,
    remote_path: &str,
    admin_shared_file: bool,
    canonical: &str,
    expected_checksum: &str,
    now: u64,
) -> BridgeResult<bool> {
    if hex::encode(Sha256::digest(canonical.as_bytes())) != expected_checksum {
        return Err("configConflict".into());
    }
    let resource_id = format!(
        "auth-key:{}:{}",
        account,
        &expected_checksum[..12.min(expected_checksum.len())]
    );
    let removed = match transport.read_authorized_keys(remote_path)? {
        RemoteAuthorizedKeysRead::Absent => false,
        RemoteAuthorizedKeysRead::Present { content, sha256 } => {
            if let Some(rewritten) = remove_exact_line_preserving_format(&content, canonical) {
                transport.write_authorized_keys_atomic_cas(
                    remote_path,
                    Some(&sha256),
                    &rewritten,
                    admin_shared_file,
                )?;
                // Mandatory readback verification: confirm line is truly absent!
                match transport.read_authorized_keys(remote_path)? {
                    RemoteAuthorizedKeysRead::Absent => true,
                    RemoteAuthorizedKeysRead::Present {
                        content: after_text,
                        ..
                    } => {
                        if after_text
                            .lines()
                            .any(|l| l.trim().trim_start_matches('\u{feff}') == canonical)
                        {
                            return Err("readVerificationFailed".into());
                        }
                        true
                    }
                }
            } else {
                false
            }
        }
    };
    journal.mark_restored(
        device_id,
        crate::features::remote_bridge::recovery::TargetPlatformKind::Windows,
        &resource_id,
        now,
    )?;
    Ok(removed)
}

/// Legacy local-path transactional wrapper retained for unit tests; delegates
/// directly to `install_managed_authorized_key_via_transport`.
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
    let mut transport = LocalFixtureAuthorizedKeysTransport::new(
        authorized_keys_path.to_path_buf(),
        account_is_admin,
    );
    let (written, checksum, added, _path) = install_managed_authorized_key_via_transport(
        &mut transport,
        journal,
        device_id,
        host_fingerprint,
        account,
        session_id,
        generation,
        account_is_admin,
        public_key_line,
        tag,
        now,
    )?;
    Ok((written, checksum, added))
}

/// Legacy local-path revocation wrapper retained for unit tests; delegates
/// directly to `revoke_managed_authorized_key_via_transport`.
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
    let mut transport =
        LocalFixtureAuthorizedKeysTransport::new(authorized_keys_path.to_path_buf(), false);
    revoke_managed_authorized_key_via_transport(
        &mut transport,
        journal,
        device_id,
        account,
        &authorized_keys_path.to_string_lossy(),
        false,
        canonical,
        expected_checksum,
        now,
    )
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

/// Complete, transport-backed existing-account dedicated SSH key initialization
/// flow (DF-D R06 / F27 / DF-CLOSE-02 R-01..R-04).
#[allow(dead_code, clippy::too_many_arguments)]
pub(in crate::features::remote_bridge) fn initialize_dedicated_ssh_key_via_transport<F>(
    transport: &mut dyn TargetAuthorizedKeysTransport,
    journal: &crate::features::remote_bridge::recovery::RecoveryJournal,
    device_id: &str,
    observed_host_key_sha256: [u8; 32],
    expected_host_key_sha256: [u8; 32],
    account: &str,
    admin_shared_authorized: bool,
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
    let (canonical_line, checksum, added_new_entry, remote_path) =
        install_managed_authorized_key_via_transport(
            transport,
            journal,
            device_id,
            &host_fp,
            account,
            session_id,
            generation,
            admin_shared_authorized,
            dedicated_public_key_line,
            tag,
            now,
        )?;

    if let Err(auth_err) = verify_publickey_auth(&canonical_line) {
        if added_new_entry {
            // Only mark Restored if CAS removal + readback both confirm absence!
            // If rollback fails, record stays Pending in RecoveryJournal.
            let _ = revoke_managed_authorized_key_via_transport(
                transport,
                journal,
                device_id,
                account,
                &remote_path,
                admin_shared_authorized,
                &canonical_line,
                &checksum,
                now.saturating_add(1),
            );
        }
        return Err(auth_err);
    }

    Ok(DedicatedKeyInitOutcome {
        authorized_keys_path: PathBuf::from(remote_path),
        canonical_line,
        checksum,
        added_new_entry,
    })
}

/// Legacy local-path wrapper for existing-account dedicated SSH key initialization
/// retained for fixture tests; delegates directly to `initialize_dedicated_ssh_key_via_transport`.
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
    let auth_keys_path =
        resolve_windows_authorized_keys_path(account_is_admin, user_home, program_data);
    let mut transport = LocalFixtureAuthorizedKeysTransport::new(auth_keys_path, account_is_admin);
    initialize_dedicated_ssh_key_via_transport(
        &mut transport,
        journal,
        device_id,
        observed_host_key_sha256,
        expected_host_key_sha256,
        account,
        account_is_admin,
        session_id,
        generation,
        dedicated_public_key_line,
        tag,
        now,
        verify_publickey_auth,
    )
}

#[cfg(all(test, windows))]
mod df_close_02_tests {
    use super::*;
    use crate::features::remote_bridge::recovery::{
        model::ResourceState, OriginalValue, RecoveryJournal, ResourceOwnership,
        TargetPlatformKind, UndoAction,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "routespan-df02-hs-{}-{}-{}",
                tag,
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn df_close_02_preexisting_ed25519_key_recorded_external_manual_never_duplicated() {
        let tmp = TempDir::new("preexisting-key");
        let journal = RecoveryJournal::open_at(tmp.0.join("journal"));
        let auth_keys = tmp.0.join("authorized_keys");
        let existing_key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanManagedKey0000002 owner@existing";
        fs::write(&auth_keys, format!("\u{feff}{existing_key}\r\n")).unwrap();

        let mut transport = LocalFixtureAuthorizedKeysTransport::new(auth_keys.clone(), false);
        let (line, _sum, added, _path) = install_managed_authorized_key_via_transport(
            &mut transport,
            &journal,
            "win-preexist",
            "SHA256:host-1",
            "alice",
            "sess-1",
            1,
            false,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanManagedKey0000002",
            "routespan-managed-dup",
            1000,
        )
        .expect("preexisting key should not fail");
        assert!(!added, "same Ed25519 blob must NOT be duplicated");
        assert_eq!(line, existing_key);

        let profile = journal
            .load_profile("win-preexist", TargetPlatformKind::Windows, 1001)
            .unwrap();
        let rec = profile.records.first().unwrap();
        assert_eq!(rec.ownership, ResourceOwnership::ExternalManual);
        assert_eq!(rec.undo_action, UndoAction::ManualOnly);
        assert!(!rec.can_auto_restore());
        assert_eq!(
            rec.original_value,
            OriginalValue::Known(existing_key.to_owned())
        );
        // File content must remain byte-for-byte unchanged (BOM + CRLF intact).
        assert_eq!(
            fs::read_to_string(&auth_keys).unwrap(),
            format!("\u{feff}{existing_key}\r\n")
        );
    }

    #[test]
    fn df_close_02_admin_shared_file_requires_explicit_approval_and_custom_cfg_blocks() {
        let tmp = TempDir::new("admin-gate");
        let journal = RecoveryJournal::open_at(tmp.0.join("journal"));
        let auth_keys = tmp.0.join("administrators_authorized_keys");

        let mut transport = LocalFixtureAuthorizedKeysTransport::new(auth_keys.clone(), true);
        let err = install_managed_authorized_key_via_transport(
            &mut transport,
            &journal,
            "win-admin",
            "SHA256:host-2",
            "admin",
            "sess-2",
            1,
            false, // NOT explicitly authorized!
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanAdminKey0000000003",
            "routespan-managed-adm",
            2000,
        )
        .unwrap_err();
        assert_eq!(err, "adminSharedAuthorizedKeysApprovalRequired");
        assert!(!auth_keys.exists());

        // Custom sshd_config AuthorizedKeysFile also fails closed.
        transport.custom_authorized_keys_configured = true;
        let err2 = install_managed_authorized_key_via_transport(
            &mut transport,
            &journal,
            "win-admin",
            "SHA256:host-2",
            "admin",
            "sess-2",
            1,
            true,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanAdminKey0000000003",
            "routespan-managed-adm",
            2001,
        )
        .unwrap_err();
        assert_eq!(err2, "authorizedKeysCustomConfigUnsupported");
    }

    #[test]
    fn df_close_02_crlf_and_bom_preserved_across_append_and_cas_remove() {
        let tmp = TempDir::new("crlf-bom");
        let auth_keys = tmp.0.join("authorized_keys");
        let original =
            "\u{feff}ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExistingOwnerKey0000000001 owner@pc\r\n";
        fs::write(&auth_keys, original).unwrap();

        let (canonical, checksum, added) = append_managed_authorized_key(
            &auth_keys,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanManagedKey0000009",
            "routespan-managed-crlf",
        )
        .unwrap();
        assert!(added);
        let after_append = fs::read_to_string(&auth_keys).unwrap();
        assert!(after_append.starts_with('\u{feff}'));
        assert!(after_append.ends_with("\r\n"));
        assert!(!after_append.replace("\r\n", "").contains('\n'));

        assert!(remove_managed_authorized_key_cas(&auth_keys, &canonical, &checksum).unwrap());
        assert_eq!(fs::read_to_string(&auth_keys).unwrap(), original);
    }

    #[test]
    fn df_close_02_failed_rollback_leaves_record_pending_never_restored() {
        struct FailRollbackTransport {
            content: Option<String>,
            sha: Option<String>,
            writes: usize,
        }
        impl TargetAuthorizedKeysTransport for FailRollbackTransport {
            fn probe_account_and_authorized_keys(&mut self) -> BridgeResult<RemoteAccountKeyProbe> {
                Ok(RemoteAccountKeyProbe {
                    account_sid: "S-1-5-21-1-2-3-1001".into(),
                    account_is_admin: false,
                    target_path: r"C:\Users\alice\.ssh\authorized_keys".into(),
                    custom_authorized_keys_configured: false,
                    file_exists: self.content.is_some(),
                    file_sha256: self.sha.clone(),
                    content: self.content.clone(),
                    is_reparse_or_symlink: false,
                })
            }
            fn read_authorized_keys(&mut self, _: &str) -> BridgeResult<RemoteAuthorizedKeysRead> {
                match (&self.content, &self.sha) {
                    (Some(c), Some(s)) => Ok(RemoteAuthorizedKeysRead::Present {
                        content: c.clone(),
                        sha256: s.clone(),
                    }),
                    _ => Ok(RemoteAuthorizedKeysRead::Absent),
                }
            }
            fn write_authorized_keys_atomic_cas(
                &mut self,
                _: &str,
                _: Option<&str>,
                new_content: &str,
                _: bool,
            ) -> BridgeResult<String> {
                self.writes += 1;
                if self.writes == 1 {
                    let sha = hex::encode(Sha256::digest(new_content.as_bytes()));
                    self.content = Some(new_content.to_owned());
                    self.sha = Some(sha.clone());
                    Ok(sha)
                } else {
                    Err("sshTimeout".into())
                }
            }
        }

        let tmp = TempDir::new("rollback-pending");
        let journal = RecoveryJournal::open_at(tmp.0.join("journal"));
        let mut transport = FailRollbackTransport {
            content: None,
            sha: None,
            writes: 0,
        };
        let sha = [0x42u8; 32];
        let err = initialize_dedicated_ssh_key_via_transport(
            &mut transport,
            &journal,
            "win-rb-fail",
            sha,
            sha,
            "alice",
            false,
            "sess-rb",
            1,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanRollbackFail00001",
            "routespan-managed-rbf",
            3000,
            |_| Err("sshAuth".into()),
        )
        .unwrap_err();
        assert_eq!(err, "sshAuth");
        let profile = journal
            .load_profile("win-rb-fail", TargetPlatformKind::Windows, 3001)
            .unwrap();
        let rec = profile.records.first().unwrap();
        assert_ne!(
            rec.state,
            ResourceState::Restored,
            "unverified rollback MUST NOT mark record Restored"
        );
    }

    #[test]
    fn df_close_02_dedicated_local_keypair_stored_in_private_dir_and_valid_for_openssh() {
        let tmp = TempDir::new("local-keypair");
        let priv_root = tmp.0.join("private_keys");
        let private_dir = super::super::safety::local_files::PrivateDirectory::new(
            &priv_root,
            true,
            windows::Win32::Foundation::GENERIC_READ.0
                | windows::Win32::Foundation::GENERIC_WRITE.0,
        )
        .expect("create NTFS owner-protected PrivateDirectory");
        let kp = ensure_local_dedicated_ssh_keypair(
            &private_dir,
            "routespan_win_dedicated",
            "routespan-managed-kp1",
        )
        .expect("generate dedicated Ed25519 keypair");
        assert!(kp.private_key_path.exists());
        assert!(kp.public_key_path.exists());
        assert!(kp.public_key_line.starts_with("ssh-ed25519 "));
        assert!(kp.public_key_line.ends_with(" routespan-managed-kp1"));

        // Verify idempotent reload returns identical keypair.
        let kp2 = ensure_local_dedicated_ssh_keypair(
            &private_dir,
            "routespan_win_dedicated",
            "routespan-managed-kp1",
        )
        .expect("reload existing keypair");
        assert_eq!(kp2.public_key_line, kp.public_key_line);

        // Verify Windows system ssh-keygen.exe accepts our OpenSSH v1 private key!
        let ssh_keygen =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
                .join("System32\\OpenSSH\\ssh-keygen.exe");
        if ssh_keygen.exists() {
            let output = std::process::Command::new(ssh_keygen)
                .args(["-y", "-f"])
                .arg(&kp.private_key_path)
                .output()
                .expect("run ssh-keygen -y");
            assert!(
                output.status.success(),
                "ssh-keygen -y failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let derived = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let expected_blob = extract_ed25519_key_blob(&kp.public_key_line).unwrap();
            assert_eq!(
                extract_ed25519_key_blob(&derived),
                Some(expected_blob),
                "OpenSSH ssh-keygen -y must derive exact matching Ed25519 public key"
            );
        }
    }
}
