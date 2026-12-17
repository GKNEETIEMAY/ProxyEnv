//! Comprehensive behavioral tests covering T18–T32 & T35 for the unified
//! three-mode configuration restore engine.

use super::{
    engine::{ObservedResource, ResourceAdapter, RestoreEngine, UndoReceipt},
    journal::{contains_secret_material, RecoveryJournal},
    known_hosts::{
        append_managed_known_host, remove_managed_known_host_cas, KnownHostsRemovalOutcome,
    },
    model::{
        compute_change_set_digest, ExitRestoreMode, ManagedResourceKind, ManagedResourceRecord,
        OriginalValue, PreviewItemAction, ResourceOwnership, ResourceState, TargetPlatformKind,
        UndoAction,
    },
};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Barrier, Mutex,
    },
    thread,
};

struct TempRecoveryDir(PathBuf);

impl TempRecoveryDir {
    fn new(label: &str) -> Self {
        let mut nonce = [0u8; 6];
        let _ = getrandom::fill(&mut nonce);
        let dir =
            std::env::temp_dir().join(format!("routespan-rec-{label}-{}", hex::encode(nonce)));
        fs::create_dir_all(&dir).expect("create temp recovery dir");
        Self(dir)
    }

    fn journal_root(&self) -> PathBuf {
        self.0.join("private-journal")
    }
}

impl Drop for TempRecoveryDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct MockSystemState {
    values: HashMap<String, Option<String>>,
    in_use: HashMap<String, bool>,
    reachable: bool,
    privileged: bool,
    auth_active: bool,
    revoke_after_undo_of: Option<String>,
    unverified_ids: HashMap<String, String>,
    events: Vec<String>,
}

impl MockSystemState {
    fn new() -> Self {
        Self {
            values: HashMap::new(),
            in_use: HashMap::new(),
            reachable: true,
            privileged: true,
            auth_active: true,
            revoke_after_undo_of: None,
            unverified_ids: HashMap::new(),
            events: Vec::new(),
        }
    }
}

impl ResourceAdapter for MockSystemState {
    fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
        ObservedResource {
            reachable: self.reachable,
            privileged: self.privileged,
            authorization_active: self.auth_active,
            in_use_by_others: *self.in_use.get(&record.resource_id).unwrap_or(&false),
            current_value: self.values.get(&record.resource_id).cloned().flatten(),
            observation_status: if self.reachable {
                super::model::ObservationStatus::LiveVerified
            } else {
                super::model::ObservationStatus::Offline
            },
            read_reason: if self.reachable {
                None
            } else {
                Some(super::model::ReadReason::Offline)
            },
            observed_at: Some(1000),
        }
    }

    fn apply_undo(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
        self.events.push(format!("undo:{}", record.resource_id));
        if let Some(guidance) = self.unverified_ids.get(&record.resource_id) {
            return UndoReceipt::UnverifiedPending {
                guidance: guidance.clone(),
            };
        }
        match &record.original_value {
            OriginalValue::Known(val) => {
                self.values
                    .insert(record.resource_id.clone(), Some(val.clone()));
            }
            OriginalValue::Absent => {
                self.values.insert(record.resource_id.clone(), None);
            }
            OriginalValue::Unknown => {
                return UndoReceipt::Failed {
                    reason: "unknownOriginalSnapshot".into(),
                };
            }
        }
        if self.revoke_after_undo_of.as_deref() == Some(record.resource_id.as_str()) {
            self.auth_active = false;
        }
        UndoReceipt::Verified
    }
}

fn seed_windows_session_journal(
    journal: &RecoveryJournal,
    device_id: &str,
    openssh_was_preexisting: bool,
) -> MockSystemState {
    let mut sys = MockSystemState::new();
    let now = 1_770_000_000u64;

    // 1. OpenSSH Server install
    let (install_orig, install_undo) = if openssh_was_preexisting {
        (
            OriginalValue::Known("Installed".into()),
            UndoAction::ManualOnly,
        )
    } else {
        (OriginalValue::Absent, UndoAction::UninstallPackage)
    };
    journal
        .record_intent(
            device_id,
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            "res-openssh-install",
            ManagedResourceKind::OpenSshServerInstall,
            "OpenSSH.Server~~~~0.0.1.0",
            install_orig,
            "Installed",
            if openssh_was_preexisting {
                ResourceOwnership::ExternalManual
            } else {
                ResourceOwnership::ManagedBySession
            },
            vec![],
            true,
            install_undo,
            Some("owner-approved".into()),
            Some("Remove-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0".into()),
            now,
        )
        .unwrap();
    if !openssh_was_preexisting {
        journal
            .mark_applied(
                device_id,
                TargetPlatformKind::Windows,
                "res-openssh-install",
                "Installed",
                now,
            )
            .unwrap();
    }
    sys.values
        .insert("res-openssh-install".into(), Some("Installed".into()));

    // 2. sshd service running (was Stopped)
    journal
        .record_intent(
            device_id,
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            "res-sshd-state",
            ManagedResourceKind::SshdServiceState,
            "sshd",
            OriginalValue::Known("Stopped".into()),
            "Running",
            ResourceOwnership::ManagedBySession,
            vec!["res-openssh-install".into()],
            true,
            UndoAction::StopService,
            Some("owner-approved".into()),
            Some("Stop-Service sshd".into()),
            now,
        )
        .unwrap();
    journal
        .mark_applied(
            device_id,
            TargetPlatformKind::Windows,
            "res-sshd-state",
            "Running",
            now,
        )
        .unwrap();
    sys.values
        .insert("res-sshd-state".into(), Some("Running".into()));

    // 3. Managed scoped firewall rule (was Absent)
    journal
        .record_intent(
            device_id,
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            "res-fw-rule",
            ManagedResourceKind::FirewallRule,
            "RouteSpan-OpenSSH-In-Public-22-192-0-2-42",
            OriginalValue::Absent,
            "Enabled:Public:TCP:22:192.0.2.42",
            ResourceOwnership::ManagedBySession,
            vec!["res-sshd-state".into()],
            true,
            UndoAction::RemoveCreated,
            Some("single-ip-192.0.2.42".into()),
            Some("Remove-NetFirewallRule -Name RouteSpan-OpenSSH-In-Public-22-192-0-2-42".into()),
            now,
        )
        .unwrap();
    journal
        .mark_applied(
            device_id,
            TargetPlatformKind::Windows,
            "res-fw-rule",
            "Enabled:Public:TCP:22:192.0.2.42",
            now,
        )
        .unwrap();
    sys.values.insert(
        "res-fw-rule".into(),
        Some("Enabled:Public:TCP:22:192.0.2.42".into()),
    );

    // 4. Network profile (was Public, changed by owner-approved action to Private)
    journal
        .record_intent(
            device_id,
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            "res-net-profile",
            ManagedResourceKind::NetworkProfileCategory,
            "Wi-Fi",
            OriginalValue::Known("Public".into()),
            "Private",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::RestoreValue,
            Some("owner-approved".into()),
            Some("Set-NetConnectionProfile -InterfaceAlias 'Wi-Fi' -NetworkCategory Public".into()),
            now,
        )
        .unwrap();
    journal
        .mark_applied(
            device_id,
            TargetPlatformKind::Windows,
            "res-net-profile",
            "Private",
            now,
        )
        .unwrap();
    sys.values
        .insert("res-net-profile".into(), Some("Private".into()));

    // 5. Newly added known_hosts entry (was Absent)
    journal
        .record_intent(
            device_id,
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            "res-known-hosts",
            ManagedResourceKind::KnownHostsEntry,
            "192.0.2.50 ssh-ed25519",
            OriginalValue::Absent,
            "192.0.2.50 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest routespan-managed-1",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::RemoveLine,
            None,
            None,
            now,
        )
        .unwrap();
    journal
        .mark_applied(
            device_id,
            TargetPlatformKind::Windows,
            "res-known-hosts",
            "192.0.2.50 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest routespan-managed-1",
            now,
        )
        .unwrap();
    sys.values.insert(
        "res-known-hosts".into(),
        Some("192.0.2.50 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest routespan-managed-1".into()),
    );

    // 6. AI tool config (was original-claude-cfg)
    journal
        .record_intent(
            device_id,
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-1",
            1,
            "res-ai-config",
            ManagedResourceKind::AiToolConfig,
            "claude/settings.json",
            OriginalValue::Known("original-claude-cfg".into()),
            "bridged-claude-cfg",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::RestoreValue,
            None,
            None,
            now,
        )
        .unwrap();
    journal
        .mark_applied(
            device_id,
            TargetPlatformKind::Windows,
            "res-ai-config",
            "bridged-claude-cfg",
            now,
        )
        .unwrap();
    sys.values
        .insert("res-ai-config".into(), Some("bridged-claude-cfg".into()));

    sys
}

#[test]
fn df_t18_and_t19_full_restore_respects_preexisting_software_and_rolls_back_session_additions() {
    let tmp = TempRecoveryDir::new("t18-t19");
    let journal = RecoveryJournal::open_at(tmp.journal_root());

    // T18: Pre-existing OpenSSH is NEVER uninstalled on FullRestore.
    let mut sys_pre = seed_windows_session_journal(&journal, "dev-preexisting", true);
    let profile_pre = journal
        .load_profile("dev-preexisting", TargetPlatformKind::Windows, 100)
        .unwrap();
    let preview_pre = RestoreEngine::build_preview(&profile_pre, 1, &ExitRestoreMode::FullRestore);
    assert!(preview_pre.can_execute);
    let openssh_item = preview_pre
        .items
        .iter()
        .find(|i| i.resource_id == "res-openssh-install")
        .unwrap();
    assert_eq!(openssh_item.selected_action, PreviewItemAction::ManualOnly);
    assert!(!openssh_item.auto_restorable);

    let report_pre = RestoreEngine::execute(
        &journal,
        "dev-preexisting",
        TargetPlatformKind::Windows,
        1,
        &preview_pre.change_set_digest,
        &ExitRestoreMode::FullRestore,
        101,
        || {},
        &mut sys_pre,
    )
    .unwrap();
    assert!(report_pre.data_plane_closed);
    assert_eq!(
        sys_pre
            .values
            .get("res-openssh-install")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Installed"),
        "T18: pre-existing OpenSSH installation must NOT be uninstalled"
    );
    assert_eq!(
        sys_pre
            .values
            .get("res-sshd-state")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Stopped")
    );
    assert_eq!(sys_pre.values.get("res-fw-rule").cloned().flatten(), None);

    // T19: Newly installed OpenSSH with valid Absent snapshot and zero dependencies IS rolled back last on FullRestore.
    let mut sys_new = seed_windows_session_journal(&journal, "dev-newly-installed", false);
    let profile_new = journal
        .load_profile("dev-newly-installed", TargetPlatformKind::Windows, 200)
        .unwrap();
    let preview_new = RestoreEngine::build_preview(&profile_new, 2, &ExitRestoreMode::FullRestore);
    let report_new = RestoreEngine::execute(
        &journal,
        "dev-newly-installed",
        TargetPlatformKind::Windows,
        2,
        &preview_new.change_set_digest,
        &ExitRestoreMode::FullRestore,
        201,
        || {},
        &mut sys_new,
    )
    .unwrap();
    assert!(report_new
        .items
        .iter()
        .all(|i| i.final_state == ResourceState::Restored));
    assert_eq!(
        sys_new.values.get("res-openssh-install").cloned().flatten(),
        None
    );
    // F18 + T30: Inverse order verified — AI config first, firewall/sshd/network/OpenSSH next,
    // and local known_hosts trust entry strictly LAST so the SSH control channel stays intact!
    assert_eq!(
        sys_new.events,
        vec![
            "undo:res-ai-config",
            "undo:res-fw-rule",
            "undo:res-sshd-state",
            "undo:res-net-profile",
            "undo:res-openssh-install",
            "undo:res-known-hosts",
        ]
    );
}

#[test]
fn df_t20_partial_restore_acceptance_keeps_openssh_restores_sshd_public_fw_and_new_known_hosts() {
    let tmp = TempRecoveryDir::new("t20");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let mut sys = seed_windows_session_journal(&journal, "dev-t20", false);

    let mode = ExitRestoreMode::PartialRestore {
        retain_resource_ids: vec!["res-openssh-install".into()],
    };
    let profile = journal
        .load_profile("dev-t20", TargetPlatformKind::Windows, 300)
        .unwrap();
    let preview = RestoreEngine::build_preview(&profile, 3, &mode);
    assert!(preview.can_execute);
    assert!(preview.conflicts.is_empty());

    let mut cutoff_called = false;
    let report = RestoreEngine::execute(
        &journal,
        "dev-t20",
        TargetPlatformKind::Windows,
        3,
        &preview.change_set_digest,
        &mode,
        301,
        || {
            cutoff_called = true;
        },
        &mut sys,
    )
    .unwrap();
    assert!(cutoff_called);
    assert!(report.data_plane_closed);

    // Core T20 acceptance assertions:
    // - OpenSSH Server installation RETAINED
    assert_eq!(
        sys.values
            .get("res-openssh-install")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Installed")
    );
    // - sshd STOPPED
    assert_eq!(
        sys.values
            .get("res-sshd-state")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Stopped")
    );
    // - Network category RESTORED to Public
    assert_eq!(
        sys.values
            .get("res-net-profile")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Public")
    );
    // - Product-managed firewall rule REMOVED
    assert_eq!(sys.values.get("res-fw-rule").cloned().flatten(), None);
    // - Newly added known_hosts record REMOVED
    assert_eq!(sys.values.get("res-known-hosts").cloned().flatten(), None);
    // - AI config RESTORED
    assert_eq!(
        sys.values
            .get("res-ai-config")
            .cloned()
            .flatten()
            .as_deref(),
        Some("original-claude-cfg")
    );

    let find = |id: &str| {
        report
            .items
            .iter()
            .find(|i| i.resource_id == id)
            .unwrap()
            .final_state
    };
    assert_eq!(find("res-openssh-install"), ResourceState::Retained);
    assert_eq!(find("res-sshd-state"), ResourceState::Restored);
    assert_eq!(find("res-net-profile"), ResourceState::Restored);
    assert_eq!(find("res-fw-rule"), ResourceState::Restored);
    assert_eq!(find("res-known-hosts"), ResourceState::Restored);
    assert_eq!(find("res-ai-config"), ResourceState::Restored);
}

#[test]
fn df_t21_retain_mode_always_cuts_off_data_plane_and_keeps_only_static_configs() {
    let tmp = TempRecoveryDir::new("t21");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let mut sys = seed_windows_session_journal(&journal, "dev-t21", false);
    let profile = journal
        .load_profile("dev-t21", TargetPlatformKind::Windows, 400)
        .unwrap();
    let preview = RestoreEngine::build_preview(&profile, 4, &ExitRestoreMode::RetainConfiguration);
    assert!(preview.data_plane_cutoff_always);

    let cutoff_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&cutoff_hits);
    let report = RestoreEngine::execute(
        &journal,
        "dev-t21",
        TargetPlatformKind::Windows,
        4,
        &preview.change_set_digest,
        &ExitRestoreMode::RetainConfiguration,
        401,
        move || {
            hits_clone.fetch_add(1, Ordering::SeqCst);
        },
        &mut sys,
    )
    .unwrap();
    assert_eq!(cutoff_hits.load(Ordering::SeqCst), 1);
    assert!(report.data_plane_closed);
    assert!(sys.events.is_empty());
    assert!(report
        .items
        .iter()
        .all(|i| i.final_state == ResourceState::Retained));
}

#[test]
fn df_t22_and_t26_unknown_snapshot_and_manual_changes_are_never_guessed_or_overwritten() {
    let tmp = TempRecoveryDir::new("t22-t26");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let mut sys = MockSystemState::new();
    journal
        .record_intent(
            "dev-manual",
            "fp",
            "alice",
            TargetPlatformKind::Windows,
            "s1",
            1,
            "res-unknown-net",
            ManagedResourceKind::NetworkProfileCategory,
            "Ethernet",
            OriginalValue::Unknown,
            "Private",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::RestoreValue,
            None,
            Some("Check network profile manually".into()),
            500,
        )
        .unwrap();
    journal
        .record_intent(
            "dev-manual",
            "fp",
            "alice",
            TargetPlatformKind::Windows,
            "s1",
            1,
            "res-external-fw",
            ManagedResourceKind::FirewallRule,
            "ThirdParty-SSH-Rule",
            OriginalValue::Known("Enabled".into()),
            "Enabled",
            ResourceOwnership::ExternalManual,
            vec![],
            false,
            UndoAction::RemoveCreated,
            None,
            Some("Manually created outside RouteSpan".into()),
            500,
        )
        .unwrap();
    sys.values
        .insert("res-unknown-net".into(), Some("Private".into()));
    sys.values
        .insert("res-external-fw".into(), Some("Enabled".into()));

    let profile = journal
        .load_profile("dev-manual", TargetPlatformKind::Windows, 501)
        .unwrap();
    let preview = RestoreEngine::build_preview(&profile, 1, &ExitRestoreMode::FullRestore);
    let report = RestoreEngine::execute(
        &journal,
        "dev-manual",
        TargetPlatformKind::Windows,
        1,
        &preview.change_set_digest,
        &ExitRestoreMode::FullRestore,
        502,
        || {},
        &mut sys,
    )
    .unwrap();
    assert!(
        sys.events.is_empty(),
        "never auto-write unknown or external manual resources"
    );
    assert!(report
        .items
        .iter()
        .all(|i| i.final_state == ResourceState::ManualOnly));
    assert_eq!(
        sys.values
            .get("res-unknown-net")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Private")
    );
    assert_eq!(
        sys.values
            .get("res-external-fw")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Enabled")
    );
}

#[test]
fn df_t23_external_modification_and_multi_user_occupancy_trigger_conflict_without_overwriting() {
    let tmp = TempRecoveryDir::new("t23");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let mut sys = seed_windows_session_journal(&journal, "dev-t23", true);

    // Simulate external modification to AI config & another user actively using sshd!
    sys.values
        .insert("res-ai-config".into(), Some("user-hand-edited-cfg".into()));
    sys.in_use.insert("res-sshd-state".into(), true);

    let profile = journal
        .load_profile("dev-t23", TargetPlatformKind::Windows, 600)
        .unwrap();
    let preview = RestoreEngine::build_preview(&profile, 1, &ExitRestoreMode::FullRestore);
    let report = RestoreEngine::execute(
        &journal,
        "dev-t23",
        TargetPlatformKind::Windows,
        1,
        &preview.change_set_digest,
        &ExitRestoreMode::FullRestore,
        601,
        || {},
        &mut sys,
    )
    .unwrap();
    let ai_res = report
        .items
        .iter()
        .find(|i| i.resource_id == "res-ai-config")
        .unwrap();
    let sshd_res = report
        .items
        .iter()
        .find(|i| i.resource_id == "res-sshd-state")
        .unwrap();
    assert_eq!(ai_res.final_state, ResourceState::Conflict);
    assert_eq!(ai_res.reason.as_deref(), Some("externalModification"));
    assert_eq!(sshd_res.final_state, ResourceState::Conflict);
    assert_eq!(sshd_res.reason.as_deref(), Some("inUseByOtherSession"));
    assert_eq!(
        sys.values
            .get("res-ai-config")
            .cloned()
            .flatten()
            .as_deref(),
        Some("user-hand-edited-cfg")
    );
    assert_eq!(
        sys.values
            .get("res-sshd-state")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Running")
    );
}

#[test]
fn df_t24_partial_restore_blocks_illegal_dependency_combinations() {
    let tmp = TempRecoveryDir::new("t24");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let mut sys = seed_windows_session_journal(&journal, "dev-t24", false);

    // Illegal: retain sshd running while uninstalling OpenSSH Server!
    let illegal_mode = ExitRestoreMode::PartialRestore {
        retain_resource_ids: vec!["res-sshd-state".into()],
    };
    let profile = journal
        .load_profile("dev-t24", TargetPlatformKind::Windows, 700)
        .unwrap();
    let preview = RestoreEngine::build_preview(&profile, 1, &illegal_mode);
    assert!(!preview.can_execute);
    assert!(!preview.conflicts.is_empty());

    let err = RestoreEngine::execute(
        &journal,
        "dev-t24",
        TargetPlatformKind::Windows,
        1,
        &preview.change_set_digest,
        &illegal_mode,
        701,
        || {},
        &mut sys,
    )
    .unwrap_err();
    assert_eq!(err, "restoreDependencyConflict");
    assert!(sys.events.is_empty());
}

#[test]
fn df_t25_known_hosts_surgical_removal_preserves_existing_records_and_rejects_system_keys() {
    let tmp = TempRecoveryDir::new("t25");
    let kh_path = tmp.0.join("known_hosts");
    let preexisting = "192.0.2.50 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPreExistingHostKey\n198.51.100.7 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtherHost\n";
    fs::write(&kh_path, preexisting).unwrap();

    let (entry, added) = append_managed_known_host(
        &kh_path,
        "192.0.2.50",
        "ssh-ed25519",
        "AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanAddedKey",
        "routespan-managed-1",
    )
    .unwrap();
    assert!(added);

    // Surgical removal removes ONLY our exact line and leaves pre-existing same-IP line intact!
    let outcome =
        remove_managed_known_host_cas(&kh_path, &entry.canonical_line, &entry.line_checksum)
            .unwrap();
    assert_eq!(outcome, KnownHostsRemovalOutcome::Removed);
    let after = fs::read_to_string(&kh_path).unwrap();
    assert_eq!(after, preexisting);

    // Re-add, then externally tamper with our line -> CAS refuses removal with ConflictModified!
    let (entry2, _) = append_managed_known_host(
        &kh_path,
        "192.0.2.50",
        "ssh-ed25519",
        "AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanAddedKey2",
        "routespan-managed-2",
    )
    .unwrap();
    let tampered = fs::read_to_string(&kh_path).unwrap().replace(
        "AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanAddedKey2",
        "AAAAC3NzaC1lZDI1NTE5AAAAITampered",
    );
    fs::write(&kh_path, &tampered).unwrap();
    assert_eq!(
        remove_managed_known_host_cas(&kh_path, &entry2.canonical_line, &entry2.line_checksum)
            .unwrap(),
        KnownHostsRemovalOutcome::ConflictModified
    );

    // System host key files MUST NEVER be touched.
    let sys_key = tmp.0.join("ssh_host_ed25519_key.pub");
    assert_eq!(
        remove_managed_known_host_cas(&sys_key, &entry2.canonical_line, &entry2.line_checksum)
            .unwrap_err(),
        "unsafePath"
    );
}

#[test]
fn df_t27_repeated_retain_and_reconnect_preserves_earliest_original_baseline() {
    let tmp = TempRecoveryDir::new("t27");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let mut sys = seed_windows_session_journal(&journal, "dev-t27", false);

    // Session 1: Retain everything (OpenSSH was Absent, Network was Public, sshd was Stopped).
    let p1 = journal
        .load_profile("dev-t27", TargetPlatformKind::Windows, 800)
        .unwrap();
    let prev1 = RestoreEngine::build_preview(&p1, 1, &ExitRestoreMode::RetainConfiguration);
    RestoreEngine::execute(
        &journal,
        "dev-t27",
        TargetPlatformKind::Windows,
        1,
        &prev1.change_set_digest,
        &ExitRestoreMode::RetainConfiguration,
        801,
        || {},
        &mut sys,
    )
    .unwrap();

    // Session 2: Reconnect observes "Private" (the previously retained value) as current,
    // and records new intent — earliest original ("Public") MUST be preserved!
    journal
        .record_intent(
            "dev-t27",
            "SHA256:test-fp",
            "alice",
            TargetPlatformKind::Windows,
            "sess-2",
            2,
            "res-net-profile",
            ManagedResourceKind::NetworkProfileCategory,
            "Wi-Fi",
            OriginalValue::Known("Private".into()), // would clobber if T27 guard were missing!
            "Private",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::RestoreValue,
            Some("owner-approved".into()),
            None,
            810,
        )
        .unwrap();
    journal
        .mark_applied(
            "dev-t27",
            TargetPlatformKind::Windows,
            "res-net-profile",
            "Private",
            811,
        )
        .unwrap();

    // Now run FullRestore later -> network profile MUST return to original "Public"!
    let p2 = journal
        .load_profile("dev-t27", TargetPlatformKind::Windows, 812)
        .unwrap();
    let net_rec = p2
        .records
        .iter()
        .find(|r| r.resource_id == "res-net-profile")
        .unwrap();
    assert_eq!(
        net_rec.original_value,
        OriginalValue::Known("Public".into())
    );
    assert_eq!(
        net_rec.ownership,
        ResourceOwnership::RetainedFromPriorSession
    );

    let prev2 = RestoreEngine::build_preview(&p2, 2, &ExitRestoreMode::FullRestore);
    RestoreEngine::execute(
        &journal,
        "dev-t27",
        TargetPlatformKind::Windows,
        2,
        &prev2.change_set_digest,
        &ExitRestoreMode::FullRestore,
        813,
        || {},
        &mut sys,
    )
    .unwrap();
    assert_eq!(
        sys.values
            .get("res-net-profile")
            .cloned()
            .flatten()
            .as_deref(),
        Some("Public")
    );
}

#[test]
fn df_t28_t29_t30_t32_crash_reconciliation_offline_pending_unverified_and_mid_restore_revocation() {
    let tmp = TempRecoveryDir::new("t28-32");
    let journal = RecoveryJournal::open_at(tmp.journal_root());

    // T28: Crash before write (Prepared, live value still at Original) & crash after write before receipt (Prepared, live value == written).
    let mut sys = MockSystemState::new();
    journal
        .record_intent(
            "dev-crash",
            "fp",
            "alice",
            TargetPlatformKind::Windows,
            "s1",
            1,
            "res-before-write",
            ManagedResourceKind::FirewallRule,
            "RuleA",
            OriginalValue::Absent,
            "Enabled",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::RemoveCreated,
            None,
            None,
            900,
        )
        .unwrap();
    journal
        .record_intent(
            "dev-crash",
            "fp",
            "alice",
            TargetPlatformKind::Windows,
            "s1",
            1,
            "res-after-write",
            ManagedResourceKind::SshdServiceState,
            "sshd",
            OriginalValue::Known("Stopped".into()),
            "Running",
            ResourceOwnership::ManagedBySession,
            vec![],
            true,
            UndoAction::StopService,
            None,
            None,
            900,
        )
        .unwrap();
    sys.values.insert("res-before-write".into(), None); // never written before crash
    sys.values
        .insert("res-after-write".into(), Some("Running".into())); // written before crash

    let p_crash = journal
        .load_profile("dev-crash", TargetPlatformKind::Windows, 901)
        .unwrap();
    let prev_crash = RestoreEngine::build_preview(&p_crash, 1, &ExitRestoreMode::FullRestore);
    let rep_crash = RestoreEngine::execute(
        &journal,
        "dev-crash",
        TargetPlatformKind::Windows,
        1,
        &prev_crash.change_set_digest,
        &ExitRestoreMode::FullRestore,
        902,
        || {},
        &mut sys,
    )
    .unwrap();
    assert!(rep_crash
        .items
        .iter()
        .all(|i| i.final_state == ResourceState::Restored));
    assert_eq!(
        sys.events,
        vec!["undo:res-after-write"],
        "only actually written resource gets undone"
    );

    // T29: Offline / unreachable device -> data plane STILL closes, resources honestly Pending with retry!
    let mut sys_offline = seed_windows_session_journal(&journal, "dev-offline", true);
    sys_offline.reachable = false;
    let p_off = journal
        .load_profile("dev-offline", TargetPlatformKind::Windows, 910)
        .unwrap();
    let prev_off = RestoreEngine::build_preview(&p_off, 1, &ExitRestoreMode::FullRestore);
    let rep_off = RestoreEngine::execute(
        &journal,
        "dev-offline",
        TargetPlatformKind::Windows,
        1,
        &prev_off.change_set_digest,
        &ExitRestoreMode::FullRestore,
        911,
        || {},
        &mut sys_offline,
    )
    .unwrap();
    assert!(rep_off.data_plane_closed);
    assert!(rep_off.has_pending_or_conflict());
    assert!(rep_off
        .items
        .iter()
        .filter(|i| i.resource_id != "res-openssh-install")
        .all(|i| i.final_state == ResourceState::Pending));

    // Retry once target comes back online -> cleanly completes!
    sys_offline.reachable = true;
    let p_retry = journal
        .load_profile("dev-offline", TargetPlatformKind::Windows, 912)
        .unwrap();
    let prev_retry = RestoreEngine::build_preview(&p_retry, 2, &ExitRestoreMode::FullRestore);
    let rep_retry = RestoreEngine::execute(
        &journal,
        "dev-offline",
        TargetPlatformKind::Windows,
        2,
        &prev_retry.change_set_digest,
        &ExitRestoreMode::FullRestore,
        913,
        || {},
        &mut sys_offline,
    )
    .unwrap();
    assert!(!rep_retry.has_pending_or_conflict());

    // T30 unverified receipt + T32 mid-restore authorization revocation stop!
    let mut sys_revoke = seed_windows_session_journal(&journal, "dev-revoke", false);
    sys_revoke.unverified_ids.insert(
        "res-known-hosts".into(),
        "Verify known_hosts manually".into(),
    );
    sys_revoke.revoke_after_undo_of = Some("res-ai-config".into());
    let p_rev = journal
        .load_profile("dev-revoke", TargetPlatformKind::Windows, 920)
        .unwrap();
    let prev_rev = RestoreEngine::build_preview(&p_rev, 1, &ExitRestoreMode::FullRestore);
    let rep_rev = RestoreEngine::execute(
        &journal,
        "dev-revoke",
        TargetPlatformKind::Windows,
        1,
        &prev_rev.change_set_digest,
        &ExitRestoreMode::FullRestore,
        921,
        || {},
        &mut sys_revoke,
    )
    .unwrap();
    assert!(rep_rev.halted_by_revocation);
    assert_eq!(
        sys_revoke.events,
        vec!["undo:res-ai-config"],
        "T32: once authorization is revoked mid-restore, ZERO subsequent resources may be mutated"
    );
    assert!(rep_rev
        .items
        .iter()
        .filter(|i| i.resource_id != "res-ai-config")
        .all(|i| i.final_state == ResourceState::Pending));
}

#[test]
fn df_t31_and_t35_stale_digest_concurrent_guard_and_secret_redaction() {
    let tmp = TempRecoveryDir::new("t31-t35");
    let journal = RecoveryJournal::open_at(tmp.journal_root());

    // T35: Journal rejects any secret-like content (private keys, tokens, passwords).
    for secret in [
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "x-proxyenv-session: abc123",
        "Authorization: Bearer sk-secret",
        "password=my-secret",
    ] {
        assert!(contains_secret_material(secret));
        let err = journal
            .record_intent(
                "dev-secret",
                "fp",
                "alice",
                TargetPlatformKind::Windows,
                "s1",
                1,
                "res-bad",
                ManagedResourceKind::AiToolConfig,
                "cfg",
                OriginalValue::Absent,
                secret,
                ResourceOwnership::ManagedBySession,
                vec![],
                true,
                UndoAction::RestoreValue,
                None,
                None,
                1000,
            )
            .unwrap_err();
        assert_eq!(err, "unsafePath");
    }

    // T31: Concurrent exit attempts racing on the same preview digest — only the single-flight winner executes; stale digest fails closed!
    let _sys = seed_windows_session_journal(&journal, "dev-race", false);
    let profile = journal
        .load_profile("dev-race", TargetPlatformKind::Windows, 1010)
        .unwrap();
    let digest = compute_change_set_digest("dev-race", &profile.records);
    let gate = Arc::new(Mutex::new(false));
    let barrier = Arc::new(Barrier::new(2));
    let successes = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..2 {
        let j = journal.clone();
        let d = digest.clone();
        let g = Arc::clone(&gate);
        let b = Arc::clone(&barrier);
        let ok = Arc::clone(&successes);
        let err = Arc::clone(&rejected);
        handles.push(thread::spawn(move || {
            let mut local_sys = MockSystemState::new();
            local_sys
                .values
                .insert("res-openssh-install".into(), Some("Installed".into()));
            local_sys
                .values
                .insert("res-sshd-state".into(), Some("Running".into()));
            local_sys.values.insert(
                "res-fw-rule".into(),
                Some("Enabled:Public:TCP:22:192.0.2.42".into()),
            );
            local_sys
                .values
                .insert("res-net-profile".into(), Some("Private".into()));
            local_sys.values.insert(
                "res-known-hosts".into(),
                Some(
                    "192.0.2.50 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest routespan-managed-1"
                        .into(),
                ),
            );
            local_sys
                .values
                .insert("res-ai-config".into(), Some("bridged-claude-cfg".into()));
            b.wait();
            // Serialize under single-flight lock (mirroring Store single-flight guard).
            let mut in_flight = g.lock().unwrap();
            if *in_flight {
                err.fetch_add(1, Ordering::SeqCst);
                return;
            }
            *in_flight = true;
            let res = RestoreEngine::execute(
                &j,
                "dev-race",
                TargetPlatformKind::Windows,
                1,
                &d,
                &ExitRestoreMode::FullRestore,
                1011,
                || {},
                &mut local_sys,
            );
            *in_flight = false;
            drop(in_flight);
            if res.is_ok() {
                ok.fetch_add(1, Ordering::SeqCst);
            } else {
                err.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(successes.load(Ordering::SeqCst), 1);
    assert_eq!(rejected.load(Ordering::SeqCst), 1);

    // D-F19: macOS reserved contract fails closed cleanly.
    let mut sys_mac = MockSystemState::new();
    let mac_err = RestoreEngine::execute(
        &journal,
        "dev-mac",
        TargetPlatformKind::MacOsReserved,
        1,
        "any",
        &ExitRestoreMode::FullRestore,
        1020,
        || {},
        &mut sys_mac,
    )
    .unwrap_err();
    assert_eq!(mac_err, "platformReserved");
    let _ = AtomicBool::new(false);
}

#[test]
fn dfa_f01_to_f10_real_write_identity_diff_plan_cas_and_fallible_cutoff() {
    use super::{
        model::{
            CompareState, DiffValue, ExecutionOutcome, ObservationStatus, ReadReason, RecoveryRisk,
            StartupDisplayType,
        },
        LiveRecoveryAdapter,
    };

    let tmp = TempRecoveryDir::new("dfa-closure");
    let journal = RecoveryJournal::open_at(tmp.journal_root());

    // F01 + F08: Real transactional write path (`install_managed_authorized_key_transactional`)
    // executes record_intent -> append -> readback -> mark_applied and never leaks raw key in DTO.
    #[cfg(windows)]
    {
        let auth_keys = tmp.0.join("authorized_keys");
        let existing_key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExistingUserKey0000000001 owner@host\n";
        fs::write(&auth_keys, existing_key).unwrap();
        let (written, checksum, added) = crate::features::remote_bridge::target_os::windows_bridge::handshake::install_managed_authorized_key_transactional(
            &journal,
            "dev-dfa",
            "SHA256:host-alpha",
            "alice",
            "sess-1",
            1,
            &auth_keys,
            false,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanManagedKey0000002",
            "routespan-managed-dfa1",
            2000,
        )
        .expect("transactional authorized_keys install");
        assert!(added);
        let profile = journal
            .load_profile("dev-dfa", TargetPlatformKind::Windows, 2001)
            .unwrap();
        let summary = profile.to_summary();
        let summary_json = serde_json::to_string(&summary).unwrap();
        assert!(!summary_json.contains("AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanManagedKey0000002"));
        assert!(!summary_json.contains("records"));
        assert_eq!(summary.active_count, 1);

        // Revoke transactionally marks Restored and preserves pre-existing owner key!
        assert!(crate::features::remote_bridge::target_os::windows_bridge::handshake::revoke_managed_authorized_key_transactional(
            &journal,
            "dev-dfa",
            "alice",
            &auth_keys,
            &written,
            &checksum,
            2002,
        )
        .unwrap());
        assert_eq!(fs::read_to_string(&auth_keys).unwrap(), existing_key);
    }

    // F03 + F04: Earliest baseline preserved across retained sessions with distinct session_before;
    // changing host key or account on reused IP NEVER inherits prior baseline!
    journal
        .record_intent(
            "dev-reuse",
            "SHA256:host-A",
            "alice",
            TargetPlatformKind::Windows,
            "s1",
            1,
            "res-sshd-startup",
            ManagedResourceKind::SshdStartupType,
            "sshd:StartupType",
            OriginalValue::Known("Manual".into()),
            "Automatic",
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RestoreValue,
            Some("sshd".into()),
            None,
            2100,
        )
        .unwrap();
    journal
        .mark_applied(
            "dev-reuse",
            TargetPlatformKind::Windows,
            "res-sshd-startup",
            "Automatic",
            2101,
        )
        .unwrap();
    // Same host/account reconnect after retain -> earliest baseline stays "Manual", session_before = "Automatic".
    let same_id_rec = journal
        .record_intent(
            "dev-reuse",
            "SHA256:host-A",
            "alice",
            TargetPlatformKind::Windows,
            "s2",
            2,
            "res-sshd-startup",
            ManagedResourceKind::SshdStartupType,
            "sshd:StartupType",
            OriginalValue::Known("Automatic".into()),
            "Automatic",
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RestoreValue,
            Some("sshd".into()),
            None,
            2102,
        )
        .unwrap();
    assert_eq!(
        same_id_rec.original_value,
        OriginalValue::Known("Manual".into())
    );
    assert_eq!(
        same_id_rec.session_before_value,
        Some(OriginalValue::Known("Automatic".into()))
    );

    // Different host key on same device_id/IP -> MUST NOT inherit "Manual" baseline!
    let diff_host_rec = journal
        .record_intent(
            "dev-reuse",
            "SHA256:host-DIFFERENT",
            "alice",
            TargetPlatformKind::Windows,
            "s3",
            3,
            "res-sshd-startup",
            ManagedResourceKind::SshdStartupType,
            "sshd:StartupType",
            OriginalValue::Known("Disabled".into()),
            "Automatic",
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RestoreValue,
            Some("sshd".into()),
            None,
            2103,
        )
        .unwrap();
    assert_eq!(
        diff_host_rec.original_value,
        OriginalValue::Known("Disabled".into())
    );
    assert_eq!(diff_host_rec.session_before_value, None);

    // F06 + F09: Live preview detects 3-way external conflict (Manual / Automatic / Disabled)
    // and produces non-empty plan_id + digest + conditional risks.
    let mut sys = MockSystemState::new();
    sys.values
        .insert("res-sshd-startup".into(), Some("Disabled".into()));
    let mut profile = journal
        .load_profile("dev-reuse", TargetPlatformKind::Windows, 2104)
        .unwrap();
    // Restore original=Manual, written=Automatic to test classic 3-way conflict (Manual/Automatic/Disabled).
    profile.records[0].original_value = OriginalValue::Known("Manual".into());
    profile.records[0].written_value = "Automatic".into();
    profile.records[0].state = ResourceState::Applied;
    journal
        .save_profile_cas(profile.revision, &profile)
        .unwrap();
    // Stale revision CAS MUST fail!
    assert_eq!(
        journal.save_profile_cas(0, &profile).unwrap_err(),
        "configConflict"
    );

    let (preview, _obs) = RestoreEngine::build_live_preview(
        &profile,
        3,
        &ExitRestoreMode::FullRestore,
        true,
        2105,
        &mut sys,
    );
    assert!(!preview.plan_id.is_empty());
    assert!(!preview.change_set_digest.is_empty());
    let item = &preview.items[0];
    assert_eq!(item.compare_state, CompareState::ExternalConflict);
    assert!(!item.auto_restorable);
    assert_eq!(item.selected_action, PreviewItemAction::ManualOnly);
    assert_eq!(
        item.original,
        DiffValue::StartupType {
            state: StartupDisplayType::Manual
        }
    );
    assert_eq!(
        item.written,
        DiffValue::StartupType {
            state: StartupDisplayType::Automatic
        }
    );
    assert_eq!(
        item.current,
        DiffValue::StartupType {
            state: StartupDisplayType::Disabled
        }
    );
    // Conflict item is NOT scheduled for restore, so remote access risk is NOT falsely raised.
    assert!(!preview.risks.contains(&RecoveryRisk::MayInterruptSsh));

    // F07: LiveRecoveryAdapter NEVER spoofs written_value as current_value when unverified!
    let mut live_adapter = LiveRecoveryAdapter::new(None, false, 2106);
    let obs_offline = live_adapter.inspect(&profile.records[0]);
    assert_eq!(obs_offline.observation_status, ObservationStatus::Offline);
    assert_eq!(obs_offline.read_reason, Some(ReadReason::Offline));
    assert!(obs_offline.current_value.is_none());
    assert!(!obs_offline.matches_original(&OriginalValue::Absent));

    // F19: Fallible cutoff error reports honest `data_plane_closed = false, cleanup_incomplete = true`
    // and skips target mutations.
    sys.values
        .insert("res-sshd-startup".into(), Some("Automatic".into()));
    let record_digest = compute_change_set_digest("dev-reuse", &profile.records);
    let report = RestoreEngine::execute_fallible(
        &journal,
        "dev-reuse",
        TargetPlatformKind::Windows,
        3,
        Some(preview.plan_id),
        &record_digest,
        Some(&record_digest),
        &ExitRestoreMode::FullRestore,
        2107,
        || Err("relayCleanupFailed".into()),
        &mut sys,
    )
    .expect("fallible cutoff returns honest incomplete report");
    assert!(!report.data_plane_closed);
    assert!(report.cleanup_incomplete);
    assert!(
        sys.events.is_empty(),
        "must not mutate target when cutoff failed"
    );
    assert_eq!(report.items[0].outcome, ExecutionOutcome::Pending);
    assert_eq!(report.items[0].reason.as_deref(), Some("cleanupIncomplete"));
}

#[test]
fn dfb_f13_f14_f18_f20_live_adapter_known_hosts_authorized_keys_and_no_spoofed_privilege() {
    use super::{
        model::{ExecutionOutcome, ObservationStatus, ReadReason},
        LiveRecoveryAdapter,
    };

    let tmp = TempRecoveryDir::new("dfb-live-adapter");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let kh_path = tmp.0.join("known_hosts");
    let ak_path = tmp.0.join("authorized_keys");

    let orig_kh = "192.0.2.10 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOriginalHost0001\n";
    fs::write(&kh_path, orig_kh).unwrap();
    let (kh_entry, _kh_added) = append_managed_known_host(
        &kh_path,
        "192.0.2.99",
        "ssh-ed25519",
        "AAAAC3NzaC1lZDI1NTE5AAAAIManagedHost0002",
        "routespan-dfb",
    )
    .unwrap();
    let added_kh = kh_entry.canonical_line.as_str();

    let orig_ak = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExistingOwner0001 owner@pc\n";
    fs::write(&ak_path, orig_ak).unwrap();
    #[cfg(windows)]
    let (written_ak, _ak_sum, _added) = crate::features::remote_bridge::target_os::windows_bridge::handshake::install_managed_authorized_key_transactional(
        &journal,
        "dev-dfb",
        "SHA256:host-dfb",
        "alice",
        "sess-dfb",
        1,
        &ak_path,
        false,
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanKey000002",
        "routespan-managed-dfb",
        3000,
    )
    .unwrap();
    #[cfg(not(windows))]
    let written_ak = String::new();

    journal
        .record_intent(
            "dev-dfb",
            "SHA256:host-dfb",
            "alice",
            TargetPlatformKind::Windows,
            "sess-dfb",
            1,
            "res-kh-live",
            ManagedResourceKind::KnownHostsEntry,
            "known_hosts:live",
            OriginalValue::Absent,
            added_kh,
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RemoveLine,
            None,
            None,
            3001,
        )
        .unwrap();
    journal
        .mark_applied(
            "dev-dfb",
            TargetPlatformKind::Windows,
            "res-kh-live",
            added_kh,
            3002,
        )
        .unwrap();
    journal
        .record_intent(
            "dev-dfb",
            "SHA256:host-dfb",
            "alice",
            TargetPlatformKind::Windows,
            "sess-dfb",
            1,
            "res-fw-elevated",
            ManagedResourceKind::FirewallRule,
            "RouteSpan-OpenSSH-In-Public-22",
            OriginalValue::Absent,
            "Present;Profile=Public;Port=22",
            ResourceOwnership::ManagedBySession,
            Vec::new(),
            true,
            UndoAction::RemoveCreated,
            Some("firewall".into()),
            Some("Remove-NetFirewallRule -Name RouteSpan-OpenSSH-In-Public-22".into()),
            3003,
        )
        .unwrap();
    journal
        .mark_applied(
            "dev-dfb",
            TargetPlatformKind::Windows,
            "res-fw-elevated",
            "Present;Profile=Public;Port=22",
            3004,
        )
        .unwrap();

    let mut adapter = LiveRecoveryAdapter::new(Some(kh_path.clone()), true, 3005)
        .with_authorized_keys_path(ak_path.clone());
    let profile = journal
        .load_profile("dev-dfb", TargetPlatformKind::Windows, 3005)
        .unwrap();
    let (preview, _) = RestoreEngine::build_live_preview(
        &profile,
        1,
        &ExitRestoreMode::FullRestore,
        true,
        3005,
        &mut adapter,
    );

    // F20: Privileged firewall rule without elevated dispatcher honestly reports PermissionDenied (NOT spoofed)!
    let fw_item = preview
        .items
        .iter()
        .find(|i| i.resource_id == "res-fw-elevated")
        .unwrap();
    assert_eq!(
        fw_item.observation_status,
        ObservationStatus::PermissionDenied
    );
    assert_eq!(
        fw_item.current,
        super::model::DiffValue::Unknown {
            reason: ReadReason::PermissionDenied
        }
    );

    // Execute with real LiveRecoveryAdapter: known_hosts & authorized_keys genuinely undo + readback verify,
    // while unprivileged firewall honestly stays ManualRequired without lying!
    let rec_digest = compute_change_set_digest("dev-dfb", &profile.records);
    let report = RestoreEngine::execute_fallible(
        &journal,
        "dev-dfb",
        TargetPlatformKind::Windows,
        1,
        Some(preview.plan_id),
        &rec_digest,
        Some(&rec_digest),
        &ExitRestoreMode::FullRestore,
        3006,
        || Ok(()),
        &mut adapter,
    )
    .unwrap();

    let kh_res = report
        .items
        .iter()
        .find(|i| i.resource_id == "res-kh-live")
        .unwrap();
    assert_eq!(kh_res.outcome, ExecutionOutcome::VerifiedRestored);
    assert!(kh_res.verified);
    assert_eq!(fs::read_to_string(&kh_path).unwrap(), orig_kh);

    #[cfg(windows)]
    {
        let ak_res = report
            .items
            .iter()
            .find(|i| i.kind == ManagedResourceKind::DedicatedAuthorizedKey)
            .unwrap();
        assert_eq!(ak_res.outcome, ExecutionOutcome::VerifiedRestored);
        assert!(ak_res.verified);
        assert!(!fs::read_to_string(&ak_path).unwrap().contains(&written_ak));
        assert_eq!(fs::read_to_string(&ak_path).unwrap(), orig_ak);
    }

    let fw_res = report
        .items
        .iter()
        .find(|i| i.resource_id == "res-fw-elevated")
        .unwrap();
    assert_eq!(fw_res.outcome, ExecutionOutcome::ManualRequired);
    assert!(!fw_res.verified);
}

#[test]
fn dfc_f21_f22_f23_f25_f26_oneshot_finalize_tamper_replay_delivery_and_conditional_risks() {
    use super::{
        model::{ExecutionOutcome, FirewallDisplayProfile, RecoveryRisk},
        target_finalize::{
            finalize_item_from_record, FinalizeAcceptanceReceipt, FinalizeDeliveryOutcome,
            FinalizeItemReceipt, FinalizeReceiptStatus, OneShotFinalizeDispatcher,
            OneShotFinalizeItem, OneShotFinalizePlan, TargetFinalizeAction, TargetFinalizeGate,
        },
        LiveRecoveryAdapter,
    };

    let tmp = TempRecoveryDir::new("dfc-oneshot");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let now = 4000u64;

    // Seed F25 partial restore resources: OpenSSH install (kept), sshd, firewall, network profile!
    for (id, kind, scope, orig, written, undo, guid) in [
        (
            "res-openssh",
            ManagedResourceKind::OpenSshServerInstall,
            "OpenSSH.Server~~~~0.0.1.0",
            OriginalValue::Absent,
            "Installed",
            UndoAction::UninstallPackage,
            None,
        ),
        (
            "res-fw",
            ManagedResourceKind::FirewallRule,
            "RouteSpan-OpenSSH-In-Public-22-192-0-2-42",
            OriginalValue::Absent,
            "Present;Profile=Public;Port=22",
            UndoAction::RemoveCreated,
            None,
        ),
        (
            "res-sshd",
            ManagedResourceKind::SshdServiceState,
            "sshd",
            OriginalValue::Known("Stopped".into()),
            "Running",
            UndoAction::StopService,
            None,
        ),
        (
            "res-net",
            ManagedResourceKind::NetworkProfileCategory,
            "{8A2B1C3D-1111-2222-3333-444455556666}",
            OriginalValue::Known("Public".into()),
            "Private",
            UndoAction::RestoreValue,
            Some("Set-NetConnectionProfile -NetworkCategory Public".to_owned()),
        ),
    ] {
        journal
            .record_intent(
                "dev-dfc",
                "SHA256:host-dfc",
                "alice",
                TargetPlatformKind::Windows,
                "sess-dfc",
                1,
                id,
                kind,
                scope,
                orig,
                written,
                ResourceOwnership::ManagedBySession,
                Vec::new(),
                true,
                undo,
                Some("windows".into()),
                guid,
                now,
            )
            .unwrap();
        journal
            .mark_applied("dev-dfc", TargetPlatformKind::Windows, id, written, now + 1)
            .unwrap();
    }

    let profile = journal
        .load_profile("dev-dfc", TargetPlatformKind::Windows, now + 2)
        .unwrap();

    // F21: Reject unsafe non-RouteSpan firewall rule names / shell injection!
    assert_eq!(
        TargetFinalizeAction::RemoveManagedFirewallRule {
            rule_name: "OpenSSH-Server-In-TCP; rm -rf /".into(),
            port: 22,
            profile: FirewallDisplayProfile::Public,
        }
        .validate()
        .unwrap_err(),
        "invalidRequest"
    );

    let items: Vec<OneShotFinalizeItem> = profile
        .records
        .iter()
        .filter(|r| r.resource_id != "res-openssh")
        .map(|r| finalize_item_from_record(r).unwrap())
        .collect();
    let plan = OneShotFinalizePlan::build(
        "plan-dfc-1".into(),
        "dev-dfc".into(),
        "SHA256:host-dfc".into(),
        "alice".into(),
        now,
        120,
        items,
    )
    .expect("build valid one-shot plan");
    // Strict inverse order: firewall (50) -> sshd (60) -> network profile (80).
    assert_eq!(
        plan.items
            .iter()
            .map(|i| i.resource_id.as_str())
            .collect::<Vec<_>>(),
        vec!["res-fw", "res-sshd", "res-net"]
    );

    let mut gate =
        TargetFinalizeGate::new("dev-dfc".into(), "SHA256:host-dfc".into(), "alice".into());

    // F21: Tampered plan rejected!
    let mut tampered = plan.clone();
    tampered.items[0].resource_id = "res-tampered".into();
    assert_eq!(
        gate.validate_and_consume(&tampered, now + 10).unwrap_err(),
        "finalizePlanTampered"
    );
    // F21: Expired plan rejected!
    assert_eq!(
        gate.validate_and_consume(&plan, now + 999).unwrap_err(),
        "finalizePlanExpired"
    );
    // F21: Identity mismatch rejected!
    let mut wrong_gate =
        TargetFinalizeGate::new("dev-dfc".into(), "SHA256:host-WRONG".into(), "alice".into());
    assert_eq!(
        wrong_gate
            .validate_and_consume(&plan, now + 10)
            .unwrap_err(),
        "finalizeIdentityMismatch"
    );
    // F21: Valid plan accepted ONCE, then replay strictly rejected!
    gate.validate_and_consume(&plan, now + 10).unwrap();
    assert_eq!(
        gate.validate_and_consume(&plan, now + 11).unwrap_err(),
        "finalizePlanReplayed"
    );

    // F22 + F23 + F25: Separate VerifiedRestored (fw), DispatchedUnverified (sshd), DeliveryUnknown (net),
    // while OpenSSH install stays Retained!
    let mut obs = HashMap::new();
    for rec in &profile.records {
        obs.insert(
            rec.resource_id.clone(),
            ObservedResource::live(true, true, false, Some(rec.written_value.clone()), now + 10),
        );
    }
    let dispatcher =
        OneShotFinalizeDispatcher::new(obs, |rec, ts| match rec.resource_id.as_str() {
            "res-fw" => {
                let mut receipt = FinalizeAcceptanceReceipt {
                    plan_id: "plan-dfc-1".into(),
                    nonce: "n1".into(),
                    task_id: "task-fw".into(),
                    accepted_at: ts,
                    status: FinalizeReceiptStatus::CompletedVerified,
                    item_outcomes: vec![FinalizeItemReceipt {
                        resource_id: "res-fw".into(),
                        verified: true,
                        verified_after: None,
                        reason: None,
                    }],
                    receipt_digest: String::new(),
                    signer_public_key_hex: None,
                    signature_hex: None,
                };
                receipt.receipt_digest = receipt.compute_digest().unwrap();
                FinalizeDeliveryOutcome::Completed(receipt)
            }
            "res-sshd" => {
                let mut receipt = FinalizeAcceptanceReceipt {
                    plan_id: "plan-dfc-1".into(),
                    nonce: "n2".into(),
                    task_id: "task-sshd-local".into(),
                    accepted_at: ts,
                    status: FinalizeReceiptStatus::AcceptedPendingExecution,
                    item_outcomes: Vec::new(),
                    receipt_digest: String::new(),
                    signer_public_key_hex: None,
                    signature_hex: None,
                };
                receipt.receipt_digest = receipt.compute_digest().unwrap();
                FinalizeDeliveryOutcome::AcceptedPending(receipt)
            }
            _ => FinalizeDeliveryOutcome::DeliveryUnknown {
                reason: "tcpLinkDroppedBeforeAck".into(),
            },
        });

    let mut adapter =
        LiveRecoveryAdapter::new(None, true, now + 10).with_target_dispatcher(Box::new(dispatcher));
    let mode = ExitRestoreMode::PartialRestore {
        retain_resource_ids: vec!["res-openssh".into()],
    };
    let (preview, _) =
        RestoreEngine::build_live_preview(&profile, 1, &mode, true, now + 10, &mut adapter);
    // F26: Selecting sshd/firewall/network for restore raises BOTH remote-access risks;
    // RetainConfiguration raises ZERO remote-access risks!
    assert!(preview.risks.contains(&RecoveryRisk::MayInterruptSsh));
    assert!(preview
        .risks
        .contains(&RecoveryRisk::MayInterruptRemoteDesktop));
    let (retain_preview, _) = RestoreEngine::build_live_preview(
        &profile,
        1,
        &ExitRestoreMode::RetainConfiguration,
        true,
        now + 10,
        &mut adapter,
    );
    assert!(!retain_preview
        .risks
        .contains(&RecoveryRisk::MayInterruptSsh));
    assert!(!retain_preview
        .risks
        .contains(&RecoveryRisk::MayInterruptRemoteDesktop));

    let rec_digest = compute_change_set_digest("dev-dfc", &profile.records);
    let report = RestoreEngine::execute_fallible(
        &journal,
        "dev-dfc",
        TargetPlatformKind::Windows,
        1,
        Some(preview.plan_id),
        &rec_digest,
        Some(&rec_digest),
        &mode,
        now + 11,
        || Ok(()),
        &mut adapter,
    )
    .unwrap();
    assert_eq!(report.retained_count, 1);
    assert_eq!(report.verified_count, 1);
    assert_eq!(report.dispatched_unverified_count, 1);
    assert_eq!(report.delivery_unknown_count, 1);
    assert_eq!(
        report
            .items
            .iter()
            .find(|i| i.resource_id == "res-openssh")
            .unwrap()
            .outcome,
        ExecutionOutcome::Retained
    );
    assert_eq!(
        report
            .items
            .iter()
            .find(|i| i.resource_id == "res-fw")
            .unwrap()
            .outcome,
        ExecutionOutcome::VerifiedRestored
    );
    assert_eq!(
        report
            .items
            .iter()
            .find(|i| i.resource_id == "res-sshd")
            .unwrap()
            .outcome,
        ExecutionOutcome::DispatchedUnverified
    );
    assert_eq!(
        report
            .items
            .iter()
            .find(|i| i.resource_id == "res-net")
            .unwrap()
            .outcome,
        ExecutionOutcome::DeliveryUnknown
    );
}

#[test]
fn final_09_to_14_cross_platform_boundaries_unknown_verification_injection_and_macos_reserved() {
    use super::{
        model::{
            CompareState, DeviceRecoveryProfile, DiffValue, ExecutionOutcome, ObservationStatus,
            PreviewExecutableStatus, ReadReason, RecoveryRisk,
        },
        platform_policy::{
            default_retain_kinds_for_platform, descriptor_for_platform,
            is_kind_applicable_for_execution, is_windows_system_only_kind,
        },
        LiveRecoveryAdapter, RecoveryTargetContext,
    };

    let tmp = TempRecoveryDir::new("final-09-14");
    let journal = RecoveryJournal::open_at(tmp.journal_root());
    let now = 5000u64;

    // 1. Target-platform descriptor & default-retain separation (independent of host OS!).
    let win_desc = descriptor_for_platform(TargetPlatformKind::Windows);
    let linux_desc = descriptor_for_platform(TargetPlatformKind::Linux);
    let mac_desc = descriptor_for_platform(TargetPlatformKind::MacOsReserved);
    let unk_desc = descriptor_for_platform(TargetPlatformKind::Unknown);
    assert!(win_desc.auto_execution_supported);
    assert!(linux_desc.auto_execution_supported);
    assert!(!mac_desc.auto_execution_supported);
    assert!(!unk_desc.auto_execution_supported);
    assert_eq!(win_desc.firewall_mechanism, Some("NetFirewallRule"));
    assert_eq!(
        linux_desc.firewall_mechanism,
        Some("ufw/firewalld/nftables")
    );
    assert_eq!(
        default_retain_kinds_for_platform(TargetPlatformKind::Windows),
        vec![
            ManagedResourceKind::OpenSshServerInstall,
            ManagedResourceKind::HelperStaticFiles,
        ]
    );
    assert_eq!(
        default_retain_kinds_for_platform(TargetPlatformKind::Linux),
        vec![
            ManagedResourceKind::ProjectedSkill,
            ManagedResourceKind::HelperStaticFiles,
        ]
    );
    assert!(default_retain_kinds_for_platform(TargetPlatformKind::MacOsReserved).is_empty());

    // Windows system-only resources are strictly inapplicable on Linux, macOS, and Unknown.
    for win_only in [
        ManagedResourceKind::OpenSshServerInstall,
        ManagedResourceKind::SshdServiceState,
        ManagedResourceKind::SshdStartupType,
        ManagedResourceKind::FirewallRule,
        ManagedResourceKind::NetworkProfileCategory,
    ] {
        assert!(is_windows_system_only_kind(win_only));
        assert!(is_kind_applicable_for_execution(
            TargetPlatformKind::Windows,
            win_only
        ));
        assert!(!is_kind_applicable_for_execution(
            TargetPlatformKind::Linux,
            win_only
        ));
        assert!(!is_kind_applicable_for_execution(
            TargetPlatformKind::MacOsReserved,
            win_only
        ));
        assert!(!is_kind_applicable_for_execution(
            TargetPlatformKind::Unknown,
            win_only
        ));
    }

    // 2. Registration gate rejects Windows system resources on Linux & any resource on macOS!
    assert_eq!(
        journal
            .record_intent(
                "dev-linux-01",
                "SHA256:linux-fp",
                "dev",
                TargetPlatformKind::Linux,
                "sess-l1",
                1,
                "res-bad-fw",
                ManagedResourceKind::FirewallRule,
                "RouteSpan-OpenSSH-In-Public-22",
                OriginalValue::Absent,
                "Present;Profile=Public;Port=22",
                ResourceOwnership::ManagedBySession,
                Vec::new(),
                true,
                UndoAction::RemoveCreated,
                None,
                None,
                now,
            )
            .unwrap_err(),
        "resourcePlatformMismatch"
    );
    assert_eq!(
        journal
            .record_intent(
                "dev-mac-01",
                "SHA256:mac-fp",
                "dev",
                TargetPlatformKind::MacOsReserved,
                "sess-m1",
                1,
                "res-mac-ai",
                ManagedResourceKind::AiToolConfig,
                "claude:~/.claude/settings.json",
                OriginalValue::Known("original:abc".into()),
                "managedRoute:def",
                ResourceOwnership::ManagedBySession,
                Vec::new(),
                true,
                UndoAction::RestoreValue,
                Some("claude".into()),
                None,
                now,
            )
            .unwrap_err(),
        "platformReserved"
    );

    // 3. Valid Linux profile with Claude, Codex, Skill, DedicatedAuthorizedKey.
    for (id, kind, scope, orig, written, undo, approved) in [
        (
            "ai-config:claude",
            ManagedResourceKind::AiToolConfig,
            "claude:~/.claude/settings.json",
            OriginalValue::Known("original:c0".into()),
            "managedRoute:c1",
            UndoAction::RestoreValue,
            Some("claude".to_owned()),
        ),
        (
            "ai-config:codex",
            ManagedResourceKind::AiToolConfig,
            "codex:~/.codex/config.toml",
            OriginalValue::Known("original:x0".into()),
            "managedRoute:x1",
            UndoAction::RestoreValue,
            Some("codex".to_owned()),
        ),
        (
            "skill:review-helper",
            ManagedResourceKind::ProjectedSkill,
            "claude:review-helper",
            OriginalValue::Absent,
            "projected:3:h1",
            UndoAction::RemoveCreated,
            Some("claude".to_owned()),
        ),
        (
            "auth-key:linux",
            ManagedResourceKind::DedicatedAuthorizedKey,
            "~/.ssh/authorized_keys:ab12",
            OriginalValue::Absent,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestLinuxKey01 routespan-managed",
            UndoAction::RemoveLine,
            None,
        ),
    ] {
        journal
            .record_intent(
                "dev-linux-01",
                "SHA256:linux-fp",
                "dev",
                TargetPlatformKind::Linux,
                "sess-l1",
                1,
                id,
                kind,
                scope,
                orig,
                written,
                ResourceOwnership::ManagedBySession,
                Vec::new(),
                true,
                undo,
                approved,
                None,
                now,
            )
            .unwrap();
        journal
            .mark_applied(
                "dev-linux-01",
                TargetPlatformKind::Linux,
                id,
                written,
                now + 1,
            )
            .unwrap();
    }

    // Historical profile platform mismatch fails closed (e.g., Windows caller opening Linux profile)!
    assert_eq!(
        journal
            .load_profile("dev-linux-01", TargetPlatformKind::Windows, now + 2)
            .unwrap_err(),
        "platformMismatch"
    );
    assert_eq!(
        journal
            .save_preference(
                "dev-linux-01",
                TargetPlatformKind::Linux,
                super::model::ExitRestoreModeKind::PartialRestore,
                vec![ManagedResourceKind::OpenSshServerInstall],
                now + 2,
            )
            .unwrap_err(),
        "resourcePlatformMismatch"
    );

    // 4. Requirement 5: Unknown/ReadFailed observation MUST show NeedsReadVerification
    //    (NEVER WillRestore!) and execution MUST re-read & refuse to overwrite when still unreadable!
    struct MixedObservationAdapter {
        claude_live: Option<String>,
        claude_unreadable: bool,
        codex_conflict: bool,
        undone: Vec<String>,
    }
    impl ResourceAdapter for MixedObservationAdapter {
        fn inspect(&mut self, record: &ManagedResourceRecord) -> ObservedResource {
            match record.resource_id.as_str() {
                "ai-config:claude" if self.claude_unreadable => ObservedResource::unverified(
                    true,
                    true,
                    true,
                    ObservationStatus::ReadFailed,
                    ReadReason::ReadFailed,
                    5010,
                ),
                "ai-config:claude" => {
                    ObservedResource::live(true, true, false, self.claude_live.clone(), 5010)
                }
                "ai-config:codex" if self.codex_conflict => {
                    ObservedResource::live(true, true, false, Some("externalModified".into()), 5010)
                }
                _ => ObservedResource::live(
                    true,
                    true,
                    false,
                    Some(record.written_value.clone()),
                    5010,
                ),
            }
        }
        fn apply_undo(&mut self, record: &ManagedResourceRecord) -> UndoReceipt {
            self.undone.push(record.resource_id.clone());
            UndoReceipt::Verified
        }
    }

    let linux_profile = journal
        .load_profile("dev-linux-01", TargetPlatformKind::Linux, now + 3)
        .unwrap();
    assert_eq!(
        linux_profile.default_retain_kinds,
        vec![
            ManagedResourceKind::ProjectedSkill,
            ManagedResourceKind::HelperStaticFiles,
        ]
    );

    let mut mixed = MixedObservationAdapter {
        claude_live: None,
        claude_unreadable: true,
        codex_conflict: true,
        undone: Vec::new(),
    };
    let partial_mode = ExitRestoreMode::PartialRestore {
        retain_resource_ids: vec!["skill:review-helper".into()],
    };
    let (preview, _) = RestoreEngine::build_live_preview(
        &linux_profile,
        1,
        &partial_mode,
        true,
        now + 4,
        &mut mixed,
    );

    // Requirement 8: Linux user-space items raise ZERO remote-access interruption warnings!
    assert!(!preview.risks.contains(&RecoveryRisk::MayInterruptSsh));
    assert!(!preview
        .risks
        .contains(&RecoveryRisk::MayInterruptRemoteDesktop));

    // Claude unreadable -> current is Unknown AND executable_status is NeedsReadVerification (NOT WillRestore!)
    let claude_item = preview
        .items
        .iter()
        .find(|i| i.resource_id == "ai-config:claude")
        .unwrap();
    assert_eq!(
        claude_item.current,
        DiffValue::Unknown {
            reason: ReadReason::ReadFailed
        }
    );
    assert_eq!(claude_item.compare_state, CompareState::Unverified);
    assert_eq!(claude_item.selected_action, PreviewItemAction::Restore);
    assert_eq!(
        claude_item.executable_status,
        PreviewExecutableStatus::NeedsReadVerification
    );

    // Codex externally edited -> ConflictSkipped, never auto-restorable!
    let codex_item = preview
        .items
        .iter()
        .find(|i| i.resource_id == "ai-config:codex")
        .unwrap();
    assert_eq!(codex_item.compare_state, CompareState::ExternalConflict);
    assert_eq!(
        codex_item.executable_status,
        PreviewExecutableStatus::ConflictSkipped
    );
    assert!(!codex_item.auto_restorable);

    // Skill kept by default on Linux -> WillRetain!
    let skill_item = preview
        .items
        .iter()
        .find(|i| i.resource_id == "skill:review-helper")
        .unwrap();
    assert!(skill_item.default_retain);
    assert_eq!(
        skill_item.executable_status,
        PreviewExecutableStatus::WillRetain
    );

    // Dedicated key live verified -> WillRestore!
    let key_item = preview
        .items
        .iter()
        .find(|i| i.resource_id == "auth-key:linux")
        .unwrap();
    assert_eq!(
        key_item.executable_status,
        PreviewExecutableStatus::WillRestore
    );

    // Execute while Claude is STILL unreadable: MUST NOT call apply_undo on Claude OR conflicted Codex!
    let rec_digest = compute_change_set_digest("dev-linux-01", &linux_profile.records);
    let report = RestoreEngine::execute_fallible(
        &journal,
        "dev-linux-01",
        TargetPlatformKind::Linux,
        1,
        Some(preview.plan_id),
        &rec_digest,
        Some(&rec_digest),
        &partial_mode,
        now + 5,
        || Ok(()),
        &mut mixed,
    )
    .unwrap();
    assert!(
        !mixed.undone.contains(&"ai-config:claude".to_owned()),
        "unreadable Claude config must NEVER be overwritten"
    );
    assert!(
        !mixed.undone.contains(&"ai-config:codex".to_owned()),
        "externally modified Codex config must NEVER be overwritten"
    );
    assert_eq!(mixed.undone, vec!["auth-key:linux".to_owned()]);
    let claude_res = report
        .items
        .iter()
        .find(|i| i.resource_id == "ai-config:claude")
        .unwrap();
    assert_eq!(claude_res.outcome, ExecutionOutcome::Pending);
    assert_eq!(claude_res.reason.as_deref(), Some("readVerificationFailed"));

    // 5. Tampered / injected Windows FirewallRule inside a Linux profile MUST be PlatformBlocked
    //    in preview AND NEVER executed by engine or LiveRecoveryAdapter!
    let mut injected_profile = journal
        .load_profile("dev-linux-01", TargetPlatformKind::Linux, now + 6)
        .unwrap();
    injected_profile.records.push(ManagedResourceRecord {
        device_id: "dev-linux-01".into(),
        host_fingerprint: "SHA256:linux-fp".into(),
        account: "dev".into(),
        platform: TargetPlatformKind::Windows,
        session_id: "sess-injected".into(),
        generation: 1,
        resource_id: "injected-win-fw".into(),
        kind: ManagedResourceKind::FirewallRule,
        scope: "RouteSpan-OpenSSH-In-Public-22".into(),
        original_value: OriginalValue::Absent,
        session_before_value: None,
        written_value: "Present;Profile=Public;Port=22".into(),
        written_checksum: super::model::checksum_value("Present;Profile=Public;Port=22"),
        ownership: ResourceOwnership::ManagedBySession,
        privilege: super::model::PrivilegeLevel::ElevatedAdmin,
        dependencies: Vec::new(),
        retainable: true,
        undo_action: UndoAction::RemoveCreated,
        state: ResourceState::Applied,
        approved_scope: None,
        backup_ref: None,
        operation_id: None,
        updated_at: now + 6,
        manual_guidance: None,
    });
    let prev_rev = injected_profile.revision;
    injected_profile.revision += 1;
    journal
        .save_profile_cas(prev_rev, &injected_profile)
        .unwrap();

    let mut live_linux_adapter = LiveRecoveryAdapter::with_context(
        RecoveryTargetContext {
            target_id: "dev-linux-01".into(),
            target_fingerprint: "SHA256:linux-fp".into(),
            platform: TargetPlatformKind::Linux,
            reachable: true,
            authorization_active: true,
            known_hosts_path: None,
            authorized_keys_path: None,
        },
        now + 7,
    );
    let (inj_preview, _) = RestoreEngine::build_live_preview(
        &injected_profile,
        1,
        &ExitRestoreMode::FullRestore,
        true,
        now + 7,
        &mut live_linux_adapter,
    );
    let inj_item = inj_preview
        .items
        .iter()
        .find(|i| i.resource_id == "injected-win-fw")
        .unwrap();
    assert_eq!(
        inj_item.executable_status,
        PreviewExecutableStatus::PlatformBlocked
    );
    assert!(!inj_item.auto_restorable);
    assert_eq!(
        inj_item.non_restorable_reason.as_deref(),
        Some("resourcePlatformMismatch")
    );
    assert!(!inj_preview.risks.contains(&RecoveryRisk::MayInterruptSsh));
    assert!(!inj_preview
        .risks
        .contains(&RecoveryRisk::MayInterruptRemoteDesktop));

    // LiveRecoveryAdapter also directly refuses cross-platform undo!
    let injected_rec = injected_profile
        .records
        .iter()
        .find(|r| r.resource_id == "injected-win-fw")
        .unwrap();
    assert_eq!(
        live_linux_adapter.apply_undo(injected_rec),
        UndoReceipt::Failed {
            reason: "resourcePlatformMismatch".into()
        }
    );

    // Engine execution skips injected Windows firewall rule without calling adapter undo!
    let mut spy_adapter = MixedObservationAdapter {
        claude_live: Some("managedRoute:c1".into()),
        claude_unreadable: false,
        codex_conflict: false,
        undone: Vec::new(),
    };
    let inj_digest = compute_change_set_digest("dev-linux-01", &injected_profile.records);
    let inj_report = RestoreEngine::execute_fallible(
        &journal,
        "dev-linux-01",
        TargetPlatformKind::Linux,
        1,
        None,
        &inj_digest,
        Some(&inj_digest),
        &ExitRestoreMode::FullRestore,
        now + 8,
        || Ok(()),
        &mut spy_adapter,
    )
    .unwrap();
    assert!(!spy_adapter.undone.contains(&"injected-win-fw".to_owned()));
    let inj_res = inj_report
        .items
        .iter()
        .find(|i| i.resource_id == "injected-win-fw")
        .unwrap();
    assert_eq!(inj_res.outcome, ExecutionOutcome::ManualRequired);
    assert_eq!(inj_res.reason.as_deref(), Some("resourcePlatformMismatch"));

    // 6. Unknown & macOS reserved profiles fail closed!
    let mut mac_profile =
        DeviceRecoveryProfile::new("dev-mac-02".into(), TargetPlatformKind::MacOsReserved, now);
    mac_profile.records.push(ManagedResourceRecord {
        device_id: "dev-mac-02".into(),
        host_fingerprint: "SHA256:mac-fp".into(),
        account: "dev".into(),
        platform: TargetPlatformKind::MacOsReserved,
        session_id: "sess-m".into(),
        generation: 1,
        resource_id: "mac-claude".into(),
        kind: ManagedResourceKind::AiToolConfig,
        scope: "claude:~/.claude/settings.json".into(),
        original_value: OriginalValue::Known("original:m0".into()),
        session_before_value: None,
        written_value: "managedRoute:m1".into(),
        written_checksum: super::model::checksum_value("managedRoute:m1"),
        ownership: ResourceOwnership::ManagedBySession,
        privilege: super::model::PrivilegeLevel::User,
        dependencies: Vec::new(),
        retainable: true,
        undo_action: UndoAction::RestoreValue,
        state: ResourceState::Applied,
        approved_scope: Some("claude".into()),
        backup_ref: None,
        operation_id: None,
        updated_at: now,
        manual_guidance: None,
    });
    let (mac_preview, _) = RestoreEngine::build_live_preview(
        &mac_profile,
        1,
        &ExitRestoreMode::FullRestore,
        true,
        now,
        &mut spy_adapter,
    );
    assert!(!mac_preview.can_execute);
    assert_eq!(
        mac_preview.items[0].executable_status,
        PreviewExecutableStatus::PlatformBlocked
    );
    assert_eq!(
        RestoreEngine::execute_fallible(
            &journal,
            "dev-mac-02",
            TargetPlatformKind::MacOsReserved,
            1,
            None,
            "ignored",
            None,
            &ExitRestoreMode::FullRestore,
            now,
            || Ok(()),
            &mut spy_adapter,
        )
        .unwrap_err(),
        "platformReserved"
    );

    let mut unk_profile =
        DeviceRecoveryProfile::new("dev-unk-01".into(), TargetPlatformKind::Unknown, now);
    unk_profile.records.push(ManagedResourceRecord {
        device_id: "dev-unk-01".into(),
        host_fingerprint: "SHA256:unk-fp".into(),
        account: "dev".into(),
        platform: TargetPlatformKind::Unknown,
        session_id: "sess-u".into(),
        generation: 1,
        resource_id: "unk-claude".into(),
        kind: ManagedResourceKind::AiToolConfig,
        scope: "claude:~/.claude/settings.json".into(),
        original_value: OriginalValue::Known("original:u0".into()),
        session_before_value: None,
        written_value: "managedRoute:u1".into(),
        written_checksum: super::model::checksum_value("managedRoute:u1"),
        ownership: ResourceOwnership::ManagedBySession,
        privilege: super::model::PrivilegeLevel::User,
        dependencies: Vec::new(),
        retainable: true,
        undo_action: UndoAction::RestoreValue,
        state: ResourceState::Applied,
        approved_scope: Some("claude".into()),
        backup_ref: None,
        operation_id: None,
        updated_at: now,
        manual_guidance: None,
    });
    let (unk_preview, _) = RestoreEngine::build_live_preview(
        &unk_profile,
        1,
        &ExitRestoreMode::FullRestore,
        true,
        now,
        &mut spy_adapter,
    );
    assert_eq!(
        unk_preview.items[0].executable_status,
        PreviewExecutableStatus::PlatformBlocked
    );
    assert_eq!(
        unk_preview.items[0].non_restorable_reason.as_deref(),
        Some("targetPlatformUnknown")
    );
}

#[test]
fn df_close_03_missing_plan_id_rejected_and_historical_windows_auth_fails_closed() {
    use crate::features::remote_bridge::{
        disconnect_with_mode, resolve_historical_authorization_active, restore_retained_settings,
    };
    let disc_err = disconnect_with_mode(super::DisconnectWithModeRequest {
        confirmed: true,
        plan_id: None,
        generation: 0,
        change_set_digest: "deadbeef".into(),
        mode: ExitRestoreMode::FullRestore,
    })
    .unwrap_err();
    assert!(
        disc_err == "restorePreviewStale" || disc_err == "bridgeUnavailable",
        "missing plan_id must fail closed, got {disc_err}"
    );

    let hist_err = restore_retained_settings(super::RestoreRetainedRequest {
        device_id: "manual|nonexistent-win-host".into(),
        plan_id: None,
        expected_revision: 1,
        change_set_digest: "deadbeef".into(),
        mode: ExitRestoreMode::FullRestore,
    })
    .unwrap_err();
    assert_eq!(hist_err, "restorePreviewStale");

    // R-05: Unenrolled / historical Windows device MUST fail closed (false), NEVER auto-true!
    assert!(!resolve_historical_authorization_active(
        "manual|unenrolled-win-target",
        TargetPlatformKind::Windows,
        1_700_000_000,
    ));
    assert!(!resolve_historical_authorization_active(
        "manual|reserved-mac-target",
        TargetPlatformKind::MacOsReserved,
        1_700_000_000,
    ));
    assert!(!resolve_historical_authorization_active(
        "manual|unknown-target",
        TargetPlatformKind::Unknown,
        1_700_000_000,
    ));
}

#[test]
fn df_close_03_manual_guidance_and_finalize_items_respect_original_values() {
    use super::{
        model::{
            FirewallDisplayProfile, NetworkDisplayCategory, PrivilegeLevel, StartupDisplayType,
        },
        platform_policy::manual_guidance_for_record,
        target_finalize::{finalize_item_from_record, TargetFinalizeAction},
    };
    let make_rec = |kind, scope: &str, original: OriginalValue, written: &str, ownership| {
        ManagedResourceRecord {
            device_id: "win-r09".into(),
            host_fingerprint: "SHA256:fp".into(),
            account: "alice".into(),
            platform: TargetPlatformKind::Windows,
            session_id: "s1".into(),
            generation: 1,
            resource_id: format!("res-{kind:?}"),
            kind,
            scope: scope.into(),
            original_value: original,
            session_before_value: None,
            written_value: written.into(),
            written_checksum: super::model::checksum_value(written),
            ownership,
            privilege: PrivilegeLevel::ElevatedAdmin,
            dependencies: Vec::new(),
            retainable: true,
            undo_action: UndoAction::RestoreValue,
            state: ResourceState::Applied,
            approved_scope: Some("windows".into()),
            backup_ref: None,
            operation_id: None,
            updated_at: 100,
            manual_guidance: None,
        }
    };

    // NetworkProfileCategory: Private -> Private (NEVER hardcoded Public!), Domain/Unknown -> read-only!
    let net_priv = make_rec(
        ManagedResourceKind::NetworkProfileCategory,
        "Ethernet",
        OriginalValue::Known("Private".into()),
        "Public",
        ResourceOwnership::ManagedBySession,
    );
    let g_priv = manual_guidance_for_record(TargetPlatformKind::Windows, &net_priv);
    assert!(g_priv.contains("-NetworkCategory Private"));
    assert!(!g_priv.contains("-NetworkCategory Public"));
    assert_eq!(
        finalize_item_from_record(&net_priv).unwrap().action,
        TargetFinalizeAction::RestoreNetworkProfileCategory {
            interface_guid: "Ethernet".into(),
            target_category: NetworkDisplayCategory::Private,
        }
    );

    let net_dom = make_rec(
        ManagedResourceKind::NetworkProfileCategory,
        "CorpNIC",
        OriginalValue::Known("DomainAuthenticated".into()),
        "Private",
        ResourceOwnership::ManagedBySession,
    );
    let g_dom = manual_guidance_for_record(TargetPlatformKind::Windows, &net_dom);
    assert!(g_dom.contains("Get-NetConnectionProfile"));
    assert!(!g_dom.contains("-NetworkCategory Public"));

    let net_unk = make_rec(
        ManagedResourceKind::NetworkProfileCategory,
        "Wi-Fi",
        OriginalValue::Unknown,
        "Private",
        ResourceOwnership::ManagedBySession,
    );
    let g_unk = manual_guidance_for_record(TargetPlatformKind::Windows, &net_unk);
    assert!(g_unk.contains("Get-NetConnectionProfile"));
    assert!(!g_unk.contains("Set-NetConnectionProfile"));
    assert_eq!(
        finalize_item_from_record(&net_unk).unwrap_err(),
        "unknownOriginalSnapshot"
    );

    // SshdServiceState: Running before RouteSpan -> NEVER suggest Stop-Service and NEVER auto-stop!
    let sshd_running = make_rec(
        ManagedResourceKind::SshdServiceState,
        "sshd",
        OriginalValue::Known("Running".into()),
        "Running",
        ResourceOwnership::ManagedBySession,
    );
    let g_run = manual_guidance_for_record(TargetPlatformKind::Windows, &sshd_running);
    assert!(g_run.contains("Get-Service sshd"));
    assert!(!g_run.contains("Stop-Service sshd"));
    assert_eq!(
        finalize_item_from_record(&sshd_running).unwrap_err(),
        "unknownOriginalSnapshot"
    );

    // SshdStartupType: Disabled -> Disabled (NEVER hardcoded Manual!), Unknown -> read-only!
    let st_disabled = make_rec(
        ManagedResourceKind::SshdStartupType,
        "sshd",
        OriginalValue::Known("Disabled".into()),
        "Automatic",
        ResourceOwnership::ManagedBySession,
    );
    let g_dis = manual_guidance_for_record(TargetPlatformKind::Windows, &st_disabled);
    assert!(g_dis.contains("-StartupType Disabled"));
    assert!(!g_dis.contains("-StartupType Manual"));
    assert_eq!(
        finalize_item_from_record(&st_disabled).unwrap().action,
        TargetFinalizeAction::RestoreSshdStartupType {
            service_name: "sshd".into(),
            target_startup: StartupDisplayType::Disabled,
        }
    );

    // FirewallRule: parses real port=2222 & profile=private instead of hardcoding 22 / Public!
    let fw_custom = make_rec(
        ManagedResourceKind::FirewallRule,
        "RouteSpan-OpenSSH-In-2222",
        OriginalValue::Absent,
        "Present;Port=2222;Profile=Private",
        ResourceOwnership::ManagedBySession,
    );
    assert_eq!(
        finalize_item_from_record(&fw_custom).unwrap().action,
        TargetFinalizeAction::RemoveManagedFirewallRule {
            rule_name: "RouteSpan-OpenSSH-In-2222".into(),
            port: 2222,
            profile: FirewallDisplayProfile::Private,
        }
    );
    let fw_missing = make_rec(
        ManagedResourceKind::FirewallRule,
        "RouteSpan-OpenSSH-In-NoMeta",
        OriginalValue::Absent,
        "Present",
        ResourceOwnership::ManagedBySession,
    );
    assert_eq!(
        finalize_item_from_record(&fw_missing).unwrap_err(),
        "unknownOriginalSnapshot"
    );
}
