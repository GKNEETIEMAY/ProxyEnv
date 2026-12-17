//! Owner-authorized Windows one-shot target-side finalize plan contract (DF-C R08 / R09 / F21–F23).
//!
//! Strictly bounded, non-arbitrary, non-replayable plan schema for privileged
//! link-severing target resources (`FirewallRule`, `SshdServiceState`,
//! `SshdStartupType`, `NetworkProfileCategory`, `OpenSshServerInstall`):
//! - NEVER accepts arbitrary shell scripts or raw commands.
//! - Every item uses a fixed `TargetFinalizeAction` enum + strict allowlisted
//!   resource identifier validation (e.g. `RouteSpan-*` firewall rules, `sshd`
//!   service, `OpenSSH.Server*` capability).
//! - Bound by `(plan_id, nonce, device_id, host_fingerprint, account, issued_at,
//!   expires_at <= issued_at + 300, plan_sha256)`.
//! - Distinguishes `VerifiedRestored` (signed/verified receipt),
//!   `DispatchedUnverified` (target acknowledged local independent task before
//!   link drop), `DeliveryUnknown` (transport dropped before acknowledgement —
//!   NEVER treated as success), and safe `ManualRequired` degradation when no
//!   trusted target capability exists.

use super::{
    adapter::TargetFinalizeDispatcher,
    engine::{ObservedResource, UndoReceipt},
    model::{
        checksum_value, FirewallDisplayProfile, ManagedResourceKind, ManagedResourceRecord,
        NetworkDisplayCategory, ObservationStatus, OriginalValue, ReadReason, ResourceOwnership,
        StartupDisplayType,
    },
};
use crate::features::remote_bridge::BridgeResult;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

pub const FINALIZE_PLAN_VERSION: u32 = 1;
pub const MAX_FINALIZE_PLAN_TTL_SECS: u64 = 300;
pub const TARGET_FINALIZE_RECEIPT_DOMAIN: &[u8] = b"RouteSpan/windows-target-finalize-receipt/v1\0";
pub const TARGET_FINALIZE_INSPECT_DOMAIN: &[u8] = b"RouteSpan/windows-target-finalize-inspect/v1\0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum TargetFinalizeAction {
    RemoveManagedFirewallRule {
        #[serde(rename = "ruleName")]
        rule_name: String,
        port: u16,
        profile: FirewallDisplayProfile,
    },
    RestoreNetworkProfileCategory {
        #[serde(rename = "interfaceGuid")]
        interface_guid: String,
        #[serde(rename = "targetCategory")]
        target_category: NetworkDisplayCategory,
    },
    StopSshdService {
        #[serde(rename = "serviceName")]
        service_name: String,
    },
    RestoreSshdStartupType {
        #[serde(rename = "serviceName")]
        service_name: String,
        #[serde(rename = "targetStartup")]
        target_startup: StartupDisplayType,
    },
    UninstallOpenSshServer {
        #[serde(rename = "capabilityName")]
        capability_name: String,
    },
}

impl TargetFinalizeAction {
    pub fn validate(&self) -> BridgeResult<()> {
        let safe_ident = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '{' | '}')
                })
        };
        match self {
            Self::RemoveManagedFirewallRule {
                rule_name, port, ..
            } => {
                if !rule_name.starts_with("RouteSpan-") || !safe_ident(rule_name) || *port == 0 {
                    return Err("invalidRequest".into());
                }
            }
            Self::RestoreNetworkProfileCategory {
                interface_guid,
                target_category,
            } => {
                if !safe_ident(interface_guid)
                    || *target_category == NetworkDisplayCategory::Unknown
                {
                    return Err("invalidRequest".into());
                }
            }
            Self::StopSshdService { service_name } => {
                if service_name != "sshd" {
                    return Err("invalidRequest".into());
                }
            }
            Self::RestoreSshdStartupType {
                service_name,
                target_startup,
            } => {
                if service_name != "sshd" || *target_startup == StartupDisplayType::Unknown {
                    return Err("invalidRequest".into());
                }
            }
            Self::UninstallOpenSshServer { capability_name } => {
                if !capability_name.starts_with("OpenSSH.Server") || !safe_ident(capability_name) {
                    return Err("invalidRequest".into());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneShotFinalizeItem {
    pub resource_id: String,
    pub kind: ManagedResourceKind,
    pub expected_written_checksum: String,
    pub action: TargetFinalizeAction,
    pub phase_rank: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneShotFinalizePlan {
    pub version: u32,
    pub plan_id: String,
    pub nonce: String,
    pub device_id: String,
    pub host_fingerprint: String,
    pub account: String,
    pub issued_at: u64,
    pub expires_at: u64,
    pub items: Vec<OneShotFinalizeItem>,
    pub plan_sha256: String,
}

impl OneShotFinalizePlan {
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn build(
        plan_id: String,
        device_id: String,
        host_fingerprint: String,
        account: String,
        issued_at: u64,
        ttl_secs: u64,
        mut items: Vec<OneShotFinalizeItem>,
    ) -> BridgeResult<Self> {
        if plan_id.trim().is_empty()
            || device_id.trim().is_empty()
            || host_fingerprint.trim().is_empty()
            || account.trim().is_empty()
            || ttl_secs == 0
            || ttl_secs > MAX_FINALIZE_PLAN_TTL_SECS
            || items.is_empty()
        {
            return Err("invalidRequest".into());
        }
        for item in &items {
            item.action.validate()?;
        }
        items.sort_by(|a, b| {
            a.phase_rank
                .cmp(&b.phase_rank)
                .then_with(|| a.resource_id.cmp(&b.resource_id))
        });
        let mut nonce_bytes = [0u8; 16];
        getrandom::fill(&mut nonce_bytes).map_err(|_| "stateUnavailable")?;
        let mut plan = Self {
            version: FINALIZE_PLAN_VERSION,
            plan_id,
            nonce: hex::encode(nonce_bytes),
            device_id,
            host_fingerprint,
            account,
            issued_at,
            expires_at: issued_at.saturating_add(ttl_secs),
            items,
            plan_sha256: String::new(),
        };
        plan.plan_sha256 = plan.compute_digest()?;
        Ok(plan)
    }

    #[allow(dead_code)]
    pub fn compute_digest(&self) -> BridgeResult<String> {
        let mut hasher = Sha256::new();
        hasher.update(b"RouteSpan/target-finalize-plan/v1\0");
        let canonical = serde_json::to_vec(&(
            self.version,
            &self.plan_id,
            &self.nonce,
            &self.device_id,
            &self.host_fingerprint,
            &self.account,
            self.issued_at,
            self.expires_at,
            &self.items,
        ))
        .map_err(|_| "stateUnavailable")?;
        hasher.update(&canonical);
        Ok(hex::encode(hasher.finalize()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum FinalizeReceiptStatus {
    AcceptedPendingExecution,
    CompletedVerified,
    Rejected { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalizeItemReceipt {
    pub resource_id: String,
    pub verified: bool,
    pub verified_after: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetFinalizeInspectRequestItem {
    pub resource_id: String,
    pub kind: ManagedResourceKind,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetFinalizeInspectItemResult {
    pub resource_id: String,
    pub observed_ok: bool,
    pub privileged: bool,
    pub in_use_by_others: bool,
    pub current_value: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetFinalizeInspectReply {
    pub observed_at: u64,
    pub authorization_active: bool,
    pub items: Vec<TargetFinalizeInspectItemResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalizeAcceptanceReceipt {
    pub plan_id: String,
    pub nonce: String,
    pub task_id: String,
    pub accepted_at: u64,
    pub status: FinalizeReceiptStatus,
    pub item_outcomes: Vec<FinalizeItemReceipt>,
    pub receipt_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_public_key_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_hex: Option<String>,
}

impl FinalizeAcceptanceReceipt {
    #[allow(dead_code)]
    pub fn compute_digest(&self) -> BridgeResult<String> {
        let bytes = serde_json::to_vec(&(
            &self.plan_id,
            &self.nonce,
            &self.task_id,
            self.accepted_at,
            &self.status,
            &self.item_outcomes,
        ))
        .map_err(|_| "stateUnavailable")?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    }

    fn signing_bytes(&self) -> BridgeResult<Vec<u8>> {
        let payload = serde_json::to_vec(&(
            &self.plan_id,
            &self.nonce,
            &self.task_id,
            self.accepted_at,
            &self.status,
            &self.item_outcomes,
            &self.receipt_digest,
        ))
        .map_err(|_| "stateUnavailable")?;
        Ok([TARGET_FINALIZE_RECEIPT_DOMAIN, payload.as_slice()].concat())
    }

    /// Cryptographically signs this finalize receipt with the target Windows
    /// owner authority's Ed25519 keypair (DF-CLOSE-03 / R-06).
    pub fn sign_with(&mut self, key_pair: &Ed25519KeyPair) -> BridgeResult<()> {
        self.receipt_digest = self.compute_digest()?;
        let msg = self.signing_bytes()?;
        self.signer_public_key_hex = Some(hex::encode(key_pair.public_key().as_ref()));
        self.signature_hex = Some(hex::encode(key_pair.sign(&msg).as_ref()));
        Ok(())
    }

    /// Strictly verifies both SHA-256 receipt digest AND Ed25519 signature
    /// against `expected_authority_pubkey` (rejecting unsigned or forged receipts!).
    pub fn verify_signed(&self, expected_authority_pubkey: &[u8; 32]) -> BridgeResult<()> {
        if self.receipt_digest != self.compute_digest()? {
            return Err("receiptDigestMismatch".into());
        }
        let signer_hex = self
            .signer_public_key_hex
            .as_deref()
            .ok_or("receiptSignatureMissing")?;
        let sig_hex = self
            .signature_hex
            .as_deref()
            .ok_or("receiptSignatureMissing")?;
        let signer_bytes = hex::decode(signer_hex).map_err(|_| "receiptSignatureInvalid")?;
        if signer_bytes.as_slice() != expected_authority_pubkey.as_slice() {
            return Err("receiptSignerMismatch".into());
        }
        let sig_bytes = hex::decode(sig_hex).map_err(|_| "receiptSignatureInvalid")?;
        if sig_bytes.len() != 64 {
            return Err("receiptSignatureInvalid".into());
        }
        let msg = self.signing_bytes()?;
        UnparsedPublicKey::new(&ED25519, expected_authority_pubkey)
            .verify(&msg, &sig_bytes)
            .map_err(|_| "receiptSignatureInvalid".into())
    }
}

/// Target-side anti-replay & identity-bound verifier for one-shot finalize
/// plans (F21 / F23). Rejects tampered, expired, mismatched, cancelled, or
/// replayed plans before touching any system resource.
#[derive(Debug, Default)]
pub struct TargetFinalizeGate {
    expected_device_id: String,
    expected_host_fingerprint: String,
    expected_account: String,
    consumed_nonces: HashSet<String>,
    cancelled_plans: HashSet<String>,
}

impl TargetFinalizeGate {
    #[allow(dead_code)]
    pub fn new(device_id: String, host_fingerprint: String, account: String) -> Self {
        Self {
            expected_device_id: device_id,
            expected_host_fingerprint: host_fingerprint,
            expected_account: account,
            consumed_nonces: HashSet::new(),
            cancelled_plans: HashSet::new(),
        }
    }

    #[allow(dead_code)]
    pub fn cancel_before_execution(&mut self, plan_id: &str) {
        self.cancelled_plans.insert(plan_id.to_owned());
    }

    #[allow(dead_code)]
    pub fn validate_and_consume(
        &mut self,
        plan: &OneShotFinalizePlan,
        now: u64,
    ) -> BridgeResult<()> {
        if plan.version != FINALIZE_PLAN_VERSION {
            return Err("invalidRequest".into());
        }
        if plan.plan_sha256 != plan.compute_digest()? {
            return Err("finalizePlanTampered".into());
        }
        if plan.expires_at < plan.issued_at
            || plan.expires_at - plan.issued_at > MAX_FINALIZE_PLAN_TTL_SECS
            || now < plan.issued_at
            || now > plan.expires_at
        {
            return Err("finalizePlanExpired".into());
        }
        if plan.device_id != self.expected_device_id
            || plan.host_fingerprint != self.expected_host_fingerprint
            || plan.account != self.expected_account
        {
            return Err("finalizeIdentityMismatch".into());
        }
        if self.cancelled_plans.contains(&plan.plan_id) {
            return Err("operationCancelled".into());
        }
        if !self.consumed_nonces.insert(plan.nonce.clone()) {
            return Err("finalizePlanReplayed".into());
        }
        for item in &plan.items {
            item.action.validate()?;
        }
        Ok(())
    }
}

/// Transport delivery outcome from attempting to submit a verified
/// `OneShotFinalizePlan` to an owner-authorized target authority or one-shot
/// local runner (F22).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum FinalizeDeliveryOutcome {
    /// Target returned a verified completion receipt (signed / readback verified).
    Completed(FinalizeAcceptanceReceipt),
    /// Target confirmed registering the independent local one-shot task before
    /// link drop, but final execution receipt has not yet been read back.
    AcceptedPending(FinalizeAcceptanceReceipt),
    /// Transport dropped or timed out BEFORE target acknowledgement — delivery
    /// and execution are BOTH unknown (NEVER treated as success!).
    DeliveryUnknown { reason: String },
    /// Target does not possess an owner-authorized finalize authority or
    /// elevated execution privilege — safe manual fallback.
    CapabilityUnavailable { reason: String },
}

/// Pluggable bridge connecting `LiveRecoveryAdapter` to an owner-authorized
/// target finalize channel (authority IPC or verified one-shot runner) (F22 / F23).
#[allow(dead_code)]
pub struct OneShotFinalizeDispatcher<F>
where
    F: FnMut(&ManagedResourceRecord, u64) -> FinalizeDeliveryOutcome,
{
    live_observations: HashMap<String, ObservedResource>,
    deliver: F,
}

impl<F> OneShotFinalizeDispatcher<F>
where
    F: FnMut(&ManagedResourceRecord, u64) -> FinalizeDeliveryOutcome,
{
    #[allow(dead_code)]
    pub fn new(live_observations: HashMap<String, ObservedResource>, deliver: F) -> Self {
        Self {
            live_observations,
            deliver,
        }
    }
}

impl<F> TargetFinalizeDispatcher for OneShotFinalizeDispatcher<F>
where
    F: FnMut(&ManagedResourceRecord, u64) -> FinalizeDeliveryOutcome,
{
    fn inspect_target_resource(
        &mut self,
        record: &ManagedResourceRecord,
        now: u64,
    ) -> ObservedResource {
        if let Some(obs) = self.live_observations.get(&record.resource_id) {
            return obs.clone();
        }
        ObservedResource::unverified(
            false,
            false,
            true,
            ObservationStatus::Offline,
            ReadReason::Offline,
            now,
        )
    }

    fn dispatch_target_undo(&mut self, record: &ManagedResourceRecord, now: u64) -> UndoReceipt {
        let guidance = record.manual_guidance.clone().unwrap_or_else(|| {
            format!(
                "Verify target resource '{}' ({:?}) after re-authorizing.",
                record.scope, record.kind
            )
        });
        match (self.deliver)(record, now) {
            FinalizeDeliveryOutcome::Completed(receipt) => {
                if receipt.compute_digest().ok().as_deref() != Some(receipt.receipt_digest.as_str())
                {
                    return UndoReceipt::DeliveryUnknown {
                        reason: "receiptDigestMismatch".to_owned(),
                        guidance,
                    };
                }
                let matched = receipt
                    .item_outcomes
                    .iter()
                    .find(|item| item.resource_id == record.resource_id);
                match matched {
                    Some(item) if item.verified => UndoReceipt::Verified,
                    Some(item) => UndoReceipt::Failed {
                        reason: item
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
            FinalizeDeliveryOutcome::AcceptedPending(receipt) => {
                if receipt.compute_digest().ok().as_deref() != Some(receipt.receipt_digest.as_str())
                {
                    return UndoReceipt::DeliveryUnknown {
                        reason: "receiptDigestMismatch".to_owned(),
                        guidance,
                    };
                }
                UndoReceipt::DispatchedUnverified {
                    task_id: receipt.task_id,
                    guidance,
                }
            }
            FinalizeDeliveryOutcome::DeliveryUnknown { reason } => {
                UndoReceipt::DeliveryUnknown { reason, guidance }
            }
            FinalizeDeliveryOutcome::CapabilityUnavailable { .. } => {
                UndoReceipt::UnverifiedPending { guidance }
            }
        }
    }
}

fn parse_firewall_port_and_profile(
    written_value: &str,
) -> BridgeResult<(u16, FirewallDisplayProfile)> {
    let lower = written_value.to_ascii_lowercase();
    let mut parsed_port: Option<u16> = None;
    let mut parsed_profile: Option<FirewallDisplayProfile> = None;
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '=' && c != ':') {
        if let Some(rest) = token
            .strip_prefix("port=")
            .or_else(|| token.strip_prefix("port:"))
        {
            if let Ok(port) = rest.parse::<u16>() {
                if port > 0 {
                    parsed_port = Some(port);
                }
            }
        }
        if let Some(rest) = token
            .strip_prefix("profile=")
            .or_else(|| token.strip_prefix("profile:"))
        {
            parsed_profile = match rest {
                "public" => Some(FirewallDisplayProfile::Public),
                "private" => Some(FirewallDisplayProfile::Private),
                "domain" | "domainauthenticated" => Some(FirewallDisplayProfile::Domain),
                _ => None,
            };
        }
    }
    let port = parsed_port.ok_or("unknownOriginalSnapshot")?;
    let profile = parsed_profile.ok_or("unknownOriginalSnapshot")?;
    Ok((port, profile))
}

/// Helper to build a canonical `OneShotFinalizeItem` from a managed Windows
/// system resource record, enforcing strict identifier allowlisting and NEVER
/// fabricating hardcoded defaults (`port: 22`, `profile: Public`, or stopping a
/// pre-existing running `sshd`) (DF-CLOSE-03 / R-06 / R-09).
pub fn finalize_item_from_record(
    record: &ManagedResourceRecord,
) -> BridgeResult<OneShotFinalizeItem> {
    if record.ownership == ResourceOwnership::ExternalManual {
        return Err("externalManualChange".into());
    }
    let action = match record.kind {
        ManagedResourceKind::FirewallRule => {
            if record.original_value != OriginalValue::Absent {
                return Err("unknownOriginalSnapshot".into());
            }
            let (port, profile) = parse_firewall_port_and_profile(&record.written_value)?;
            TargetFinalizeAction::RemoveManagedFirewallRule {
                rule_name: record.scope.clone(),
                port,
                profile,
            }
        }
        ManagedResourceKind::SshdServiceState => match record.original_value.canonical_str() {
            Some(v) if v.eq_ignore_ascii_case("stopped") => TargetFinalizeAction::StopSshdService {
                service_name: "sshd".to_owned(),
            },
            _ => return Err("unknownOriginalSnapshot".into()),
        },
        ManagedResourceKind::SshdStartupType => {
            let target_startup = match record.original_value.canonical_str() {
                Some(v) if v.eq_ignore_ascii_case("manual") => StartupDisplayType::Manual,
                Some(v) if v.eq_ignore_ascii_case("disabled") => StartupDisplayType::Disabled,
                Some(v) if v.eq_ignore_ascii_case("automatic") => StartupDisplayType::Automatic,
                _ => return Err("unknownOriginalSnapshot".into()),
            };
            TargetFinalizeAction::RestoreSshdStartupType {
                service_name: "sshd".to_owned(),
                target_startup,
            }
        }
        ManagedResourceKind::NetworkProfileCategory => {
            let target_category = match record.original_value.canonical_str() {
                Some(v) if v.eq_ignore_ascii_case("public") => NetworkDisplayCategory::Public,
                Some(v) if v.eq_ignore_ascii_case("private") => NetworkDisplayCategory::Private,
                Some(v) if v.to_ascii_lowercase().contains("domain") => {
                    NetworkDisplayCategory::DomainAuthenticated
                }
                _ => return Err("unknownOriginalSnapshot".into()),
            };
            TargetFinalizeAction::RestoreNetworkProfileCategory {
                interface_guid: record.scope.clone(),
                target_category,
            }
        }
        ManagedResourceKind::OpenSshServerInstall => {
            if record.original_value != OriginalValue::Absent {
                return Err("unknownOriginalSnapshot".into());
            }
            TargetFinalizeAction::UninstallOpenSshServer {
                capability_name: record.scope.clone(),
            }
        }
        _ => return Err("invalidRequest".into()),
    };
    action.validate()?;
    Ok(OneShotFinalizeItem {
        resource_id: record.resource_id.clone(),
        kind: record.kind,
        expected_written_checksum: if record.written_checksum.is_empty() {
            checksum_value(&record.written_value)
        } else {
            record.written_checksum.clone()
        },
        action,
        phase_rank: record.kind.restore_phase_rank(),
    })
}
