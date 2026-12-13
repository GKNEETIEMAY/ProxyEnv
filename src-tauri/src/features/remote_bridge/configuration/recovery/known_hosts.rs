//! Surgical line-level `known_hosts` management (D-F11 / T25).
//!
//! Invariants:
//! - NEVER executes `ssh-keygen -R` (which strips all matching host entries,
//!   including pre-existing user entries for the same IP or hostname).
//! - NEVER touches system host key files (`/etc/ssh/ssh_host_*` or
//!   `C:\ProgramData\ssh\ssh_host_*`).
//! - NEVER follows symlinks or Windows reparse points.
//! - Removes ONLY the exact unmodified RouteSpan-owned line matching
//!   `(host_pattern, key_type, key_blob)` and its recorded SHA-256 digest (CAS).

use super::model::checksum_value;
use crate::features::remote_bridge::BridgeResult;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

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
    if content.lines().any(|line| line == canonical_line) {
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
            return Ok(Some(modified.to_owned()));
        }
    }
    Ok(None)
}

/// Surgically removes ONLY the exact unmodified RouteSpan-owned `known_hosts`
/// entry matching `canonical_line` and `expected_checksum`. All pre-existing
/// lines (even for the same host/IP) remain untouched byte-for-byte.
pub fn remove_managed_known_host_cas(
    path: &Path,
    canonical_line: &str,
    expected_checksum: &str,
) -> BridgeResult<KnownHostsRemovalOutcome> {
    check_regular_non_symlink_path(path)?;
    if checksum_value(canonical_line) != expected_checksum {
        return Ok(KnownHostsRemovalOutcome::ConflictModified);
    }
    if !path.exists() {
        return Ok(KnownHostsRemovalOutcome::AlreadyAbsent);
    }
    let content = fs::read_to_string(path).map_err(|_| "readFailed")?;
    let mut removed_count = 0usize;
    let mut kept = Vec::new();
    for line in content.lines() {
        if line == canonical_line && removed_count == 0 {
            removed_count += 1;
            continue;
        }
        kept.push(line);
    }
    if removed_count == 0 {
        let observed = inspect_managed_known_host(path, canonical_line, expected_checksum)?;
        return Ok(if observed.is_some() {
            KnownHostsRemovalOutcome::ConflictModified
        } else {
            KnownHostsRemovalOutcome::AlreadyAbsent
        });
    }
    let mut rewritten = kept.join("\n");
    if !rewritten.is_empty() {
        rewritten.push('\n');
    }
    atomic_replace_text(path, &rewritten)?;
    Ok(KnownHostsRemovalOutcome::Removed)
}
