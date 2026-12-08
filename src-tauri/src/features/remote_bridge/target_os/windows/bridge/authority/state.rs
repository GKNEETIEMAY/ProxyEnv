//! Persistent authority review records, monotonic sequence tracking, and
//! state file I/O.

use super::protocol::OwnerEnrollmentPayload;
use crate::features::remote_bridge::BridgeResult;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReviewRecord {
    pub enrollment: OwnerEnrollmentPayload,
    pub sequence: u64,
    pub revoked: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityPersistentState {
    pub version: u8,
    pub reviews: Vec<AuthorityReviewRecord>,
}

pub(super) fn write_atomic_file(path: &Path, bytes: &[u8]) -> BridgeResult<()> {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
    let temp = path.with_extension(format!("tmp-{}", hex::encode(nonce)));
    {
        let mut file = fs::File::create(&temp).map_err(|_| "stateUnavailable")?;
        file.write_all(bytes).map_err(|_| "stateUnavailable")?;
        file.sync_all().map_err(|_| "stateUnavailable")?;
    }
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path).map_err(|_| "stateUnavailable")?;
    Ok(())
}

pub(super) fn save_authority_state(
    state_dir: &Path,
    state: &AuthorityPersistentState,
) -> BridgeResult<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|_| "stateUnavailable")?;
    write_atomic_file(&state_dir.join("authority-state.json"), &bytes)
}

pub(super) fn load_authority_state(state_dir: &Path) -> BridgeResult<AuthorityPersistentState> {
    let bytes = fs::read(state_dir.join("authority-state.json")).map_err(|_| "stateUnavailable")?;
    let state: AuthorityPersistentState =
        serde_json::from_slice(&bytes).map_err(|_| "stateUnavailable")?;
    if state.version != 1 {
        return Err("stateUnavailable".into());
    }
    Ok(state)
}
