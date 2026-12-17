//! Surgical line-level `known_hosts` management and isolated approval
//! transaction (D-F11 / T25 / DF-CLOSE-02 R-04).
//!
//! Invariants:
//! - NEVER executes `ssh-keygen -R` (which strips all matching host entries,
//!   including pre-existing user entries for the same IP or hostname).
//! - NEVER touches system host key files (`/etc/ssh/ssh_host_*` or
//!   `C:\ProgramData\ssh\ssh_host_*`).
//! - NEVER follows symlinks or Windows reparse points.
//! - NEVER diffs a shared global `known_hosts` file before/after SSH to claim
//!   all newly appearing lines (which misattributes concurrent writes by other
//!   processes). Instead, verifies every staged line cryptographically against
//!   the bound `(host, port)` (plaintext or OpenSSH `|1|...` HMAC-SHA1 hash)
//!   AND the user-confirmed `SHA256:...` key fingerprint, records `RecoveryJournal`
//!   intent BEFORE writing, atomically merges under `KNOWN_HOSTS_FILE_LOCK`,
//!   reads back, and propagates journal persistence failures visibly.
//! - Removes ONLY the exact unmodified RouteSpan-owned line matching
//!   `(host_pattern, key_type, key_blob)` and its recorded SHA-256 digest (CAS).

use super::{
    journal::RecoveryJournal,
    model::{
        checksum_value, ManagedResourceKind, OriginalValue, ResourceOwnership, TargetPlatformKind,
        UndoAction,
    },
};
use crate::features::remote_bridge::{base64_bytes, BridgeResult};
use ring::hmac;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static KNOWN_HOSTS_FILE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn known_hosts_lock() -> BridgeResult<std::sync::MutexGuard<'static, ()>> {
    KNOWN_HOSTS_FILE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "stateUnavailable".into())
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedKnownHostEntry {
    pub canonical_line: String,
    pub line_checksum: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownHostsRemovalOutcome {
    Removed,
    AlreadyAbsent,
    ConflictModified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedKnownHostsCommitOutcome {
    pub added_lines: Vec<String>,
    pub preexisting_lines: Vec<String>,
    pub ignored_unrelated_count: usize,
}

fn is_forbidden_system_host_key_path(path: &Path) -> bool {
    let lower = path
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('\\', "/");
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    file_name.starts_with("ssh_host_")
        || lower.contains("/etc/ssh/")
        || lower.contains("/programdata/ssh/ssh_host")
}

fn check_regular_non_symlink_path(path: &Path) -> BridgeResult<()> {
    if is_forbidden_system_host_key_path(path) {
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

/// Strict standard Base64 decoder (RFC 4648) with zero extra crate dependencies.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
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
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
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

/// Computes OpenSSH's exact `SHA256:<unpadded-base64>` host key fingerprint
/// from a Base64-encoded public key wire blob in `known_hosts`.
pub fn openssh_key_blob_sha256_fingerprint(key_blob_b64: &str) -> Option<String> {
    let decoded = decode_base64(key_blob_b64.trim())?;
    let digest = Sha256::digest(&decoded);
    let b64 = base64_bytes(&digest);
    Some(format!("SHA256:{}", b64.trim_end_matches('=')))
}

fn canonical_host_token(host: &str, port: u16) -> String {
    let lower = host.trim().to_ascii_lowercase();
    if port == 22 {
        lower
    } else {
        format!("[{lower}]:{port}")
    }
}

/// Verifies whether a `known_hosts` host pattern field matches `(host, port)`,
/// supporting BOTH plaintext host/port tokens AND OpenSSH `HashKnownHosts`
/// `|1|<base64-salt>|<base64-hmac-sha1>` entries.
pub fn known_host_pattern_matches(patterns: &str, host: &str, port: u16) -> bool {
    let expected = canonical_host_token(host, port);
    let bracketed_22 = (port == 22).then(|| format!("[{}]:22", host.trim().to_ascii_lowercase()));

    for token in patterns.split(',') {
        let token = token.trim();
        if token.is_empty() || token.starts_with('!') || token == "*" {
            continue;
        }
        if let Some(rest) = token.strip_prefix("|1|") {
            let Some((salt_b64, expected_hash_b64)) = rest.split_once('|') else {
                continue;
            };
            let (Some(salt), Some(expected_mac)) =
                (decode_base64(salt_b64), decode_base64(expected_hash_b64))
            else {
                continue;
            };
            let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &salt);
            if hmac::verify(&key, expected.as_bytes(), &expected_mac).is_ok() {
                return true;
            }
            if let Some(ref b22) = bracketed_22 {
                if hmac::verify(&key, b22.as_bytes(), &expected_mac).is_ok() {
                    return true;
                }
            }
        } else if token.eq_ignore_ascii_case(&expected)
            || bracketed_22
                .as_deref()
                .is_some_and(|b22| token.eq_ignore_ascii_case(b22))
        {
            return true;
        }
    }
    false
}

/// Parses a non-comment `known_hosts` line into `(patterns, key_type, key_blob)`
/// (ignoring optional `@marker` lines like `@revoked` or `@cert-authority`).
fn parse_standard_known_host_line(line: &str) -> Option<(&str, &str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('@') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let patterns = parts.next()?;
    let key_type = parts.next()?;
    let key_blob = parts.next()?;
    Some((patterns, key_type, key_blob))
}

#[allow(dead_code)]
pub fn format_known_host_line(
    host_pattern: &str,
    key_type: &str,
    key_base64: &str,
    comment_tag: &str,
) -> BridgeResult<ManagedKnownHostEntry> {
    let host = host_pattern.trim();
    let ktype = key_type.trim();
    let blob = key_base64.trim();
    let tag = comment_tag.trim();
    if host.is_empty()
        || ktype.is_empty()
        || blob.is_empty()
        || tag.is_empty()
        || [host, ktype, blob, tag]
            .iter()
            .any(|part| part.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err("invalidRequest".into());
    }
    let canonical_line = format!("{host} {ktype} {blob} {tag}");
    let line_checksum = checksum_value(&canonical_line);
    Ok(ManagedKnownHostEntry {
        canonical_line,
        line_checksum,
    })
}

fn atomic_replace_text(path: &Path, content: &str) -> BridgeResult<()> {
    let parent = path.parent().ok_or("unsafePath")?;
    fs::create_dir_all(parent).map_err(|_| "writeFailed")?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let tmp_name = format!(
        ".{}.routespan-{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("known_hosts"),
        hex::encode(nonce)
    );
    let tmp_path: PathBuf = parent.join(tmp_name);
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

/// Transactional, target-bound `known_hosts` commit (DF-CLOSE-02 / R-04):
/// 1. Reads candidate lines from an isolated per-session staged file (or
///    verified candidate slice) and filters STRICTLY by:
///    - `(expected_host, expected_port)` match (plaintext or `|1|...` hash)
///    - `confirmed_key_sha256` match on the decoded public key blob.
///      Any unrelated host or non-matching key is strictly ignored.
/// 2. Under `KNOWN_HOSTS_FILE_LOCK`, reads current `global_known_hosts_path`
///    (preserving concurrent edits by other clients & hashed lines!).
/// 3. Treats already-present matching keys as `PreExisting` (never duplicated,
///    never claimed as `ManagedBySession`).
/// 4. Persists `RecoveryJournal::record_intent` BEFORE modifying `global_known_hosts_path`.
/// 5. Atomically merges ONLY the newly approved line(s), verifies real readback,
///    and calls `RecoveryJournal::mark_applied` — NEVER swallowing journal errors!
#[allow(clippy::too_many_arguments)]
pub fn commit_staged_known_hosts_transactional(
    journal: &RecoveryJournal,
    target_id: &str,
    target_fingerprint: &str,
    account: &str,
    platform: TargetPlatformKind,
    session_id: &str,
    generation: u64,
    staged_path: &Path,
    global_known_hosts_path: &Path,
    expected_host: &str,
    expected_port: u16,
    confirmed_key_sha256: Option<&str>,
    now: u64,
) -> BridgeResult<StagedKnownHostsCommitOutcome> {
    check_regular_non_symlink_path(staged_path)?;
    if !staged_path.exists() {
        return Ok(StagedKnownHostsCommitOutcome {
            added_lines: Vec::new(),
            preexisting_lines: Vec::new(),
            ignored_unrelated_count: 0,
        });
    }
    let staged_text = fs::read_to_string(staged_path).map_err(|_| "readFailed")?;
    let mut verified_candidates: Vec<String> = Vec::new();
    let mut ignored_unrelated_count = 0usize;

    for raw_line in staged_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((patterns, _key_type, key_blob)) = parse_standard_known_host_line(trimmed) else {
            ignored_unrelated_count += 1;
            continue;
        };
        if !known_host_pattern_matches(patterns, expected_host, expected_port) {
            ignored_unrelated_count += 1;
            continue;
        }
        if let Some(expected_fp) = confirmed_key_sha256.filter(|s| !s.trim().is_empty()) {
            let Some(actual_fp) = openssh_key_blob_sha256_fingerprint(key_blob) else {
                ignored_unrelated_count += 1;
                continue;
            };
            if !actual_fp.eq_ignore_ascii_case(expected_fp.trim()) {
                ignored_unrelated_count += 1;
                continue;
            }
        }
        if !verified_candidates
            .iter()
            .any(|existing| existing == trimmed)
        {
            verified_candidates.push(trimmed.to_owned());
        }
    }

    if verified_candidates.is_empty() {
        return Ok(StagedKnownHostsCommitOutcome {
            added_lines: Vec::new(),
            preexisting_lines: Vec::new(),
            ignored_unrelated_count,
        });
    }

    let _guard = known_hosts_lock()?;
    check_regular_non_symlink_path(global_known_hosts_path)?;
    let existing_global = if global_known_hosts_path.exists() {
        fs::read_to_string(global_known_hosts_path).map_err(|_| "readFailed")?
    } else {
        String::new()
    };

    let line_ending = if existing_global.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut to_add: Vec<(String, String, String)> = Vec::new();
    let mut preexisting_lines: Vec<String> = Vec::new();

    for candidate in verified_candidates {
        let Some((_, cand_type, cand_blob)) = parse_standard_known_host_line(&candidate) else {
            continue;
        };
        let already_in_global = existing_global.lines().any(|existing_line| {
            let Some((ex_pat, ex_type, ex_blob)) = parse_standard_known_host_line(existing_line)
            else {
                return false;
            };
            known_host_pattern_matches(ex_pat, expected_host, expected_port)
                && ex_type == cand_type
                && ex_blob == cand_blob
        });
        if already_in_global {
            preexisting_lines.push(candidate);
        } else {
            let checksum = checksum_value(&candidate);
            let resource_id = format!("known-host:{}", &checksum[..12]);
            to_add.push((candidate, checksum, resource_id));
        }
    }

    if to_add.is_empty() {
        return Ok(StagedKnownHostsCommitOutcome {
            added_lines: Vec::new(),
            preexisting_lines,
            ignored_unrelated_count,
        });
    }

    // 1. Record write intent in RecoveryJournal BEFORE touching global known_hosts!
    // If journal persistence fails, abort immediately with zero file mutations.
    for (line, checksum, resource_id) in &to_add {
        let scope = format!("known_hosts:{}", &checksum[..12]);
        journal.record_intent(
            target_id,
            target_fingerprint,
            account,
            platform,
            session_id,
            generation,
            resource_id,
            ManagedResourceKind::KnownHostsEntry,
            &scope,
            OriginalValue::Absent,
            line,
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RemoveLine,
            Some(canonical_host_token(expected_host, expected_port)),
            None,
            now,
        )?;
    }

    // 2. Atomically merge ONLY the newly approved lines while preserving every
    // existing line, comment, hashed line, and newline convention.
    let mut updated = existing_global;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push_str(line_ending);
    }
    for (line, _, _) in &to_add {
        updated.push_str(line);
        updated.push_str(line_ending);
    }
    atomic_replace_text(global_known_hosts_path, &updated)?;

    // 3. Real readback verification + mandatory journal mark_applied (NEVER swallowed!).
    let mut added_lines = Vec::with_capacity(to_add.len());
    for (line, checksum, resource_id) in &to_add {
        let verified = inspect_managed_known_host(global_known_hosts_path, line, checksum)?
            .ok_or("readVerificationFailed")?;
        if verified != *line {
            return Err("readVerificationFailed".into());
        }
        journal.mark_applied(target_id, platform, resource_id, &verified, now)?;
        added_lines.push(verified);
    }

    Ok(StagedKnownHostsCommitOutcome {
        added_lines,
        preexisting_lines,
        ignored_unrelated_count,
    })
}

/// Appends a RouteSpan-owned known_hosts line without touching any pre-existing
/// lines. Returns `Ok((entry, true))` if newly appended, or `Ok((entry, false))`
/// if an identical line already existed prior to this session.
#[allow(dead_code)]
pub fn append_managed_known_host(
    path: &Path,
    host_pattern: &str,
    key_type: &str,
    key_base64: &str,
    comment_tag: &str,
) -> BridgeResult<(ManagedKnownHostEntry, bool)> {
    let _guard = known_hosts_lock()?;
    check_regular_non_symlink_path(path)?;
    let entry = format_known_host_line(host_pattern, key_type, key_base64, comment_tag)?;
    let existing = if path.exists() {
        fs::read_to_string(path).map_err(|_| "readFailed")?
    } else {
        String::new()
    };
    let already_present = existing.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() >= 3
            && fields[0] == host_pattern.trim()
            && fields[1] == key_type.trim()
            && fields[2] == key_base64.trim()
    });
    if already_present {
        return Ok((entry, false));
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&entry.canonical_line);
    updated.push('\n');
    atomic_replace_text(path, &updated)?;
    Ok((entry, true))
}

/// Inspects whether the exact unmodified RouteSpan-owned `known_hosts` entry is
/// currently present, absent, or externally modified.
pub fn inspect_managed_known_host(
    path: &Path,
    canonical_line: &str,
    expected_checksum: &str,
) -> BridgeResult<Option<String>> {
    check_regular_non_symlink_path(path)?;
    if checksum_value(canonical_line) != expected_checksum {
        return Err("configConflict".into());
    }
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(path).map_err(|_| "readFailed")?;
    if content
        .lines()
        .any(|line| line.trim_end_matches('\r') == canonical_line)
    {
        return Ok(Some(canonical_line.to_owned()));
    }
    // Check if the same host+tag line was externally modified.
    let target_fields: Vec<&str> = canonical_line.split_whitespace().collect();
    if target_fields.len() >= 4 {
        let host = target_fields[0];
        let tag = target_fields[3];
        if let Some(modified) = content.lines().find(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.len() >= 4 && fields[0] == host && fields[3] == tag
        }) {
            return Ok(Some(modified.trim_end_matches('\r').to_owned()));
        }
    }
    Ok(None)
}

/// Surgically removes ONLY the exact unmodified RouteSpan-owned `known_hosts`
/// entry matching `canonical_line` and `expected_checksum`. All pre-existing
/// lines (even for the same host/IP, and hashed lines) remain untouched byte-for-byte.
pub fn remove_managed_known_host_cas(
    path: &Path,
    canonical_line: &str,
    expected_checksum: &str,
) -> BridgeResult<KnownHostsRemovalOutcome> {
    let _guard = known_hosts_lock()?;
    check_regular_non_symlink_path(path)?;
    if checksum_value(canonical_line) != expected_checksum {
        return Ok(KnownHostsRemovalOutcome::ConflictModified);
    }
    if !path.exists() {
        return Ok(KnownHostsRemovalOutcome::AlreadyAbsent);
    }
    let content = fs::read_to_string(path).map_err(|_| "readFailed")?;
    let line_ending = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut removed_count = 0usize;
    let mut kept = Vec::new();
    for line in content.lines() {
        let clean = line.trim_end_matches('\r');
        if clean == canonical_line && removed_count == 0 {
            removed_count += 1;
            continue;
        }
        kept.push(clean);
    }
    if removed_count == 0 {
        let observed = inspect_managed_known_host(path, canonical_line, expected_checksum)?;
        return Ok(if observed.is_some() {
            KnownHostsRemovalOutcome::ConflictModified
        } else {
            KnownHostsRemovalOutcome::AlreadyAbsent
        });
    }
    let mut rewritten = kept.join(line_ending);
    if !rewritten.is_empty() {
        rewritten.push_str(line_ending);
    }
    atomic_replace_text(path, &rewritten)?;
    Ok(KnownHostsRemovalOutcome::Removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_kh_dir(label: &str) -> PathBuf {
        let mut nonce = [0u8; 6];
        let _ = getrandom::fill(&mut nonce);
        let dir = std::env::temp_dir().join(format!("routespan-kh-{label}-{}", hex::encode(nonce)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn df_close_02_known_hosts_staged_commit_ignores_concurrent_unrelated_hosts_and_preserves_hashes(
    ) {
        let dir = temp_kh_dir("isolated");
        let journal = RecoveryJournal::open_at(dir.join("journal"));
        let global = dir.join("known_hosts");
        let staged = dir.join("staged_known_hosts");

        let target_blob = base64_bytes(b"ssh-ed25519-target-host-key-blob-0001");
        let target_fp = openssh_key_blob_sha256_fingerprint(&target_blob).unwrap();
        let unrelated_blob = base64_bytes(b"ssh-ed25519-unrelated-host-key-blob-9999");

        // Build a real OpenSSH |1| hashed line for another host in global known_hosts
        let other_salt = b"0123456789abcdef0123";
        let other_mac = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, other_salt),
            b"existing.internal",
        );
        let hashed_existing = format!(
            "|1|{}|{} ssh-ed25519 {}",
            base64_bytes(other_salt),
            base64_bytes(other_mac.as_ref()),
            unrelated_blob
        );
        // Simulate concurrent addition of github.com by another SSH process!
        let concurrent_unrelated = format!("github.com ssh-ed25519 {unrelated_blob}");
        fs::write(
            &global,
            format!("{hashed_existing}\n{concurrent_unrelated}\n"),
        )
        .unwrap();

        // Staged file contains BOTH our target (hashed |1|!) AND a spoofed unrelated line
        let target_salt = b"fedcba98765432109876";
        let target_mac = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, target_salt),
            b"[192.168.1.50]:2222",
        );
        let staged_target_hashed = format!(
            "|1|{}|{} ssh-ed25519 {}",
            base64_bytes(target_salt),
            base64_bytes(target_mac.as_ref()),
            target_blob
        );
        let spoofed_unrelated = format!("evil.example ssh-ed25519 {unrelated_blob}");
        fs::write(
            &staged,
            format!("{staged_target_hashed}\n{spoofed_unrelated}\n"),
        )
        .unwrap();

        let outcome = commit_staged_known_hosts_transactional(
            &journal,
            "manual|win-50",
            "fp-target",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            &staged,
            &global,
            "192.168.1.50",
            2222,
            Some(&target_fp),
            1000,
        )
        .unwrap();

        assert_eq!(outcome.added_lines, vec![staged_target_hashed.clone()]);
        assert_eq!(outcome.ignored_unrelated_count, 1);

        // Global file contains hashed existing + concurrent github.com + ONLY verified target line!
        let after = fs::read_to_string(&global).unwrap();
        assert!(after.contains(&hashed_existing));
        assert!(after.contains(&concurrent_unrelated));
        assert!(after.contains(&staged_target_hashed));
        assert!(!after.contains("evil.example"));

        // Journal recorded ONLY our target line (Applied), NEVER github.com or existing.internal!
        let profile = journal
            .load_profile("manual|win-50", TargetPlatformKind::Windows, 1001)
            .unwrap();
        assert_eq!(profile.records.len(), 1);
        assert_eq!(profile.records[0].written_value, staged_target_hashed);
        assert_eq!(
            profile.records[0].state,
            super::super::model::ResourceState::Applied
        );

        // Surgical CAS removal removes ONLY our hashed line while preserving github.com & existing!
        let rem = remove_managed_known_host_cas(
            &global,
            &profile.records[0].written_value,
            &profile.records[0].written_checksum,
        )
        .unwrap();
        assert_eq!(rem, KnownHostsRemovalOutcome::Removed);
        let final_global = fs::read_to_string(&global).unwrap();
        assert!(final_global.contains(&hashed_existing));
        assert!(final_global.contains(&concurrent_unrelated));
        assert!(!final_global.contains(&staged_target_hashed));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn df_close_02_known_hosts_journal_failure_stops_before_mutating_global_file() {
        let dir = temp_kh_dir("journal-fail");
        // Point journal root at a regular file so RecoveryJournal::record_intent fails!
        let bad_journal_path = dir.join("not-a-directory");
        fs::write(&bad_journal_path, b"blocker").unwrap();
        let journal = RecoveryJournal::open_at(bad_journal_path);

        let global = dir.join("known_hosts");
        let staged = dir.join("staged_known_hosts");
        let original_global = "existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExisting\n";
        fs::write(&global, original_global).unwrap();

        let target_blob = base64_bytes(b"ssh-ed25519-target-host-key-blob-0002");
        let target_fp = openssh_key_blob_sha256_fingerprint(&target_blob).unwrap();
        fs::write(&staged, format!("192.168.1.60 ssh-ed25519 {target_blob}\n")).unwrap();

        let err = commit_staged_known_hosts_transactional(
            &journal,
            "manual|win-60",
            "fp-60",
            "alice",
            TargetPlatformKind::Windows,
            "sess-2",
            1,
            &staged,
            &global,
            "192.168.1.60",
            22,
            Some(&target_fp),
            1000,
        )
        .unwrap_err();
        assert!(!err.is_empty());
        // Global known_hosts MUST remain untouched byte-for-byte when journal intent fails!
        assert_eq!(fs::read_to_string(&global).unwrap(), original_global);
        let _ = fs::remove_dir_all(&dir);
    }
}
