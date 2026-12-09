//! Independent Windows OpenSSH server policy inspection, drift detection,
//! and local loopback TCP listener enumeration executed under the owner's
//! authority context (C-F01).

#[cfg(windows)]
use super::super::safety::ListenerReport;
use super::protocol::OwnerEnrollmentPayload;
use crate::features::remote_bridge::{ssh, BridgeResult};
use serde::Serialize;
#[cfg(windows)]
use sha2::{Digest, Sha256};
#[cfg(windows)]
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
const MAX_CONFIG_FILE_BYTES: usize = 1024 * 1024;
#[cfg(windows)]
const MAX_INCLUDE_DEPTH: usize = 4;
#[cfg(windows)]
const MAX_COMMAND_OUTPUT_BYTES: usize = 256 * 1024;
#[cfg(windows)]
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(5);

/// Server-side authoritative SSH connection context bound to one active
/// Windows `sshd` service instance and client session (C-R05).
/// NEVER constructed from client-claimed IP, authority RPC TCP peer IP, or
/// local host adapter heuristics.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedSshConnectionContext {
    pub service_instance_id: String,
    pub target_addr: String,
    pub ssh_port: u16,
    pub account: String,
    pub source_addr: String,
    pub generation: u64,
}

impl VerifiedSshConnectionContext {
    pub(in super::super) fn validate_for_enrollment(
        &self,
        enrollment: &OwnerEnrollmentPayload,
        expected_generation: u64,
    ) -> BridgeResult<()> {
        if self.service_instance_id.trim().is_empty()
            || !ssh::safe_host(&self.target_addr)
            || !ssh::safe_host(&self.source_addr)
            || !ssh::safe_ssh_user(&self.account)
            || !self.account.eq_ignore_ascii_case(&enrollment.account)
            || self.ssh_port == 0
            || self.ssh_port != enrollment.ssh_port
            || self.generation != expected_generation
        {
            return Err("windowsForwardPolicyDrift".into());
        }
        Ok(())
    }
}

/// Authoritative server-side SSH source-context evidence (C-R05).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshSourceContextEvidence {
    Verified(VerifiedSshConnectionContext),
    Unverified { reason: &'static str },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshdPolicyInspection {
    pub sshd_path: String,
    pub sshd_config_path: String,
    pub sshd_binary_sha256: String,
    pub sshd_config_sha256: String,
    pub service_instance_id: Option<String>,
    pub target_addr: String,
    pub source_addr: String,
    pub ssh_port: u16,
    pub service_running: bool,
    pub running_binary_verified: bool,
    pub gateway_ports: String,
    pub disable_forwarding: String,
    pub allow_tcp_forwarding: String,
    pub permit_listen: String,
    pub account_access_denied: bool,
    pub authorized_keys_forwarding_verified: bool,
    pub policy_compliant: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in super::super) struct EffectiveSshdPolicy {
    pub ports: Vec<u16>,
    pub gateway_ports: String,
    pub disable_forwarding: String,
    pub allow_tcp_forwarding: String,
    pub permit_listen: String,
    pub account_denied: bool,
    pub group_policy_unverified: bool,
    pub authorized_keys_command_unverified: bool,
}

#[cfg(windows)]
pub struct SshdInspectOptions<'a> {
    pub account: &'a str,
    pub source_addr: &'a str,
    pub target_addr: &'a str,
    pub ssh_port: u16,
    pub sshd_exe_override: Option<&'a Path>,
    pub sshd_config_override: Option<&'a Path>,
    pub authorized_keys_override: Option<&'a Path>,
    pub remote_port_range: Option<(u16, u16)>,
}

/// Checks whether the effective OpenSSH `PermitListen` directive explicitly
/// permits every port in `[min_port, max_port]` strictly on loopback (with
/// `GatewayPorts no` checked separately). Rejects OpenSSH's default wildcard
/// `any`, `none`, and any non-loopback or wildcard host binding (C-R05).
pub(in super::super) fn permit_listen_allows_range(
    permit_listen: &str,
    min_port: u16,
    max_port: u16,
) -> bool {
    if min_port < 1024 || min_port > max_port {
        return false;
    }
    let trimmed = permit_listen.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("any")
    {
        return false;
    }
    let mut allowed_ports: Vec<Option<u16>> = Vec::new();
    for token in trimmed.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if lower == "none" || lower == "any" {
            return false;
        }
        let (host_opt, port_str) = if let Some(rest) = lower.strip_prefix('[') {
            let Some((host, tail)) = rest.split_once("]:") else {
                return false;
            };
            (Some(host), tail)
        } else if let Some((host, port)) = lower.rsplit_once(':') {
            (Some(host), port)
        } else {
            (None, lower.as_str())
        };
        let Some(host) = host_opt else {
            // Require explicit loopback host binding (never bare wildcard ports).
            return false;
        };
        if !matches!(host, "127.0.0.1" | "localhost") {
            // Reject wildcard (`*`, `0.0.0.0`, `::`) or non-loopback PermitListen specs.
            return false;
        }
        if port_str == "*" {
            allowed_ports.push(None);
        } else if let Ok(port) = port_str.parse::<u16>() {
            if port < 1024 {
                return false;
            }
            allowed_ports.push(Some(port));
        } else {
            return false;
        }
    }
    if allowed_ports.is_empty() {
        return false;
    }
    if allowed_ports.iter().any(Option::is_none) {
        return true;
    }
    (min_port..=max_port).all(|port| allowed_ports.contains(&Some(port)))
}

fn openssh_pattern_matches(pattern: &str, value: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = value.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_idx, mut match_idx) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn user_host_pattern_matches(pattern: &str, account: &str, source_addr: &str) -> bool {
    if let Some((user_pat, host_pat)) = pattern.split_once('@') {
        openssh_pattern_matches(user_pat, account) && openssh_pattern_matches(host_pat, source_addr)
    } else {
        openssh_pattern_matches(pattern, account)
    }
}

/// Pure effective-policy verifier shared by production OS evidence checks and
/// deterministic drift tests (C-F01 / C-R05).
pub(in super::super) fn verify_effective_sshd_policy_evidence(
    enrollment: &OwnerEnrollmentPayload,
    context: &VerifiedSshConnectionContext,
    inspection: &SshdPolicyInspection,
) -> BridgeResult<()> {
    context.validate_for_enrollment(enrollment, context.generation)?;
    if !inspection.service_running
        || !inspection.running_binary_verified
        || !inspection.policy_compliant
        || inspection.account_access_denied
        || !inspection.authorized_keys_forwarding_verified
        || inspection.ssh_port != enrollment.ssh_port
        || inspection.ssh_port != context.ssh_port
        || inspection.service_instance_id.as_deref() != Some(context.service_instance_id.as_str())
        || !inspection
            .source_addr
            .eq_ignore_ascii_case(&context.source_addr)
        || !inspection
            .target_addr
            .eq_ignore_ascii_case(&context.target_addr)
    {
        return Err("windowsForwardPolicyDrift".into());
    }
    if !inspection
        .sshd_binary_sha256
        .eq_ignore_ascii_case(&enrollment.sshd_service_digest)
        || !inspection
            .sshd_config_sha256
            .eq_ignore_ascii_case(&enrollment.sshd_config_digest)
    {
        return Err("windowsForwardPolicyDrift".into());
    }
    if inspection.gateway_ports != "no"
        || inspection.disable_forwarding != "no"
        || !matches!(inspection.allow_tcp_forwarding.as_str(), "yes" | "remote")
        || !permit_listen_allows_range(
            &inspection.permit_listen,
            enrollment.remote_port_min,
            enrollment.remote_port_max,
        )
    {
        return Err("windowsForwardPolicyDrift".into());
    }
    Ok(())
}

/// Parses effective `sshd -T -C ...` output with strict fail-closed defaults
/// for `GatewayPorts`, `DisableForwarding`, `AllowTcpForwarding`,
/// `PermitListen`, `AllowUsers`/`DenyUsers`, `AllowGroups`/`DenyGroups`, and
/// `AuthorizedKeysCommand` (C-R05).
pub(in super::super) fn parse_effective_sshd_output(
    text: &str,
    account: &str,
    source_addr: &str,
) -> EffectiveSshdPolicy {
    let mut ports = Vec::<u16>::new();
    let mut gateway_ports = String::from("unknown");
    let mut disable_forwarding = String::from("unknown");
    let mut allow_tcp_forwarding = String::from("unknown");
    let mut permit_listen = String::from("none");
    let mut deny_users = Vec::<String>::new();
    let mut allow_users = Vec::<String>::new();
    let mut group_policy_unverified = false;
    let mut authorized_keys_command_unverified = false;

    for line in text.lines() {
        let trimmed = line.trim();
        let Some((key, value)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "port" => {
                if let Ok(port) = value.parse::<u16>() {
                    ports.push(port);
                }
            }
            "gatewayports" => gateway_ports = value.to_ascii_lowercase(),
            "disableforwarding" => disable_forwarding = value.to_ascii_lowercase(),
            "allowtcpforwarding" => allow_tcp_forwarding = value.to_ascii_lowercase(),
            "permitlisten" => permit_listen = value.to_owned(),
            "denyusers" => {
                deny_users.extend(value.split_whitespace().map(|s| s.to_ascii_lowercase()));
            }
            "allowusers" => {
                allow_users.extend(value.split_whitespace().map(|s| s.to_ascii_lowercase()));
            }
            "denygroups" | "allowgroups"
                if !value.is_empty() && !value.eq_ignore_ascii_case("none") =>
            {
                group_policy_unverified = true;
            }
            "authorizedkeyscommand" if !value.is_empty() && !value.eq_ignore_ascii_case("none") => {
                authorized_keys_command_unverified = true;
            }
            _ => {}
        }
    }

    let denied_by_deny_users = deny_users
        .iter()
        .any(|pattern| user_host_pattern_matches(pattern, account, source_addr));
    let denied_by_allow_users = !allow_users.is_empty()
        && !allow_users
            .iter()
            .any(|pattern| user_host_pattern_matches(pattern, account, source_addr));

    EffectiveSshdPolicy {
        ports,
        gateway_ports,
        disable_forwarding,
        allow_tcp_forwarding,
        permit_listen,
        account_denied: denied_by_deny_users || denied_by_allow_users,
        group_policy_unverified,
        authorized_keys_command_unverified,
    }
}

fn is_authorized_key_type_token(token: &str) -> bool {
    matches!(
        token,
        "ssh-ed25519"
            | "ssh-rsa"
            | "ssh-dss"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
            | "sk-ssh-ed25519@openssh.com"
            | "sk-ecdsa-sha2-nistp256@openssh.com"
    )
}

fn split_authorized_keys_options(raw: &str) -> BridgeResult<Vec<String>> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escape = false;
    for ch in raw.chars() {
        if escape {
            current.push(ch);
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escape = true,
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ',' if !in_quotes => {
                if !current.trim().is_empty() {
                    items.push(std::mem::take(&mut current));
                }
            }
            other => current.push(other),
        }
    }
    if in_quotes || escape {
        return Err("windowsForwardPolicyDrift".into());
    }
    if !current.trim().is_empty() {
        items.push(current);
    }
    Ok(items)
}

/// Verifies per-key forwarding restrictions in an OpenSSH `authorized_keys`
/// file for `(source_addr, [min_port, max_port])`. Fails closed on `restrict`,
/// `no-port-forwarding`, incompatible `permitlisten="..."`, incompatible
/// `from="..."`, or unparseable option syntax (C-R05).
pub(in super::super) fn verify_authorized_keys_forwarding_policy(
    authorized_keys_text: &str,
    source_addr: &str,
    min_port: u16,
    max_port: u16,
) -> BridgeResult<()> {
    let mut key_count = 0usize;
    for raw_line in authorized_keys_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        key_count += 1;
        let first_token = line.split_whitespace().next().unwrap_or("");
        if is_authorized_key_type_token(first_token) {
            continue;
        }
        // Options precede the key type token; find the boundary outside quotes.
        let mut in_quotes = false;
        let mut escape = false;
        let mut split_at = None;
        for (idx, ch) in line.char_indices() {
            if escape {
                escape = false;
                continue;
            }
            match ch {
                '\\' if in_quotes => escape = true,
                '"' => in_quotes = !in_quotes,
                c if c.is_whitespace() && !in_quotes => {
                    split_at = Some(idx);
                    break;
                }
                _ => {}
            }
        }
        let Some(idx) = split_at else {
            return Err("windowsForwardPolicyDrift".into());
        };
        let options_raw = &line[..idx];
        let rest_first = line[idx..].split_whitespace().next().unwrap_or("");
        if !is_authorized_key_type_token(rest_first) {
            return Err("windowsForwardPolicyDrift".into());
        }
        let options = split_authorized_keys_options(options_raw)?;
        let mut restricted = false;
        let mut explicit_port_forwarding = false;
        let mut permit_listen_specs = Vec::<String>::new();
        for opt in options {
            let trimmed = opt.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower == "no-port-forwarding" {
                return Err("windowsForwardPolicyDrift".into());
            }
            if lower == "restrict" {
                restricted = true;
                continue;
            }
            if lower == "port-forwarding" {
                explicit_port_forwarding = true;
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key_l = k.trim().to_ascii_lowercase();
                let val = v.trim().trim_matches('"');
                if key_l == "permitlisten" {
                    permit_listen_specs.push(val.to_owned());
                } else if key_l == "from" {
                    let mut matched = false;
                    let mut negated = false;
                    for pat in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        if let Some(neg) = pat.strip_prefix('!') {
                            if openssh_pattern_matches(neg, source_addr) {
                                negated = true;
                            }
                        } else if openssh_pattern_matches(pat, source_addr) {
                            matched = true;
                        }
                    }
                    if negated || !matched {
                        return Err("windowsForwardPolicyDrift".into());
                    }
                }
            }
        }
        if restricted && !explicit_port_forwarding {
            return Err("windowsForwardPolicyDrift".into());
        }
        if !permit_listen_specs.is_empty() {
            let joined = permit_listen_specs.join(" ");
            if !permit_listen_allows_range(&joined, min_port, max_port) {
                return Err("windowsForwardPolicyDrift".into());
            }
        }
    }
    if key_count == 0 {
        return Err("windowsForwardPolicyDrift".into());
    }
    Ok(())
}

/// Inspects an `sshd_config` and all recursively included drop-in files for
/// conditional `Match` clauses (`Match Address`, `Match LocalAddress`,
/// `Match LocalPort`, `Match User`, `Match Group`, `Match Host`, etc.) so
/// callers never assume a single static policy applies across unverified
/// connection contexts (C-R05).
#[cfg(windows)]
pub(in super::super) fn config_has_conditional_match_blocks(
    config_path: &Path,
) -> BridgeResult<bool> {
    let mut visited = HashSet::new();
    scan_config_for_match_recursive(config_path, 0, &mut visited)
}

#[cfg(windows)]
fn scan_config_for_match_recursive(
    path: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> BridgeResult<bool> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err("sshConfigUnsafe".into());
    }
    let meta = fs::symlink_metadata(path).map_err(|_| "sshConfigMissing")?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.len() as usize > MAX_CONFIG_FILE_BYTES
    {
        return Err("sshConfigUnsafe".into());
    }
    let canonical = fs::canonicalize(path).map_err(|_| "sshConfigUnsafe")?;
    if !visited.insert(canonical.clone()) {
        return Err("sshConfigUnsafe".into());
    }
    let bytes = fs::read(&canonical).map_err(|_| "sshConfigMissing")?;
    let text = String::from_utf8_lossy(&bytes);
    let base_dir = canonical.parent().ok_or("sshConfigUnsafe")?;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("Match") {
            let criteria: Vec<&str> = parts.collect();
            if !(criteria.len() == 1 && criteria[0].eq_ignore_ascii_case("all")) {
                return Ok(true);
            }
        } else if keyword.eq_ignore_ascii_case("Include") {
            for pattern in parts {
                let resolved = resolve_include_matches(base_dir, pattern)?;
                for include_path in resolved {
                    if scan_config_for_match_recursive(&include_path, depth + 1, visited)? {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

#[cfg(windows)]
pub(in super::super) fn hash_sshd_config_with_includes(config_path: &Path) -> BridgeResult<String> {
    let mut hasher = Sha256::new();
    let mut visited = HashSet::new();
    hash_config_recursive(config_path, 0, &mut visited, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(windows)]
fn hash_config_recursive(
    path: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    hasher: &mut Sha256,
) -> BridgeResult<()> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err("sshConfigUnsafe".into());
    }
    let meta = fs::symlink_metadata(path).map_err(|_| "sshConfigMissing")?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.len() as usize > MAX_CONFIG_FILE_BYTES
    {
        return Err("sshConfigUnsafe".into());
    }
    let canonical = fs::canonicalize(path).map_err(|_| "sshConfigUnsafe")?;
    if !visited.insert(canonical.clone()) {
        return Err("sshConfigUnsafe".into());
    }
    let bytes = fs::read(&canonical).map_err(|_| "sshConfigMissing")?;
    hasher.update(b"FILE:");
    hasher.update(canonical.to_string_lossy().to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(&bytes);
    hasher.update(b"\0");

    let text = String::from_utf8_lossy(&bytes);
    let base_dir = canonical.parent().ok_or("sshConfigUnsafe")?;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("Include") {
            continue;
        }
        for pattern in parts {
            let resolved = resolve_include_matches(base_dir, pattern)?;
            for include_path in resolved {
                hash_config_recursive(&include_path, depth + 1, visited, hasher)?;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn resolve_include_matches(base_dir: &Path, pattern: &str) -> BridgeResult<Vec<PathBuf>> {
    let trimmed = pattern.trim_matches('"');
    if trimmed.is_empty() || trimmed.contains("..") {
        return Err("sshConfigUnsafe".into());
    }
    let candidate = Path::new(trimmed);
    let full = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base_dir.join(candidate)
    };
    let file_name = full
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("sshConfigUnsafe")?;
    if !file_name.contains('*') && !file_name.contains('?') {
        if full.exists() {
            return Ok(vec![full]);
        }
        return Ok(Vec::new());
    }
    let parent = full.parent().ok_or("sshConfigUnsafe")?;
    if candidate
        .parent()
        .is_some_and(|p| p.to_string_lossy().contains(['*', '?']))
    {
        return Err("sshConfigUnsafe".into());
    }
    if !parent.exists() {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for entry in fs::read_dir(parent).map_err(|_| "sshConfigUnsafe")? {
        let entry = entry.map_err(|_| "sshConfigUnsafe")?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if simple_wildcard_match(file_name, name_str) {
            matches.push(entry.path());
        }
    }
    matches.sort();
    Ok(matches)
}

#[cfg(windows)]
fn simple_wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_idx, mut match_idx) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(windows)]
fn run_bounded_output(mut cmd: Command, timeout: Duration) -> BridgeResult<(bool, String)> {
    use std::os::windows::process::CommandExt;

    cmd.creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|_| "processFailed")?;
    let mut stdout = child.stdout.take().ok_or("processFailed")?;
    let mut stderr = child.stderr.take().ok_or("processFailed")?;
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stdout)
            .take((MAX_COMMAND_OUTPUT_BYTES as u64) + 1)
            .read_to_end(&mut buf);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stderr)
            .take((MAX_COMMAND_OUTPUT_BYTES as u64) + 1)
            .read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err("sshTimeout".into());
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err("processFailed".into());
            }
        }
    };
    let out_bytes = out_thread.join().map_err(|_| "processFailed")?;
    let _ = err_thread.join();
    if out_bytes.len() > MAX_COMMAND_OUTPUT_BYTES {
        return Err("sshConfigUnsafe".into());
    }
    Ok((
        status.success(),
        String::from_utf8_lossy(&out_bytes).into_owned(),
    ))
}

#[cfg(windows)]
pub(in super::super) fn parse_sc_qc_binary_path(text: &str) -> Option<(PathBuf, Option<PathBuf>)> {
    let raw = text.lines().find_map(|line| {
        let trimmed = line.trim();
        let (key, val) = trimmed.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case("BINARY_PATH_NAME")
            .then(|| val.trim())
    })?;
    if raw.is_empty() {
        return None;
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    let exe = PathBuf::from(tokens.first()?);
    let mut config_arg = None;
    let mut i = 1;
    while i < tokens.len() {
        if tokens[i] == "-f" {
            if let Some(cfg) = tokens.get(i + 1) {
                config_arg = Some(PathBuf::from(cfg));
                break;
            }
        } else if let Some(cfg) = tokens[i].strip_prefix("-f") {
            if !cfg.is_empty() {
                config_arg = Some(PathBuf::from(cfg));
                break;
            }
        }
        i += 1;
    }
    Some((exe, config_arg))
}

#[cfg(windows)]
pub(in super::super) fn parse_sc_queryex_running_pid(text: &str) -> Option<u32> {
    let upper = text.to_ascii_uppercase();
    if !upper.contains("RUNNING") {
        return None;
    }
    text.lines().find_map(|line| {
        let trimmed = line.trim();
        let (key, val) = trimmed.split_once(':')?;
        if !key.trim().eq_ignore_ascii_case("PID") {
            return None;
        }
        val.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
    })
}

#[cfg(windows)]
fn query_running_process_identity(pid: u32) -> Option<(PathBuf, String)> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::{FILETIME, HANDLE},
            System::Threading::{
                GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    };
    // SAFETY: OpenProcess returns a uniquely owned handle on success and buffer
    // size and output pointers are valid for QueryFullProcessImageNameW & GetProcessTimes.
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let owned = OwnedHandle::from_raw_handle(raw.0);
        let handle = HANDLE(owned.as_raw_handle());
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .ok()?;
        buf.truncate(len as usize);
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
        let created_100ns =
            ((created.dwHighDateTime as u64) << 32) | (created.dwLowDateTime as u64);
        Some((
            PathBuf::from(String::from_utf16_lossy(&buf)),
            format!("pid:{pid}:ct:{created_100ns}"),
        ))
    }
}

/// Independent Windows OpenSSH server policy inspection run under the owner's
/// administrative context (never trusted from ordinary SSH login output).
#[cfg(windows)]
pub fn inspect_local_sshd_policy_with_options(
    options: SshdInspectOptions<'_>,
) -> BridgeResult<SshdPolicyInspection> {
    if !ssh::safe_ssh_user(options.account)
        || !ssh::safe_host(options.source_addr)
        || !ssh::safe_host(options.target_addr)
        || options.ssh_port == 0
    {
        return Err("sshConfigUnsafe".into());
    }
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let program_data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    let sc_exe = PathBuf::from(&system_root).join("System32\\sc.exe");

    // 1. Discover actual registered `sshd` service binary & optional `-f <config>`.
    let (service_binary, service_config_opt) = if let Some(exe_override) = options.sshd_exe_override
    {
        (
            exe_override.to_path_buf(),
            options.sshd_config_override.map(Path::to_path_buf),
        )
    } else {
        let mut qc = Command::new(&sc_exe);
        qc.args(["qc", "sshd"]);
        let (qc_ok, qc_text) = run_bounded_output(qc, SUBPROCESS_TIMEOUT)?;
        if !qc_ok {
            return Err("windowsForwardPolicyDrift".into());
        }
        parse_sc_qc_binary_path(&qc_text).ok_or("windowsForwardPolicyDrift")?
    };

    let sshd_path = options
        .sshd_exe_override
        .map(Path::to_path_buf)
        .unwrap_or(service_binary);
    let config_path = options
        .sshd_config_override
        .map(Path::to_path_buf)
        .or(service_config_opt)
        .unwrap_or_else(|| PathBuf::from(&program_data).join("ssh\\sshd_config"));

    let bin_meta = fs::symlink_metadata(&sshd_path).map_err(|_| "sshMissing")?;
    if !bin_meta.is_file() || bin_meta.file_type().is_symlink() {
        return Err("sshConfigUnsafe".into());
    }
    let binary_bytes = fs::read(&sshd_path).map_err(|_| "sshMissing")?;
    let sshd_binary_sha256 = hex::encode(Sha256::digest(&binary_bytes));
    let sshd_config_sha256 = hash_sshd_config_with_includes(&config_path)?;

    // 2. Verify live running `sshd` service state, process creation instance ID,
    //    and running binary path match.
    let mut queryex = Command::new(&sc_exe);
    queryex.args(["queryex", "sshd"]);
    let (sc_ok, sc_text) = run_bounded_output(queryex, SUBPROCESS_TIMEOUT)?;
    let running_pid = if sc_ok {
        parse_sc_queryex_running_pid(&sc_text)
    } else {
        None
    };
    let service_running = running_pid.is_some();
    let (running_binary_verified, service_instance_id) =
        match running_pid.and_then(query_running_process_identity) {
            Some((live_path, instance_id)) => {
                let matched = match (fs::canonicalize(&live_path), fs::canonicalize(&sshd_path)) {
                    (Ok(live), Ok(expected)) => live
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&expected.to_string_lossy()),
                    _ => false,
                };
                (matched, matched.then_some(instance_id))
            }
            None => (false, None),
        };

    // 3. Evaluate effective sshd configuration for the EXACT server-verified
    //    `(account, source_addr, target_addr, ssh_port)` tuple under bounded timeout.
    let mut eff_cmd = Command::new(&sshd_path);
    eff_cmd
        .arg("-T")
        .arg("-f")
        .arg(&config_path)
        .arg("-C")
        .arg(format!(
            "user={},addr={},laddr={},lport={}",
            options.account, options.source_addr, options.target_addr, options.ssh_port
        ));
    let (eff_ok, eff_text) = run_bounded_output(eff_cmd, SUBPROCESS_TIMEOUT)?;
    if !eff_ok {
        return Err("sshConfigUnsafe".into());
    }
    let parsed = parse_effective_sshd_output(&eff_text, options.account, options.source_addr);
    let port_ok = parsed.ports.is_empty() || parsed.ports.contains(&options.ssh_port);
    let permit_ok = match options.remote_port_range {
        Some((min_p, max_p)) => permit_listen_allows_range(&parsed.permit_listen, min_p, max_p),
        None => permit_listen_allows_range(&parsed.permit_listen, 1024, 1024),
    };
    let authorized_keys_forwarding_verified = if parsed.authorized_keys_command_unverified {
        false
    } else if let Some(auth_keys_path) = options.authorized_keys_override {
        let (min_p, max_p) = options.remote_port_range.unwrap_or((1024, 1024));
        fs::read_to_string(auth_keys_path).is_ok_and(|content| {
            verify_authorized_keys_forwarding_policy(&content, options.source_addr, min_p, max_p)
                .is_ok()
        })
    } else {
        // Without explicit server-side authorized_keys inspection, fail closed on per-key restrictions.
        false
    };
    let account_access_denied = parsed.account_denied || parsed.group_policy_unverified;
    let policy_compliant = service_running
        && running_binary_verified
        && service_instance_id.is_some()
        && port_ok
        && !account_access_denied
        && authorized_keys_forwarding_verified
        && parsed.gateway_ports == "no"
        && parsed.disable_forwarding == "no"
        && matches!(parsed.allow_tcp_forwarding.as_str(), "yes" | "remote")
        && permit_ok;

    Ok(SshdPolicyInspection {
        sshd_path: sshd_path.to_string_lossy().into_owned(),
        sshd_config_path: config_path.to_string_lossy().into_owned(),
        sshd_binary_sha256,
        sshd_config_sha256,
        service_instance_id,
        target_addr: options.target_addr.to_owned(),
        source_addr: options.source_addr.to_owned(),
        ssh_port: options.ssh_port,
        service_running,
        running_binary_verified,
        gateway_ports: parsed.gateway_ports,
        disable_forwarding: parsed.disable_forwarding,
        allow_tcp_forwarding: parsed.allow_tcp_forwarding,
        permit_listen: parsed.permit_listen,
        account_access_denied,
        authorized_keys_forwarding_verified,
        policy_compliant,
    })
}

/// Real production policy drift verifier wired into `AuthorityEngine::open()`
/// and `AuthorityEngine::init_new()` (C-F01 + C-R05).
/// NEVER substitutes hardcoded `"127.0.0.1"` for the actual SSH client source
/// address; rejects any unverified or drifted server-side connection context
/// fail-closed.
#[cfg(windows)]
pub(super) fn verify_production_sshd_policy_drift(
    enrollment: &OwnerEnrollmentPayload,
    generation: u64,
    source_context: &SshSourceContextEvidence,
) -> BridgeResult<()> {
    let SshSourceContextEvidence::Verified(ctx) = source_context else {
        return Err("windowsForwardPolicySourceUnverified".into());
    };
    ctx.validate_for_enrollment(enrollment, generation)?;
    let inspection = inspect_local_sshd_policy_with_options(SshdInspectOptions {
        account: &ctx.account,
        source_addr: &ctx.source_addr,
        target_addr: &ctx.target_addr,
        ssh_port: ctx.ssh_port,
        sshd_exe_override: None,
        sshd_config_override: None,
        authorized_keys_override: None,
        remote_port_range: Some((enrollment.remote_port_min, enrollment.remote_port_max)),
    })
    .map_err(|_| "windowsForwardPolicyDrift".to_owned())?;
    verify_effective_sshd_policy_evidence(enrollment, ctx, &inspection)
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
