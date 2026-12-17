//! Token-free cleanup ownership survives an application crash. Session secrets do not.
//!
//! Concurrency & Transaction Invariants (DF-CLOSE-01 / R-07):
//! - NEVER assumes the caller holds the global `remote_bridge::Store` mutex.
//! - Serializes every read-modify-write of `vscode-network-owners.json` via
//!   `OWNER_FILE_LOCK` (never held across SSH I/O) using CAS by `(target, session)`.
//! - Serializes remote `Machine/settings.json` mutations per
//!   `(target, account, "vscode-machine-settings")` via the shared
//!   `SessionOperationRegistry::remote_resource_mutex`, coordinating both
//!   VS Code network isolation and Claude extension settings edits.
//! - Enforces `SessionWritePermit` fencing BEFORE mutating owner state or
//!   issuing remote SSH writes so a concurrent freeze/disconnect blocks stale
//!   writes before they touch the target.

use super::{
    recovery::{
        ManagedResourceKind, OriginalValue, RecoveryJournal, ResourceOwnership, TargetPlatformKind,
        UndoAction,
    },
    session_ops::SessionWritePermit,
    ssh, store, BridgeResult, Endpoint,
};
use crate::services::local_file;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

pub(in crate::features::remote_bridge) const VSCODE_MACHINE_SETTINGS_RESOURCE_SCOPE: &str =
    "vscode-machine-settings";

static OWNER_FILE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn owner_file_lock() -> BridgeResult<std::sync::MutexGuard<'static, ()>> {
    OWNER_FILE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "stateUnavailable".into())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    target: String,
    session: String,
    fingerprint: String,
}

fn default_owners_path() -> BridgeResult<PathBuf> {
    dirs::data_local_dir()
        .map(|root| root.join("ProxyEnv/vscode-network-owners.json"))
        .ok_or_else(|| "stateUnavailable".into())
}

fn load_at(path: &Path) -> BridgeResult<Vec<Owner>> {
    let Some(bytes) = local_file::safe_read(path, 32768).map_err(|_| "stateUnavailable")? else {
        return Ok(Vec::new());
    };
    let owners: Vec<Owner> = serde_json::from_slice(&bytes).map_err(|_| "stateUnavailable")?;
    if owners.len() > 32
        || owners.iter().any(|owner| {
            owner.target.is_empty()
                || owner.target.len() > 256
                || owner.target.chars().any(char::is_control)
                || owner.session.len() != 32
                || !owner.session.bytes().all(|b| b.is_ascii_hexdigit())
                || owner.fingerprint.len() != 64
                || !owner.fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
        })
    {
        return Err("stateUnavailable".into());
    }
    Ok(owners)
}

fn save_at(path: &Path, owners: &[Owner]) -> BridgeResult<()> {
    fs::create_dir_all(path.parent().ok_or("stateUnavailable")?).map_err(|_| "stateUnavailable")?;
    let bytes = serde_json::to_vec(owners).map_err(|_| "stateUnavailable")?;
    local_file::atomic_write(path, &bytes, "vscode-network-owners")
        .map_err(|_| "stateUnavailable".into())
}

fn restore_owner_remote(owner: &Owner, fingerprint: &str) -> BridgeResult<()> {
    if owner.fingerprint != fingerprint {
        return Err("sshConfigChanged".into());
    }
    ssh::extension_remote(
        &owner.target,
        &json!({
            "operation":"network-restore", "sessionId":owner.session
        }),
    )?;
    Ok(())
}

fn resolve_account_for_target(target: &str) -> String {
    ssh::target(target)
        .ok()
        .and_then(|item| item.user)
        .unwrap_or_default()
}

pub(in crate::features::remote_bridge) fn is_managed(target: &str) -> BridgeResult<bool> {
    let path = default_owners_path()?;
    let _guard = owner_file_lock()?;
    Ok(load_at(&path)?.iter().any(|owner| owner.target == target))
}

#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn is_managed_by_session(
    target: &str,
    session: &str,
) -> BridgeResult<bool> {
    let path = default_owners_path()?;
    let _guard = owner_file_lock()?;
    Ok(load_at(&path)?
        .iter()
        .any(|owner| owner.target == target && owner.session == session))
}

#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn managed_session_id(
    target: &str,
) -> BridgeResult<Option<String>> {
    let path = default_owners_path()?;
    let _guard = owner_file_lock()?;
    Ok(load_at(&path)?
        .into_iter()
        .find(|owner| owner.target == target)
        .map(|owner| owner.session))
}

fn restore_with_ops(
    owners_path: &Path,
    target: &str,
    account: &str,
    expected_session: Option<&str>,
    get_fingerprint: impl FnOnce(&str) -> BridgeResult<String>,
    run_restore: impl FnOnce(&Owner, &str) -> BridgeResult<()>,
) -> BridgeResult<()> {
    let resource_mutex = store().ops.remote_resource_mutex(
        target,
        account,
        VSCODE_MACHINE_SETTINGS_RESOURCE_SCOPE,
    )?;
    let _resource_guard = resource_mutex.lock().map_err(|_| "stateUnavailable")?;

    let owner = {
        let _file_guard = owner_file_lock()?;
        let owners = load_at(owners_path)?;
        owners.into_iter().find(|item| {
            item.target == target && expected_session.is_none_or(|sess| item.session == sess)
        })
    };
    let Some(owner) = owner else {
        return Ok(());
    };

    let fingerprint = get_fingerprint(target)?;
    match run_restore(&owner, &fingerprint) {
        Ok(()) => {}
        Err(code) if code == "vscodeServerMissing" => {
            // Remote VS Code Server directory does not exist, so no managed
            // Machine/settings.json exists to restore; retire the stale owner.
        }
        Err(code) => return Err(code),
    }

    // CAS removal: delete ONLY the exact `(target, session)` entry we restored so
    // a newer session that replaced ownership cannot be erased by a stale restore.
    {
        let _file_guard = owner_file_lock()?;
        let mut current = load_at(owners_path)?;
        let before_len = current.len();
        current.retain(|item| !(item.target == owner.target && item.session == owner.session));
        if current.len() != before_len {
            save_at(owners_path, &current)?;
        }
    }
    Ok(())
}

pub(in crate::features::remote_bridge) fn restore(target: &str) -> BridgeResult<()> {
    let path = default_owners_path()?;
    let account = resolve_account_for_target(target);
    restore_with_ops(
        &path,
        target,
        &account,
        None,
        ssh::fingerprint,
        restore_owner_remote,
    )?;
    if let Ok(journal) = RecoveryJournal::open_default() {
        let _ = journal.mark_restored(
            target,
            TargetPlatformKind::Linux,
            "helper:vscode_network",
            super::recovery_now_secs(),
        );
    }
    Ok(())
}

/// Restores VS Code network isolation ONLY if owned by `expected_session`
/// (prevents a slow disconnect of an old session from undoing a new session's
/// VS Code network setup).
pub(in crate::features::remote_bridge) fn restore_for_session(
    target: &str,
    expected_session: &str,
) -> BridgeResult<()> {
    let path = default_owners_path()?;
    let account = resolve_account_for_target(target);
    restore_with_ops(
        &path,
        target,
        &account,
        Some(expected_session),
        ssh::fingerprint,
        restore_owner_remote,
    )?;
    if let Ok(journal) = RecoveryJournal::open_default() {
        let _ = journal.mark_restored(
            target,
            TargetPlatformKind::Linux,
            "helper:vscode_network",
            super::recovery_now_secs(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_with_ops(
    owners_path: &Path,
    journal: Option<&RecoveryJournal>,
    target: &str,
    account: &str,
    session: &str,
    fingerprint: &str,
    generation: u64,
    proxy: Option<&Endpoint>,
    check_fenced: impl Fn() -> BridgeResult<()>,
    mut run_restore: impl FnMut(&Owner, &str) -> BridgeResult<()>,
    run_apply: impl FnOnce() -> BridgeResult<()>,
) -> BridgeResult<()> {
    // Fence check 1: before acquiring per-resource lock.
    check_fenced()?;

    let resource_mutex = store().ops.remote_resource_mutex(
        target,
        account,
        VSCODE_MACHINE_SETTINGS_RESOURCE_SCOPE,
    )?;
    let _resource_guard = resource_mutex.lock().map_err(|_| "stateUnavailable")?;

    // Fence check 2: after acquiring per-resource lock, BEFORE any owner file or remote mutation.
    check_fenced()?;

    // Check existing owner under file lock, then run any prior-session restore OUTSIDE file lock.
    let prior_owner = {
        let _file_guard = owner_file_lock()?;
        let owners = load_at(owners_path)?;
        owners.into_iter().find(|owner| owner.target == target)
    };
    if let Some(owner) = prior_owner {
        if owner.fingerprint != fingerprint {
            return Err("sshConfigChanged".into());
        }
        if owner.session != session {
            match run_restore(&owner, fingerprint) {
                Ok(()) => {}
                Err(code) if code == "vscodeServerMissing" => {}
                Err(code) => return Err(code),
            }
            let _file_guard = owner_file_lock()?;
            let mut current = load_at(owners_path)?;
            current.retain(|item| !(item.target == owner.target && item.session == owner.session));
            save_at(owners_path, &current)?;
        }
    }

    // Fence check 3: immediately before persisting intent & calling remote SSH apply.
    check_fenced()?;

    let newly_owned = {
        let _file_guard = owner_file_lock()?;
        let mut owners = load_at(owners_path)?;
        if owners.iter().any(|owner| owner.target == target) {
            false
        } else {
            if owners.len() >= 32 {
                return Err("stateUnavailable".into());
            }
            owners.push(Owner {
                target: target.into(),
                session: session.into(),
                fingerprint: fingerprint.into(),
            });
            // Persist before sending: a lost SSH reply must not lose restoration ownership.
            save_at(owners_path, &owners)?;
            true
        }
    };

    let written_marker = match proxy {
        Some(ep) => format!(
            "managed:vscode_network:port={}:session={}",
            ep.remote_port,
            &session[..8.min(session.len())]
        ),
        None => format!(
            "managed:vscode_network:ai_only:session={}",
            &session[..8.min(session.len())]
        ),
    };
    if let Some(rec_journal) = journal {
        let now = super::recovery_now_secs();
        if let Err(err) = rec_journal.record_intent(
            target,
            fingerprint,
            account,
            TargetPlatformKind::Linux,
            session,
            generation,
            "helper:vscode_network",
            ManagedResourceKind::HelperStaticFiles,
            "vscode_network",
            OriginalValue::Known("original:vscode_network".to_owned()),
            &written_marker,
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RestoreValue,
            Some("vscodeMachineSettings".to_owned()),
            None,
            now,
        ) {
            if newly_owned {
                if let Ok(_file_guard) = owner_file_lock() {
                    if let Ok(mut current) = load_at(owners_path) {
                        current
                            .retain(|owner| !(owner.target == target && owner.session == session));
                        let _ = save_at(owners_path, &current);
                    }
                }
            }
            return Err(err);
        }
    }

    if let Err(code) = run_apply() {
        if newly_owned
            && matches!(
                code.as_str(),
                "vscodeServerMissing" | "remoteNodeMissing" | "remoteNodeUnsupported"
            )
        {
            // Failed strictly before opening or modifying any remote VS Code file;
            // roll back the newly created owner entry so disconnect does not chase
            // a non-existent remote state.
            if let Ok(_file_guard) = owner_file_lock() {
                if let Ok(mut current) = load_at(owners_path) {
                    current.retain(|owner| !(owner.target == target && owner.session == session));
                    let _ = save_at(owners_path, &current);
                }
            }
            if let Some(rec_journal) = journal {
                let _ = rec_journal.mark_restored(
                    target,
                    TargetPlatformKind::Linux,
                    "helper:vscode_network",
                    super::recovery_now_secs(),
                );
            }
        }
        return Err(code);
    }

    if let Some(rec_journal) = journal {
        let applied_now = super::recovery_now_secs();
        let _updated_record = rec_journal.mark_applied(
            target,
            TargetPlatformKind::Linux,
            "helper:vscode_network",
            &written_marker,
            applied_now,
        )?;
        if let Ok(profile) =
            rec_journal.load_profile(target, TargetPlatformKind::Linux, applied_now)
        {
            super::record_verified_session_observation(
                target,
                fingerprint,
                account,
                TargetPlatformKind::Linux,
                generation,
                profile.revision,
                "helper:vscode_network",
                Some(written_marker),
                true,
                applied_now,
            );
        }
    }
    Ok(())
}

pub(in crate::features::remote_bridge) fn apply_fenced(
    target: &str,
    session: &str,
    fingerprint: &str,
    proxy: Option<&Endpoint>,
    permit: &SessionWritePermit,
) -> BridgeResult<()> {
    let path = default_owners_path()?;
    let journal = RecoveryJournal::open_default()?;
    let account = if permit.binding().account.is_empty() {
        resolve_account_for_target(target)
    } else {
        permit.binding().account.clone()
    };
    let generation = permit.binding().generation;
    apply_with_ops(
        &path,
        Some(&journal),
        target,
        &account,
        session,
        fingerprint,
        generation,
        proxy,
        || permit.check_active(),
        restore_owner_remote,
        || {
            ssh::extension_remote(
                target,
                &json!({
                    "operation": "network-apply",
                    "sessionId": session,
                    "proxyPort": proxy.map(|endpoint| endpoint.remote_port),
                    "proxyProtocol": proxy.map(|endpoint| endpoint.local.protocol),
                }),
            )
            .map(|_| ())
        },
    )
}

#[allow(dead_code)]
pub(super) fn apply(
    target: &str,
    session: &str,
    fingerprint: &str,
    proxy: Option<&Endpoint>,
) -> BridgeResult<()> {
    let path = default_owners_path()?;
    let journal = RecoveryJournal::open_default()?;
    let account = resolve_account_for_target(target);
    let generation = super::lock().map(|s| s.connection_generation).unwrap_or(0);
    apply_with_ops(
        &path,
        Some(&journal),
        target,
        &account,
        session,
        fingerprint,
        generation,
        proxy,
        || {
            if super::is_stopping() || store().ops.is_generation_frozen(generation) {
                Err("operationCancelled".into())
            } else {
                Ok(())
            }
        },
        restore_owner_remote,
        || {
            ssh::extension_remote(
                target,
                &json!({
                    "operation": "network-apply",
                    "sessionId": session,
                    "proxyPort": proxy.map(|endpoint| endpoint.remote_port),
                    "proxyProtocol": proxy.map(|endpoint| endpoint.local.protocol),
                }),
            )
            .map(|_| ())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_bridge::session_ops::{SessionOpKind, WritePermitBinding};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Barrier,
    };

    fn temp_owners_file(label: &str) -> (PathBuf, PathBuf) {
        let mut nonce = [0u8; 6];
        let _ = getrandom::fill(&mut nonce);
        let dir = std::env::temp_dir().join(format!(
            "routespan-vscode-owners-{label}-{}",
            hex::encode(nonce)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("vscode-network-owners.json");
        (dir, file)
    }

    #[test]
    fn frozen_permit_blocks_remote_apply_before_touching_owners_or_ssh() {
        let (dir, file) = temp_owners_file("freeze-before-apply");
        let journal = RecoveryJournal::open_at(dir.join("journal"));
        let session = "a".repeat(32);
        let fp = "b".repeat(64);
        let target = format!(
            "freeze-target-{}",
            hex::encode(&dir.to_string_lossy().as_bytes()[..4])
        );

        let permit = store()
            .ops
            .try_acquire_write_permit(WritePermitBinding {
                device_id: target.clone(),
                account: "alice".into(),
                host_fingerprint: fp.clone(),
                generation: 99_001,
                kind: SessionOpKind::VscodeNetworkApply,
            })
            .unwrap();
        store().ops.freeze_generation(99_001);

        let ssh_called = AtomicBool::new(false);
        let err = apply_with_ops(
            &file,
            Some(&journal),
            &target,
            "alice",
            &session,
            &fp,
            99_001,
            None,
            || permit.check_active(),
            |_, _| Ok(()),
            || {
                ssh_called.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err, "operationCancelled");
        assert!(!ssh_called.load(Ordering::SeqCst));
        assert!(load_at(&file).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_restore_does_not_erase_newer_session_owner() {
        let (dir, file) = temp_owners_file("cas-restore");
        let target = format!(
            "cas-target-{}",
            hex::encode(&dir.to_string_lossy().as_bytes()[..4])
        );
        let fp = "c".repeat(64);
        let session1 = "1".repeat(32);
        let session2 = "2".repeat(32);
        save_at(
            &file,
            &[Owner {
                target: target.clone(),
                session: session1.clone(),
                fingerprint: fp.clone(),
            }],
        )
        .unwrap();

        restore_with_ops(
            &file,
            &target,
            "alice",
            Some(&session1),
            |_| Ok(fp.clone()),
            |_, _| {
                // Simulate a newer session replacing ownership before restore returns.
                let _g = owner_file_lock().unwrap();
                save_at(
                    &file,
                    &[Owner {
                        target: target.clone(),
                        session: session2.clone(),
                        fingerprint: fp.clone(),
                    }],
                )
                .unwrap();
                Ok(())
            },
        )
        .unwrap();

        let owners = load_at(&file).unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].session, session2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lost_ssh_reply_retains_owner_and_prepared_journal_for_recovery() {
        let (dir, file) = temp_owners_file("lost-reply");
        let journal = RecoveryJournal::open_at(dir.join("journal"));
        let target = format!(
            "lost-target-{}",
            hex::encode(&dir.to_string_lossy().as_bytes()[..4])
        );
        let fp = "d".repeat(64);
        let session = "3".repeat(32);

        let err = apply_with_ops(
            &file,
            Some(&journal),
            &target,
            "alice",
            &session,
            &fp,
            42,
            None,
            || Ok(()),
            |_, _| Ok(()),
            || Err("sshTimeout".into()),
        )
        .unwrap_err();
        assert_eq!(err, "sshTimeout");
        // Owner must survive lost reply so recovery can cleanly undo it.
        let owners = load_at(&file).unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].session, session);
        let profile = journal
            .load_profile(&target, TargetPlatformKind::Linux, 100)
            .unwrap();
        let rec = profile
            .records
            .iter()
            .find(|r| r.resource_id == "helper:vscode_network")
            .expect("journal intent must persist across lost SSH reply");
        assert_eq!(
            rec.state,
            super::super::recovery::model::ResourceState::Prepared
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vscode_network_and_claude_extension_serialize_on_same_target_settings_mutex() {
        let (dir, file) = temp_owners_file("cross-write");
        let journal = RecoveryJournal::open_at(dir.join("journal"));
        let target = format!(
            "shared-target-{}",
            hex::encode(&dir.to_string_lossy().as_bytes()[..4])
        );
        let fp = "e".repeat(64);
        let session = "4".repeat(32);

        let in_critical = Arc::new(AtomicUsize::new(0));
        let overlap_detected = Arc::new(AtomicBool::new(false));
        let start_barrier = Arc::new(Barrier::new(2));

        let target_a = target.clone();
        let in_a = Arc::clone(&in_critical);
        let overlap_a = Arc::clone(&overlap_detected);
        let barrier_a = Arc::clone(&start_barrier);
        let file_a = file.clone();
        let journal_a = journal.clone();

        let t1 = std::thread::spawn(move || {
            barrier_a.wait();
            apply_with_ops(
                &file_a,
                Some(&journal_a),
                &target_a,
                "alice",
                &session,
                &fp,
                7,
                None,
                || Ok(()),
                |_, _| Ok(()),
                || {
                    if in_a.fetch_add(1, Ordering::SeqCst) > 0 {
                        overlap_a.store(true, Ordering::SeqCst);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    in_a.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap();
        });

        let target_b = target.clone();
        let in_b = Arc::clone(&in_critical);
        let overlap_b = Arc::clone(&overlap_detected);
        let barrier_b = Arc::clone(&start_barrier);
        let t2 = std::thread::spawn(move || {
            barrier_b.wait();
            let mutex = store()
                .ops
                .remote_resource_mutex(&target_b, "alice", VSCODE_MACHINE_SETTINGS_RESOURCE_SCOPE)
                .unwrap();
            let _guard = mutex.lock().unwrap();
            if in_b.fetch_add(1, Ordering::SeqCst) > 0 {
                overlap_b.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
            in_b.fetch_sub(1, Ordering::SeqCst);
        });

        t1.join().unwrap();
        t2.join().unwrap();
        assert!(
            !overlap_detected.load(Ordering::SeqCst),
            "vscode_network and Claude extension must serialize on the shared remote settings mutex"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
