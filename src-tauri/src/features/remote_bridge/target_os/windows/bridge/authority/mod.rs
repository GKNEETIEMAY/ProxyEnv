//! Independent Windows device-owner authorization, enrollment store, status
//! responder client, and deployable single-device authority engine (C02).
//!
//! Security boundary:
//! - Enrollment records are accepted ONLY when signed by an Ed25519 issuer key
//!   pinned out-of-band in the protected local application data root.
//! - Ordinary RouteSpan UI, IPC callers, SSH configs, and remote SSH login
//!   outputs can NEVER mint enrollments, leases, status proofs, or listener
//!   audits.
//! - `REVIEWED_TEST_HOSTS` remains empty; real device activation requires
//!   explicit maintainer approval and independent out-of-band enrollment.

#[cfg(windows)]
mod cli;
mod client;
mod policy;
mod protocol;
mod server;
mod state;
mod supervision;

#[cfg(windows)]
pub use cli::run_authority_cli;
pub use client::AuthorityClient;
pub use protocol::{
    production_data_root, production_frozen_root, production_history_dir, unix_now, EnrolledHost,
    EnrollmentLookup, EnrollmentStore, ShellSupervisionReceipt,
};
#[cfg(test)]
pub use protocol::{
    OwnerEnrollmentPayload, SignedEnrollmentBundle, TrustedIssuerEntry, TrustedIssuersFile,
};
#[cfg(test)]
pub use server::{AuthorityEngine, AuthorityServer};
