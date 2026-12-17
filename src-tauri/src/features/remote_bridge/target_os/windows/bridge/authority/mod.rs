//! Independent Windows device-owner authorization, enrollment store, status
//! responder client, and deployable single-device authority engine (C02).
//!
//! Security boundary:
//! - Enrollment records are accepted ONLY when signed by an Ed25519 issuer key
//!   pinned out-of-band in the protected local application data root.
//! - Privileged authority operations require Protocol v2 Ed25519 client
//!   authentication bound to the enrollment's pinned `client_public_key_hex`,
//!   review scope, generation, purpose, expiry window, and single-use nonce.
//! - Ordinary RouteSpan UI, IPC callers, SSH configs, and remote SSH login
//!   outputs can NEVER mint enrollments, leases, status proofs, listener
//!   audits, or shell supervision receipts.
//! - `REVIEWED_TEST_HOSTS` remains empty; real device activation requires
//!   explicit maintainer approval and independent out-of-band enrollment.

#[cfg(windows)]
mod cli;
mod client;
#[cfg(windows)]
pub mod enrollment_manager;
#[cfg(windows)]
mod finalize_dispatcher;
mod policy;
mod protocol;
mod server;
pub mod source_context;
mod state;
mod supervision;

#[cfg(windows)]
pub use cli::run_authority_cli;
#[cfg(all(windows, test))]
pub use client::init_client_auth_key;
#[cfg(windows)]
pub use client::load_verified_client_auth_key;
pub use client::AuthorityClient;
#[cfg(windows)]
pub(in crate::features::remote_bridge) use finalize_dispatcher::build_target_finalize_dispatcher;
#[cfg(test)]
pub(super) use policy::{
    config_has_conditional_match_blocks, hash_sshd_config_with_includes,
    parse_effective_sshd_output, parse_sc_qc_binary_path, parse_sc_queryex_running_pid,
    permit_listen_allows_range, verify_authorized_keys_forwarding_policy,
    verify_effective_sshd_policy_evidence, SshSourceContextEvidence, SshdPolicyInspection,
    VerifiedSshConnectionContext,
};
#[cfg(test)]
pub(super) use protocol::sign_privileged_request;
pub use protocol::{
    production_data_root, production_frozen_root, production_history_dir, unix_now, EnrolledHost,
    EnrollmentLookup, EnrollmentStore, ShellSupervisionReceipt,
};
#[cfg(test)]
pub use protocol::{
    AuthorityWireRequest, AuthorityWireResponse, OwnerEnrollmentPayload, PrivilegedWireOp,
    SignedEnrollmentBundle, TrustedIssuerEntry, TrustedIssuersFile,
};
#[cfg(test)]
pub use server::{AuthorityEngine, AuthorityServer};
