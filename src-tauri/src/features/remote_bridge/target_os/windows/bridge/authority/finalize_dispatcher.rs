//! Real production Windows Owner Authority `TargetFinalizeDispatcher` (DF-CLOSE-03 / R-01 / R-06).
//!
//! Lives inside `target_os::windows::bridge::authority` to preserve strict
//! visibility encapsulation of `authority` and `safety::policy` internals while
//! exposing a single clean `build_target_finalize_dispatcher` factory to
//! `remote_bridge`.

use super::{
    client::load_verified_client_auth_key,
    protocol::{production_data_root, production_history_dir, EnrolledHost, EnrollmentStore},
    AuthorityClient,
};
use crate::features::remote_bridge::{
    recovery::{
        adapter::TargetFinalizeDispatcher,
        engine::{ObservedResource, UndoReceipt},
        model::{ManagedResourceRecord, ObservationStatus, ReadReason, TargetPlatformKind},
        platform_policy::manual_guidance_for_record,
        target_finalize::{
            finalize_item_from_record, FinalizeReceiptStatus, OneShotFinalizePlan,
            TargetFinalizeInspectRequestItem,
        },
    },
    target_os::windows_bridge::safety::policy_storage::PolicyStorage,
};
use std::time::{Duration, Instant};

pub(in crate::features::remote_bridge) struct AuthorityTargetFinalizeDispatcher {
    client: AuthorityClient,
    enrolled: EnrolledHost,
    generation: u64,
    host_fingerprint: String,
}

impl AuthorityTargetFinalizeDispatcher {
    pub(crate) fn new(
        client: AuthorityClient,
        enrolled: EnrolledHost,
        generation: u64,
        host_fingerprint: String,
    ) -> Self {
        Self {
            client,
            enrolled,
            generation,
            host_fingerprint,
        }
    }
}

impl TargetFinalizeDispatcher for AuthorityTargetFinalizeDispatcher {
    fn inspect_target_resource(
        &mut self,
        record: &ManagedResourceRecord,
        now: u64,
    ) -> ObservedResource {
        let deadline = Instant::now() + Duration::from_secs(10);
        let item = TargetFinalizeInspectRequestItem {
            resource_id: record.resource_id.clone(),
            kind: record.kind,
            scope: record.scope.clone(),
        };
        match self.client.inspect_target_finalize(
            &self.enrolled.review_scope(),
            self.generation,
            vec![item],
            deadline,
        ) {
            Ok(reply) => {
                if !reply.authorization_active {
                    return ObservedResource::unverified(
                        true,
                        false,
                        false,
                        ObservationStatus::PermissionDenied,
                        ReadReason::PermissionDenied,
                        reply.observed_at.max(now),
                    );
                }
                if let Some(found) = reply
                    .items
                    .into_iter()
                    .find(|i| i.resource_id == record.resource_id)
                {
                    if found.observed_ok {
                        ObservedResource::live(
                            found.privileged,
                            true,
                            found.in_use_by_others,
                            found.current_value,
                            reply.observed_at.max(now),
                        )
                    } else {
                        let reason = match found.reason.as_deref() {
                            Some("privilegeRequired" | "permissionDenied") => {
                                ReadReason::PermissionDenied
                            }
                            Some("unsupported") => ReadReason::Unsupported,
                            _ => ReadReason::ReadFailed,
                        };
                        let status = match reason {
                            ReadReason::PermissionDenied => ObservationStatus::PermissionDenied,
                            ReadReason::Unsupported => ObservationStatus::Unsupported,
                            _ => ObservationStatus::ReadFailed,
                        };
                        ObservedResource::unverified(
                            true,
                            found.privileged,
                            true,
                            status,
                            reason,
                            reply.observed_at.max(now),
                        )
                    }
                } else {
                    ObservedResource::unverified(
                        true,
                        false,
                        true,
                        ObservationStatus::ReadFailed,
                        ReadReason::ReadFailed,
                        now,
                    )
                }
            }
            Err(code)
                if matches!(
                    code.as_str(),
                    "windowsForwardPolicyRevoked"
                        | "windowsForwardPolicyDenied"
                        | "windowsAuthorityUnauthorized"
                ) =>
            {
                ObservedResource::unverified(
                    true,
                    false,
                    false,
                    ObservationStatus::PermissionDenied,
                    ReadReason::PermissionDenied,
                    now,
                )
            }
            Err(_) => ObservedResource::unverified(
                false,
                false,
                true,
                ObservationStatus::Offline,
                ReadReason::Offline,
                now,
            ),
        }
    }

    fn dispatch_target_undo(&mut self, record: &ManagedResourceRecord, now: u64) -> UndoReceipt {
        let guidance = record
            .manual_guidance
            .clone()
            .unwrap_or_else(|| manual_guidance_for_record(TargetPlatformKind::Windows, record));
        let item = match finalize_item_from_record(record) {
            Ok(item) => item,
            Err(reason) => return UndoReceipt::Failed { reason },
        };
        let mut plan_nonce = [0u8; 8];
        let plan_id = if getrandom::fill(&mut plan_nonce).is_ok() {
            format!("finalize-{}", hex::encode(plan_nonce))
        } else {
            return UndoReceipt::Failed {
                reason: "stateUnavailable".to_owned(),
            };
        };
        let fp = if self.host_fingerprint.is_empty() {
            format!("SHA256:{}", hex::encode(self.enrolled.host_key_sha256))
        } else {
            self.host_fingerprint.clone()
        };
        let plan = match OneShotFinalizePlan::build(
            plan_id,
            record.device_id.clone(),
            fp,
            self.enrolled.account.clone(),
            now,
            120,
            vec![item],
        ) {
            Ok(plan) => plan,
            Err(reason) => return UndoReceipt::Failed { reason },
        };
        let expected_nonce = plan.nonce.clone();
        let expected_plan_id = plan.plan_id.clone();
        let deadline = Instant::now() + Duration::from_secs(15);
        match self.client.execute_target_finalize(
            &self.enrolled.review_scope(),
            self.generation,
            plan,
            deadline,
        ) {
            Ok(receipt) => {
                // Strictly verify Ed25519 signature + nonce + plan_id binding!
                if receipt.plan_id != expected_plan_id
                    || receipt.nonce != expected_nonce
                    || receipt.verify_signed(&self.enrolled.issuer.key).is_err()
                {
                    return UndoReceipt::DeliveryUnknown {
                        reason: "receiptSignatureInvalid".to_owned(),
                        guidance,
                    };
                }
                match receipt.status {
                    FinalizeReceiptStatus::CompletedVerified => {
                        match receipt
                            .item_outcomes
                            .iter()
                            .find(|i| i.resource_id == record.resource_id)
                        {
                            Some(outcome) if outcome.verified => UndoReceipt::Verified,
                            Some(outcome) => UndoReceipt::Failed {
                                reason: outcome
                                    .reason
                                    .clone()
                                    .unwrap_or_else(|| "targetFinalizeFailed".to_owned()),
                            },
                            None => UndoReceipt::DeliveryUnknown {
                                reason: "missingItemReceipt".to_owned(),
                                guidance,
                            },
                        }
                    }
                    FinalizeReceiptStatus::AcceptedPendingExecution => {
                        UndoReceipt::DispatchedUnverified {
                            task_id: receipt.task_id,
                            guidance,
                        }
                    }
                    FinalizeReceiptStatus::Rejected { reason } => {
                        if matches!(
                            reason.as_str(),
                            "windowsForwardPolicyRevoked" | "windowsAuthorityUnauthorized"
                        ) {
                            UndoReceipt::AuthorizationRevoked
                        } else {
                            UndoReceipt::Failed { reason }
                        }
                    }
                }
            }
            Err(code)
                if matches!(
                    code.as_str(),
                    "windowsForwardPolicyRevoked" | "windowsAuthorityUnauthorized"
                ) =>
            {
                UndoReceipt::AuthorizationRevoked
            }
            Err(code) if code == "windowsAuthorityUnavailable" || code == "sshTimeout" => {
                UndoReceipt::DeliveryUnknown {
                    reason: code,
                    guidance,
                }
            }
            Err(code) => UndoReceipt::Failed { reason: code },
        }
    }
}

/// Builds a real authenticated `AuthorityTargetFinalizeDispatcher` ONLY when
/// an unexpired, unrevoked single-device owner enrollment and verified client
/// Ed25519 key exist for `(host, account, ssh_port)`. Fails closed (`None`)
/// otherwise without spoofing.
pub(in crate::features::remote_bridge) fn build_target_finalize_dispatcher(
    host: &str,
    account: &str,
    ssh_port: u16,
    target_fingerprint: &str,
    generation: u64,
    now: u64,
) -> Option<Box<dyn TargetFinalizeDispatcher>> {
    let data_root = production_data_root().ok()?;
    let store = EnrollmentStore::open_at(data_root.clone());
    let all = store.load_all().ok()?;
    let mut matches = all.into_iter().filter(|e| {
        e.host.eq_ignore_ascii_case(host)
            && e.account.eq_ignore_ascii_case(account)
            && e.ssh_port == ssh_port
    });
    let enrolled = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    enrolled.check_active_window(now).ok()?;
    let history_dir = production_history_dir(&data_root);
    if let Ok(storage) = PolicyStorage::open(&history_dir) {
        if storage.is_review_revoked(&enrolled.review_scope()) {
            return None;
        }
    }
    let client_key = load_verified_client_auth_key(&data_root, &enrolled.client_public_key).ok()?;
    let client = AuthorityClient::new_authenticated(
        enrolled.status_endpoint,
        enrolled.issuer.key,
        client_key,
    );
    Some(Box::new(AuthorityTargetFinalizeDispatcher::new(
        client,
        enrolled,
        generation,
        target_fingerprint.to_owned(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_bridge::recovery::{
        compute_change_set_digest,
        model::{CompareState, ExecutionOutcome},
        target_finalize::{
            FinalizeAcceptanceReceipt, FinalizeItemReceipt, FinalizeReceiptStatus,
            TargetFinalizeInspectItemResult, TargetFinalizeInspectReply,
        },
        ExitRestoreMode, LiveRecoveryAdapter, ManagedResourceKind, OriginalValue, RecoveryJournal,
        RecoveryTargetContext, ResourceOwnership, RestoreEngine, TargetPlatformKind, UndoAction,
    };
    use crate::features::remote_bridge::target_os::windows_bridge::authority::{
        unix_now, AuthorityEngine, AuthorityServer, OwnerEnrollmentPayload,
    };
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use sha2::{Digest, Sha256};
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
    };

    static SEQ: AtomicU64 = AtomicU64::new(1);
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "routespan-df03-auth-{}-{}-{}",
                tag,
                std::process::id(),
                n
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn df_close_03_authority_target_finalize_real_ed25519_wire_roundtrip_and_forged_receipt_rejected(
    ) {
        let tmp = TempDir::new("wire");
        let auth_state_dir = tmp.0.join("authority-state");
        let now = unix_now();

        let rng = ring::rand::SystemRandom::new();
        let client_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let client_kp = Arc::new(Ed25519KeyPair::from_pkcs8(client_pkcs8.as_ref()).unwrap());
        let client_pub: [u8; 32] = client_kp.public_key().as_ref().try_into().unwrap();

        let mut host_blob = Vec::from(b"\0\0\0\x0bssh-ed25519\0\0\0\x20".as_slice());
        host_blob.extend_from_slice(&[0x5Au8; 32]);
        let host_sha: [u8; 32] = Sha256::digest(&host_blob).into();

        let (engine, authority_pub) = AuthorityEngine::init_new(auth_state_dir).unwrap();
        let engine = Arc::new(engine.with_test_finalize_hooks(
            Some(Arc::new(|items, ts| {
                Ok(TargetFinalizeInspectReply {
                    observed_at: ts,
                    authorization_active: true,
                    items: items
                        .iter()
                        .map(|i| TargetFinalizeInspectItemResult {
                            resource_id: i.resource_id.clone(),
                            observed_ok: true,
                            privileged: true,
                            in_use_by_others: false,
                            current_value: Some(if i.resource_id == "fw-1" {
                                "Present;Port=2222;Profile=Private".into()
                            } else {
                                "Running".into()
                            }),
                            reason: None,
                        })
                        .collect(),
                })
            })),
            Some(Arc::new(|plan, _ts| {
                let item = &plan.items[0];
                if item.resource_id == "fw-1" {
                    Ok((
                        FinalizeReceiptStatus::CompletedVerified,
                        vec![FinalizeItemReceipt {
                            resource_id: "fw-1".into(),
                            verified: true,
                            verified_after: None,
                            reason: None,
                        }],
                    ))
                } else {
                    Ok((
                        FinalizeReceiptStatus::AcceptedPendingExecution,
                        vec![FinalizeItemReceipt {
                            resource_id: item.resource_id.clone(),
                            verified: false,
                            verified_after: None,
                            reason: Some("acceptedPendingExecution".into()),
                        }],
                    ))
                }
            })),
        ));
        let server =
            AuthorityServer::start("127.0.0.1:0".parse().unwrap(), Arc::clone(&engine)).unwrap();
        let endpoint = server.addr();

        let payload = OwnerEnrollmentPayload {
            version: 1,
            review_id: "rev-df03".into(),
            revision: 1,
            deployment: 1,
            host: "127.0.0.1".into(),
            account: "alice".into(),
            ssh_port: 2222,
            host_key_sha256_hex: hex::encode(host_sha),
            host_public_blob_hex: hex::encode(&host_blob),
            revoked_host_blobs_hex: Vec::new(),
            client_public_key_hex: hex::encode(client_pub),
            gateway_ports: "no".into(),
            remote_port_min: 18000,
            remote_port_max: 18100,
            capabilities: vec!["network".into()],
            valid_from: now.saturating_sub(60),
            expires_at: now.saturating_add(3600),
            status_endpoint: endpoint.to_string(),
            sshd_service_digest: "a".repeat(64),
            sshd_config_digest: "b".repeat(64),
            max_worst_case_cutoff_secs: 30,
        };
        let bundle = engine.enroll(payload).unwrap();
        let enrolled = EnrolledHost::verify_bundle(&bundle, &[authority_pub]).unwrap();
        let _server_keepalive = server;

        let journal = RecoveryJournal::open_at(tmp.0.join("journal"));
        let fp = format!("SHA256:{}", hex::encode(host_sha));
        journal
            .record_intent(
                "dev-win-auth",
                &fp,
                "alice",
                TargetPlatformKind::Windows,
                "sess-df03",
                1,
                "fw-1",
                ManagedResourceKind::FirewallRule,
                "RouteSpan-OpenSSH-In-2222",
                OriginalValue::Absent,
                "Present;Port=2222;Profile=Private",
                ResourceOwnership::ManagedBySession,
                Vec::new(),
                true,
                UndoAction::RemoveCreated,
                Some("windows".into()),
                None,
                now,
            )
            .unwrap();
        journal
            .mark_applied(
                "dev-win-auth",
                TargetPlatformKind::Windows,
                "fw-1",
                "Present;Port=2222;Profile=Private",
                now,
            )
            .unwrap();
        journal
            .record_intent(
                "dev-win-auth",
                &fp,
                "alice",
                TargetPlatformKind::Windows,
                "sess-df03",
                1,
                "sshd-1",
                ManagedResourceKind::SshdServiceState,
                "sshd",
                OriginalValue::Known("Stopped".into()),
                "Running",
                ResourceOwnership::ManagedBySession,
                Vec::new(),
                true,
                UndoAction::StopService,
                Some("windows".into()),
                None,
                now,
            )
            .unwrap();
        journal
            .mark_applied(
                "dev-win-auth",
                TargetPlatformKind::Windows,
                "sshd-1",
                "Running",
                now,
            )
            .unwrap();

        let client =
            AuthorityClient::new_authenticated(endpoint, authority_pub, Arc::clone(&client_kp));
        let dispatcher =
            AuthorityTargetFinalizeDispatcher::new(client, enrolled.clone(), 1, fp.clone());
        let ctx = RecoveryTargetContext {
            target_id: "dev-win-auth".into(),
            target_fingerprint: fp,
            platform: TargetPlatformKind::Windows,
            reachable: true,
            authorization_active: true,
            known_hosts_path: None,
            authorized_keys_path: None,
        };
        let mut adapter = LiveRecoveryAdapter::with_context(ctx, now)
            .with_target_dispatcher(Box::new(dispatcher));
        let profile = journal
            .load_profile("dev-win-auth", TargetPlatformKind::Windows, now)
            .unwrap();
        let (preview, _) = RestoreEngine::build_live_preview(
            &profile,
            1,
            &ExitRestoreMode::FullRestore,
            true,
            now,
            &mut adapter,
        );
        assert_eq!(preview.items.len(), 2);
        assert!(preview
            .items
            .iter()
            .all(|i| i.compare_state == CompareState::MatchesWritten));

        let record_digest = compute_change_set_digest("dev-win-auth", &profile.records);
        let report = RestoreEngine::execute_fallible(
            &journal,
            "dev-win-auth",
            TargetPlatformKind::Windows,
            1,
            Some(preview.plan_id.clone()),
            &preview.change_set_digest,
            Some(&record_digest),
            &ExitRestoreMode::FullRestore,
            now,
            || Ok(()),
            &mut adapter,
        )
        .expect("real Ed25519 authority finalize execute");
        assert_eq!(report.verified_count, 1);
        assert_eq!(report.dispatched_unverified_count, 1);
        let sshd_item = report
            .items
            .iter()
            .find(|i| i.resource_id == "sshd-1")
            .unwrap();
        assert_eq!(sshd_item.outcome, ExecutionOutcome::DispatchedUnverified);
        let task_id = sshd_item
            .reason
            .as_deref()
            .unwrap()
            .strip_prefix("dispatchedTask:")
            .unwrap();

        // QueryTaskStatus retrieves the Ed25519-signed receipt over real TCP wire!
        let mut query_client =
            AuthorityClient::new_authenticated(endpoint, authority_pub, Arc::clone(&client_kp));
        let queried = query_client
            .query_target_finalize_status(
                &enrolled.review_scope(),
                1,
                task_id,
                Instant::now() + Duration::from_secs(5),
            )
            .expect("query signed task receipt");
        assert_eq!(queried.task_id, task_id);
        assert!(queried.verify_signed(&authority_pub).is_ok());

        // Forged / unsigned / wrong-key receipts MUST be strictly rejected!
        let mut unsigned = FinalizeAcceptanceReceipt {
            plan_id: "p".into(),
            nonce: "n".into(),
            task_id: "t".into(),
            accepted_at: now,
            status: FinalizeReceiptStatus::CompletedVerified,
            item_outcomes: Vec::new(),
            receipt_digest: String::new(),
            signer_public_key_hex: None,
            signature_hex: None,
        };
        unsigned.receipt_digest = unsigned.compute_digest().unwrap();
        assert_eq!(
            unsigned.verify_signed(&authority_pub).unwrap_err(),
            "receiptSignatureMissing"
        );
        let wrong_pub = [0x11u8; 32];
        assert_eq!(
            queried.verify_signed(&wrong_pub).unwrap_err(),
            "receiptSignerMismatch"
        );
        let mut tampered = queried.clone();
        tampered.task_id = "task-forged".into();
        assert_eq!(
            tampered.verify_signed(&authority_pub).unwrap_err(),
            "receiptDigestMismatch"
        );
    }
}
