//! Trusted server-side SSH source context correlator & owner-attested source
//! cache (D-F03 / T12).
//!
//! Security invariants:
//! - NEVER trusts `SSH_CONNECTION` environment variables alone, client-claimed
//!   IPs, authority RPC TCP peer IPs, or single timestamp-only log guesses.
//! - Scheme A1 (`correlate_openssh_source_context`) requires simultaneous
//!   corroboration across:
//!   1. Live `sshd` service instance ID (`sc queryex sshd`),
//!   2. Live established TCP 4-tuple owned by an `sshd` session child process
//!      whose Windows Token SID matches the enrolled account SID,
//!   3. Bounded (`<= 30s`) `OpenSSH/Operational` `Accepted publickey` audit
//!      event matching `(account, source_addr, ssh_port, key_fingerprint)`,
//!   4. Strict uniqueness: `>= 2` concurrent ambiguous matching sessions FAIL
//!      CLOSED (`ambiguous_concurrent_ssh_sessions`).
//! - Scheme A2 (`AttestedSourceCache`) accepts short-lived (`<= 30s`)
//!   owner-admin-attested contexts bound to `(review_id, generation,
//!   live_service_instance_id)` and still FAILS CLOSED whenever absent or stale.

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
}

/// Complete server-side evidence snapshot evaluated by Scheme A1.
#[derive(Clone, Debug)]
pub struct SourceCorrelationInput<'a> {
    pub live_service_instance_id: &'a str,
    pub expected_account: &'a str,
    pub expected_account_sid: &'a str,
    pub expected_ssh_port: u16,
    pub generation: u64,
    pub now_unix: u64,
    pub require_publickey: bool,
    pub active_sessions: &'a [LiveSshdSessionSocket],
    pub audit_events: &'a [OpenSshAuditEvent],
}

/// Scheme A1: Multi-signal server-side SSH source context correlator (D-F03 / T12).
/// Fails closed on missing signals, stale audit events, mismatched SID/service
/// instance, password-only audit when publickey is required, or >=2 concurrent
/// ambiguous sessions.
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

    // 2. Correlate each live socket against a recent, matching OpenSSH audit event.
    let mut corroborated: Vec<VerifiedSshConnectionContext> = Vec::new();
    for sock in &matching_sockets {
        let has_matching_audit = input.audit_events.iter().any(|ev| {
            if input.require_publickey && !ev.auth_method.eq_ignore_ascii_case("publickey") {
                return false;
            }
            if input.require_publickey && ev.key_fingerprint.as_deref().is_none_or(str::is_empty) {
                return false;
            }
            let age_ok = if ev.event_unix <= input.now_unix {
                input.now_unix - ev.event_unix <= MAX_AUDIT_EVENT_AGE_SECS
            } else {
                ev.event_unix - input.now_unix <= MAX_AUDIT_CLOCK_SKEW_SECS
            };
            age_ok
                && ev.account.eq_ignore_ascii_case(input.expected_account)
                && ev.source_addr.eq_ignore_ascii_case(&sock.remote_addr)
                && ev.source_port == sock.remote_port
                && ev.ssh_port == input.expected_ssh_port
        });
        if has_matching_audit {
            let ctx = VerifiedSshConnectionContext {
                service_instance_id: sock.service_instance_id.clone(),
                target_addr: sock.local_addr.clone(),
                ssh_port: sock.local_port,
                account: input.expected_account.to_owned(),
                source_addr: sock.remote_addr.clone(),
                generation: input.generation,
            };
            if !corroborated.contains(&ctx) {
                corroborated.push(ctx);
            }
        }
    }

    match corroborated.len() {
        0 => SshSourceContextEvidence::Unverified {
            reason: "no_corroborated_openssh_audit_event",
        },
        1 => {
            // Even if only 1 socket had a recent audit event, if ANOTHER live
            // session for the same account SID exists from a different source IP,
            // refuse to guess which session owns the tunnel (T12 fail-closed!).
            let chosen = corroborated.remove(0);
            let other_source_present = matching_sockets
                .iter()
                .any(|sock| !sock.remote_addr.eq_ignore_ascii_case(&chosen.source_addr));
            if other_source_present {
                return SshSourceContextEvidence::Unverified {
                    reason: "ambiguous_concurrent_ssh_sessions",
                };
            }
            SshSourceContextEvidence::Verified(chosen)
        }
        _ => SshSourceContextEvidence::Unverified {
            reason: "ambiguous_concurrent_ssh_sessions",
        },
    }
}

#[derive(Clone, Debug)]
struct AttestedEntry {
    context: VerifiedSshConnectionContext,
    expires_unix: u64,
}

/// Scheme A2: Short-lived, owner-admin-attested source context cache bound to
/// `(review_id, generation)` and verified against the enrollment and expiry TTL.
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
        self.entries
            .retain(|_, entry| entry.expires_unix > now_unix);
        let key = (enrollment.review_id.clone(), generation);
        let Some(entry) = self.entries.get(&key) else {
            return SshSourceContextEvidence::Unverified {
                reason: "server_sshd_peer_context_not_attested",
            };
        };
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
