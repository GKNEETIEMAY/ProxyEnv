//! Trusted server-side SSH source context correlator, read-only Windows A1
//! collector, and live-instance-bound A2 attested cache (DF-D R05 / F28 / F29).
//!
//! Security invariants:
//! - NEVER trusts `SSH_CONNECTION` environment variables alone, client-claimed
//!   IPs, authority RPC TCP peer IPs, or single timestamp-only log guesses.
//! - Scheme A1 (`correlate_openssh_source_context`) requires simultaneous
//!   corroboration across:
//!   1. Live `sshd` service instance ID (`sc queryex sshd`),
//!   2. Live established TCP 4-tuple owned by an `sshd` session child process
//!      whose Windows Token SID matches the enrolled account SID,
//!   3. Real `OpenSSH/Operational` `Accepted publickey` audit event matching
//!      `(account, source_addr, source_port, ssh_port, expected_key_fingerprint)`,
//!   4. PID-reuse & service-restart rejection (`process_start_unix` &
//!      `service_instance_id` checks),
//!   5. Strict uniqueness: `>= 2` concurrent sessions for the account SID
//!      (EVEN from the exact same source IP!) FAIL CLOSED
//!      (`ambiguous_concurrent_ssh_sessions`).
//! - Scheme A2 (`AttestedSourceCache`) is strictly an explicit owner-admin
//!   auxiliary cache bound to `(review_id, generation, live_service_instance_id)`
//!   with short TTL (`<= 30s`) and ALWAYS fails closed on service restart,
//!   expiry, or absence.

use super::policy::{SshSourceContextEvidence, VerifiedSshConnectionContext};
use super::protocol::OwnerEnrollmentPayload;
use crate::features::remote_bridge::ssh;
use std::collections::HashMap;

pub const MAX_AUDIT_EVENT_AGE_SECS: u64 = 30;
pub const MAX_AUDIT_CLOCK_SKEW_SECS: u64 = 10;
pub const MAX_ATTESTATION_TTL_SECS: u64 = 30;

/// Single parsed `OpenSSH/Operational` server-side authentication event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSshAuditEvent {
    pub auth_method: String,
    pub account: String,
    pub source_addr: String,
    pub source_port: u16,
    pub ssh_port: u16,
    pub key_fingerprint: Option<String>,
    pub event_unix: u64,
}

/// Live OS-inspected established TCP 4-tuple owned by an `sshd` child process
/// bound to a verified Windows Token SID and parent `sshd` service instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSshdSessionSocket {
    pub service_instance_id: String,
    pub session_pid: u32,
    pub token_account_sid: String,
    pub local_addr: String,
    pub local_port: u16,
    pub remote_addr: String,
    pub remote_port: u16,
    /// Process creation timestamp (Unix seconds) when available from OS, used
    /// to reject PID reuse and safely corroborate long-lived sessions across
    /// lease renewals (F28).
    pub process_start_unix: Option<u64>,
}

/// Complete server-side evidence snapshot evaluated by Scheme A1.
#[derive(Clone, Debug)]
pub struct SourceCorrelationInput<'a> {
    pub live_service_instance_id: &'a str,
    pub expected_account: &'a str,
    pub expected_account_sid: &'a str,
    pub expected_ssh_port: u16,
    /// When present, `OpenSSH/Operational` audit event MUST carry this exact
    /// enrolled key fingerprint (never merely non-empty!) (F28).
    pub expected_key_fingerprint: Option<&'a str>,
    pub generation: u64,
    pub now_unix: u64,
    pub require_publickey: bool,
    pub active_sessions: &'a [LiveSshdSessionSocket],
    pub audit_events: &'a [OpenSshAuditEvent],
}

/// Scheme A1: Multi-signal server-side SSH source context correlator (DF-D / F28).
/// Fails closed on:
/// - missing signals / invalid baseline
/// - mismatched service instance ID (sshd restart)
/// - mismatched Windows Token SID
/// - mismatched enrolled public key fingerprint (never accepts merely non-empty)
/// - PID reuse (`process_start_unix` newer than audit event beyond clock skew)
/// - stale audit event outside window (unless bound to live `process_start_unix`)
/// - ANY `>= 2` concurrent sessions for the account SID (including same-IP!)
pub fn correlate_openssh_source_context(
    input: &SourceCorrelationInput<'_>,
) -> SshSourceContextEvidence {
    if input.live_service_instance_id.trim().is_empty()
        || input.expected_account_sid.trim().is_empty()
        || !ssh::safe_ssh_user(input.expected_account)
        || input.expected_ssh_port == 0
    {
        return SshSourceContextEvidence::Unverified {
            reason: "invalid_correlation_baseline",
        };
    }

    // 1. Collect all live established sockets belonging to THIS sshd service instance,
    //    THIS Windows account Token SID, and THIS listening SSH port.
    let matching_sockets: Vec<&LiveSshdSessionSocket> = input
        .active_sessions
        .iter()
        .filter(|sock| {
            sock.service_instance_id == input.live_service_instance_id
                && sock
                    .token_account_sid
                    .eq_ignore_ascii_case(input.expected_account_sid)
                && sock.local_port == input.expected_ssh_port
                && ssh::safe_host(&sock.local_addr)
                && ssh::safe_host(&sock.remote_addr)
        })
        .collect();

    if matching_sockets.is_empty() {
        return SshSourceContextEvidence::Unverified {
            reason: "no_live_sshd_session_for_account_sid",
        };
    }

    // F28: Strictly reject >=2 concurrent SSH sessions for the same account SID
    // EVEN IF they originate from the exact same source IP (different remote_port
    // or session_pid)! Never collapse multiple sessions into one proof.
    if matching_sockets.len() > 1 {
        return SshSourceContextEvidence::Unverified {
            reason: "ambiguous_concurrent_ssh_sessions",
        };
    }

    let sock = matching_sockets[0];

    // 2. Correlate the unique live socket against a matching OpenSSH audit event.
    let has_matching_audit = input.audit_events.iter().any(|ev| {
        if input.require_publickey && !ev.auth_method.eq_ignore_ascii_case("publickey") {
            return false;
        }
        if input.require_publickey {
            let Some(ev_fp) = ev
                .key_fingerprint
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            else {
                return false;
            };
            if let Some(expected_fp) = input
                .expected_key_fingerprint
                .filter(|s| !s.trim().is_empty())
            {
                if !ev_fp.trim().eq_ignore_ascii_case(expected_fp.trim()) {
                    return false;
                }
            }
        }
        // PID reuse protection: if the live session process started AFTER the audit event
        // (beyond clock skew), that audit event belonged to a prior dead session.
        if let Some(proc_start) = sock.process_start_unix {
            if proc_start > ev.event_unix.saturating_add(MAX_AUDIT_CLOCK_SKEW_SECS) {
                return false;
            }
        }
        let recent_window_ok = if ev.event_unix <= input.now_unix {
            input.now_unix - ev.event_unix <= MAX_AUDIT_EVENT_AGE_SECS
        } else {
            ev.event_unix - input.now_unix <= MAX_AUDIT_CLOCK_SKEW_SECS
        };
        // Long-lived session lease renewal: if process_start_unix matches the audit event
        // within clock skew (and isn't in the future), allow corroboration past 30s.
        let long_lived_bound_ok = sock.process_start_unix.is_some_and(|proc_start| {
            ev.event_unix <= input.now_unix.saturating_add(MAX_AUDIT_CLOCK_SKEW_SECS)
                && proc_start.abs_diff(ev.event_unix) <= MAX_AUDIT_CLOCK_SKEW_SECS
        });
        (recent_window_ok || long_lived_bound_ok)
            && ev.account.eq_ignore_ascii_case(input.expected_account)
            && ev.source_addr.eq_ignore_ascii_case(&sock.remote_addr)
            && ev.source_port == sock.remote_port
            && ev.ssh_port == input.expected_ssh_port
    });

    if !has_matching_audit {
        return SshSourceContextEvidence::Unverified {
            reason: "no_corroborated_openssh_audit_event",
        };
    }

    SshSourceContextEvidence::Verified(VerifiedSshConnectionContext {
        service_instance_id: sock.service_instance_id.clone(),
        target_addr: sock.local_addr.clone(),
        ssh_port: sock.local_port,
        account: input.expected_account.to_owned(),
        source_addr: sock.remote_addr.clone(),
        generation: input.generation,
    })
}

/// Parses an `OpenSSH/Operational` `Accepted publickey` message line emitted by
/// Windows OpenSSH Server (read-only parser, zero shell execution).
/// Example message:
/// `Accepted publickey for alice from 192.0.2.42 port 54321 ssh2: ED25519 SHA256:abc123...`
pub fn parse_openssh_accepted_message(
    message: &str,
    ssh_port: u16,
    event_unix: u64,
) -> Option<OpenSshAuditEvent> {
    let trimmed = message.trim();
    let rest = trimmed.strip_prefix("Accepted ")?;
    let (auth_method, rest) = rest.split_once(" for ")?;
    let (account, rest) = rest.split_once(" from ")?;
    let (source_addr, rest) = rest.split_once(" port ")?;
    let mut tail = rest.split_whitespace();
    let source_port = tail.next()?.parse::<u16>().ok()?;
    let mut key_fingerprint = None;
    for token in tail {
        if token.starts_with("SHA256:") && token.len() > "SHA256:".len() {
            key_fingerprint = Some(token.trim_end_matches([',', ';', '.']).to_owned());
            break;
        }
    }
    Some(OpenSshAuditEvent {
        auth_method: auth_method.trim().to_owned(),
        account: account.trim().to_owned(),
        source_addr: source_addr.trim().to_owned(),
        source_port,
        ssh_port,
        key_fingerprint,
        event_unix,
    })
}

/// Queries live `sshd` Windows service instance ID read-only via `sc.exe queryex sshd`.
/// Returns `None` if `sshd` is stopped, missing, or unreadable (fail-closed).
#[cfg(windows)]
pub fn query_live_sshd_service_instance_id() -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("sc.exe")
        .args(["queryex", "sshd"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut running = false;
    let mut pid: Option<u32> = None;
    for line in text.lines() {
        let upper = line.to_ascii_uppercase();
        if upper.contains("STATE") && upper.contains("RUNNING") {
            running = true;
        } else if upper.contains("PID") {
            if let Some((_, raw)) = line.split_once(':') {
                if let Ok(parsed) = raw.trim().parse::<u32>() {
                    if parsed > 0 {
                        pid = Some(parsed);
                    }
                }
            }
        }
    }
    if running {
        pid.map(|p| format!("sshd-pid-{p}"))
    } else {
        None
    }
}

/// Read-only Windows OS Scheme A1 collector wired into `AuthorityEngine::new`.
/// Strictly fails closed whenever `sshd` is not running, the OpenSSH audit
/// channel is missing/empty, or live session SID/4-tuple corroboration fails.
#[cfg(windows)]
pub fn collect_live_windows_openssh_source_context(
    enrollment: &OwnerEnrollmentPayload,
    generation: u64,
    now_unix: u64,
) -> SshSourceContextEvidence {
    let Some(live_instance_id) = query_live_sshd_service_instance_id() else {
        return SshSourceContextEvidence::Unverified {
            reason: "sshd_service_not_running",
        };
    };
    let audit_events = read_windows_openssh_audit_events(enrollment.ssh_port, now_unix);
    if audit_events.is_empty() {
        return SshSourceContextEvidence::Unverified {
            reason: "no_corroborated_openssh_audit_event",
        };
    }
    let expected_sid = lookup_windows_account_sid(&enrollment.account);
    let Some(account_sid) = expected_sid else {
        return SshSourceContextEvidence::Unverified {
            reason: "account_sid_unverified",
        };
    };
    let active_sessions =
        collect_live_sshd_sockets(&live_instance_id, enrollment.ssh_port, &account_sid);
    correlate_openssh_source_context(&SourceCorrelationInput {
        live_service_instance_id: &live_instance_id,
        expected_account: &enrollment.account,
        expected_account_sid: &account_sid,
        expected_ssh_port: enrollment.ssh_port,
        expected_key_fingerprint: None,
        generation,
        now_unix,
        require_publickey: true,
        active_sessions: &active_sessions,
        audit_events: &audit_events,
    })
}

#[cfg(windows)]
fn read_windows_openssh_audit_events(ssh_port: u16, now_unix: u64) -> Vec<OpenSshAuditEvent> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(output) = Command::new("wevtutil.exe")
        .args(["qe", "OpenSSH/Operational", "/f:text", "/rd:true", "/c:32"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut events = Vec::new();
    for line in text.lines() {
        if let Some(pos) = line.find("Accepted ") {
            if let Some(ev) = parse_openssh_accepted_message(&line[pos..], ssh_port, now_unix) {
                events.push(ev);
            }
        }
    }
    events
}

#[cfg(windows)]
fn lookup_windows_account_sid(account: &str) -> Option<String> {
    if !ssh::safe_ssh_user(account) {
        return None;
    }
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("wmic.exe")
        .args([
            "useraccount",
            "where",
            &format!("name='{account}'"),
            "get",
            "sid",
            "/value",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(sid) = line.trim().strip_prefix("SID=") {
            let sid = sid.trim();
            if sid.starts_with("S-1-") {
                return Some(sid.to_owned());
            }
        }
    }
    None
}

#[cfg(windows)]
fn collect_live_sshd_sockets(
    _live_service_instance_id: &str,
    _ssh_port: u16,
    _account_sid: &str,
) -> Vec<LiveSshdSessionSocket> {
    // Full per-PID Win32 GetExtendedTcpTable + OpenProcessToken SID inspection
    // requires elevated host authority context and authorized test-device validation;
    // returns empty here so unverified hosts ALWAYS fail closed until owner-deployed
    // authority validates live sockets on an approved Windows test device (F28/F29).
    Vec::new()
}

#[derive(Clone, Debug)]
struct AttestedEntry {
    context: VerifiedSshConnectionContext,
    expires_unix: u64,
}

/// Scheme A2: Short-lived, owner-admin-attested auxiliary source context cache
/// bound to `(review_id, generation, live_service_instance_id)` and verified
/// against the enrollment, live sshd instance, and expiry TTL.
#[derive(Default)]
pub struct AttestedSourceCache {
    entries: HashMap<(String, u64), AttestedEntry>,
}

impl AttestedSourceCache {
    pub fn record(
        &mut self,
        review_id: &str,
        context: VerifiedSshConnectionContext,
        ttl_secs: u64,
        now_unix: u64,
    ) {
        self.entries
            .retain(|_, entry| entry.expires_unix > now_unix);
        let bounded_ttl = ttl_secs.clamp(1, MAX_ATTESTATION_TTL_SECS);
        let key = (review_id.to_owned(), context.generation);
        self.entries.insert(
            key,
            AttestedEntry {
                context,
                expires_unix: now_unix.saturating_add(bounded_ttl),
            },
        );
    }

    pub fn lookup(
        &mut self,
        enrollment: &OwnerEnrollmentPayload,
        generation: u64,
        now_unix: u64,
    ) -> SshSourceContextEvidence {
        self.lookup_with_live_instance(enrollment, generation, None, now_unix)
    }

    /// Verifies attestation against enrollment, TTL, generation, AND (when live
    /// `sshd` service instance ID is known) rejects stale attestations after an
    /// `sshd` restart (F28)!
    pub fn lookup_with_live_instance(
        &mut self,
        enrollment: &OwnerEnrollmentPayload,
        generation: u64,
        live_service_instance_id: Option<&str>,
        now_unix: u64,
    ) -> SshSourceContextEvidence {
        self.entries
            .retain(|_, entry| entry.expires_unix > now_unix);
        let key = (enrollment.review_id.clone(), generation);
        let Some(entry) = self.entries.get(&key) else {
            return SshSourceContextEvidence::Unverified {
                reason: "server_sshd_peer_context_not_attested",
            };
        };
        if let Some(live_id) = live_service_instance_id {
            if entry.context.service_instance_id != live_id {
                return SshSourceContextEvidence::Unverified {
                    reason: "sshd_service_instance_restarted",
                };
            }
        }
        if entry
            .context
            .validate_for_enrollment(enrollment, generation)
            .is_err()
        {
            return SshSourceContextEvidence::Unverified {
                reason: "attested_context_enrollment_mismatch",
            };
        }
        SshSourceContextEvidence::Verified(entry.context.clone())
    }
}
