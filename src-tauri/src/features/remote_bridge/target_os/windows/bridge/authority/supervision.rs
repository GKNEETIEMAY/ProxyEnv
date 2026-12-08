//! Supervision tracking records for managed remote shell attempts.

use super::super::safety::policy::ReviewScope;

#[derive(Clone, Debug)]
pub(super) struct ActiveSupervision {
    pub(super) review: ReviewScope,
    pub(super) generation: u64,
    pub(super) attempt_hex: String,
    pub(super) shell: String,
    pub(super) deadline_unix: u64,
    pub(super) pid: Option<u32>,
    pub(super) terminated: bool,
}
