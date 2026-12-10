//! CC Switch service instance discovery, identity binding, loopback validation,
//! version compatibility verification, and monotonic observation tracking (D01–D03, D13).
//!
//! Architecture invariants:
//! - Single `CcServiceTracker` owned by `remote_bridge::Store` (no second tracker).
//! - All process/socket enumeration, binary metadata reading, and local HTTP
//!   health probes execute strictly OUTSIDE `remote_bridge::Store` lock.
//! - Monotonic `scan_seq` (ticket) + failure tombstones ensure late older scans
//!   never resurrect stopped, replaced, or incompatible services.
//! - Only true IPv4 loopback (`127.0.0.1`) listeners owned by a verified CC Switch
//!   binary running in `routing` mode with a contract-verified version can reach
//!   `CcDetectionState::Confirmed`. Wildcard (`0.0.0.0` / `::`), LAN, IPv6-only,
//!   foreign-port, spoofed-name, direct-mode, aggregation-mode, unknown-version,
//!   and ambiguous multi-instance states fail closed with explicit D13 error codes.

use super::{
    cc_compatibility::{
        self, CcCompatibilityStatus, CcContractCapabilities, CcContractId, CcHealthProbe,
        CcRouteMode,
    },
    cc_identity::{
        self, CcIdentityStatus, CcInstallKind, CcInstalledBinary, CcProcessIdentity,
        CcVersionSource, HostPlatform,
    },
    lock, port, BridgeResult,
};
#[cfg(test)]
use crate::features::proxy::listeners::TcpListener;
use crate::features::proxy::{
    listeners::{self, RawTcpListener},
    processes::{self, RunningProcess},
};
use serde::Serialize;
use std::{collections::HashMap, net::IpAddr};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcDetectionState {
    Confirmed,
    ListeningUnknown,
    NotDetected,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcServiceState {
    NotRunning,
    NotListening,
    Uncertain,
    Recognized,
    Unavailable,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CcObservationFreshness {
    Fresh,
    FailedTombstone,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CcInstanceCandidate {
    pub local_port: u16,
    pub instance_id: String,
    pub install_identity: String,
    pub install_kind: CcInstallKind,
    pub version: Option<String>,
    pub version_source: CcVersionSource,
    pub compatibility: CcCompatibilityStatus,
    pub contract_id: Option<CcContractId>,
    pub route_mode: CcRouteMode,
    pub healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct CcBoundInstance {
    pub local_port: u16,
    pub instance_id: String,
    pub install_identity: String,
    pub install_kind: CcInstallKind,
    pub pid: u32,
    pub start_time: u64,
    pub version: String,
    pub version_source: CcVersionSource,
    pub contract_id: CcContractId,
    pub route_mode: CcRouteMode,
    pub service_revision: u64,
    pub scan_seq: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CcDetection {
    pub state: CcDetectionState,
    pub local_port: u16,
    pub service: CcServiceState,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_source: Option<CcVersionSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<CcCompatibilityStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_id: Option<CcContractId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<CcContractCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_mode: Option<CcRouteMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_kind: Option<CcInstallKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<CcInstanceCandidate>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_platform: Option<HostPlatform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness: Option<CcObservationFreshness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_seq: Option<u64>,
}

impl Default for CcDetection {
    fn default() -> Self {
        Self {
            state: CcDetectionState::NotDetected,
            local_port: super::DEFAULT_CC_REMOTE_PORT,
            service: CcServiceState::NotRunning,
            revision: 0,
            version: None,
            version_source: None,
            compatibility: None,
            contract_id: None,
            capabilities: None,
            route_mode: None,
            instance_id: None,
            install_identity: None,
            install_kind: None,
            installed: None,
            candidate_count: None,
            candidates: None,
            error_code: None,
            host_platform: None,
            freshness: None,
            scan_seq: None,
        }
    }
}

impl CcDetection {
    fn at_requested_port(self, port: u16) -> Self {
        if self.local_port == port {
            return self;
        }
        // A newer discovery may publish a different endpoint while this exact
        // check was running. Its health is evidence only for its own port.
        Self {
            state: CcDetectionState::ListeningUnknown,
            local_port: port,
            service: CcServiceState::Uncertain,
            revision: self.revision,
            version: self.version,
            version_source: self.version_source,
            compatibility: None,
            contract_id: None,
            capabilities: None,
            route_mode: None,
            instance_id: None,
            install_identity: None,
            install_kind: None,
            installed: self.installed,
            candidate_count: self.candidate_count,
            candidates: self.candidates,
            error_code: Some("ccUnavailable".into()),
            host_platform: self.host_platform,
            freshness: self.freshness,
            scan_seq: self.scan_seq,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct CcServiceObservation {
    pub service: CcServiceState,
    pub local_port: u16,
    pub owner_pid: Option<u32>,
    pub owner_start_time: Option<u64>,
    pub observed_listener: bool,
    pub host_platform: HostPlatform,
    pub installed: bool,
    pub version: Option<String>,
    pub version_source: CcVersionSource,
    pub compatibility: Option<CcCompatibilityStatus>,
    pub contract_id: Option<CcContractId>,
    pub route_mode: CcRouteMode,
    pub instance_id: Option<String>,
    pub install_identity: Option<String>,
    pub install_kind: CcInstallKind,
    pub candidates: Vec<CcInstanceCandidate>,
    pub error_code: Option<String>,
    pub freshness: CcObservationFreshness,
}

impl CcServiceObservation {
    pub(in crate::features::remote_bridge) fn failed_tombstone(
        local_port: u16,
        host_platform: HostPlatform,
        error_code: impl Into<String>,
    ) -> Self {
        Self {
            service: CcServiceState::Unavailable,
            local_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: false,
            host_platform,
            installed: false,
            version: None,
            version_source: CcVersionSource::Unknown,
            compatibility: None,
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: None,
            install_kind: CcInstallKind::Unknown,
            candidates: Vec::new(),
            error_code: Some(error_code.into()),
            freshness: CcObservationFreshness::FailedTombstone,
        }
    }

    pub(in crate::features::remote_bridge) fn is_authorized_for_ai(&self) -> bool {
        self.freshness == CcObservationFreshness::Fresh
            && self.service == CcServiceState::Recognized
            && self.compatibility == Some(CcCompatibilityStatus::Compatible)
            && self.route_mode == CcRouteMode::Routing
            && self.contract_id.is_some()
            && self.instance_id.is_some()
            && self.install_identity.is_some()
            && self.error_code.is_none()
    }

    pub(in crate::features::remote_bridge) fn to_bound_instance(
        &self,
        service_revision: u64,
        scan_seq: u64,
    ) -> Option<CcBoundInstance> {
        if !self.is_authorized_for_ai() {
            return None;
        }
        Some(CcBoundInstance {
            local_port: self.local_port,
            instance_id: self.instance_id.clone()?,
            install_identity: self.install_identity.clone()?,
            install_kind: self.install_kind,
            pid: self.owner_pid?,
            start_time: self.owner_start_time?,
            version: self.version.clone()?,
            version_source: self.version_source,
            contract_id: self.contract_id?,
            route_mode: self.route_mode,
            service_revision,
            scan_seq,
        })
    }

    fn to_detection(&self, revision: u64, scan_seq: u64) -> CcDetection {
        let state = if self.is_authorized_for_ai() {
            CcDetectionState::Confirmed
        } else if self.observed_listener {
            CcDetectionState::ListeningUnknown
        } else {
            CcDetectionState::NotDetected
        };
        CcDetection {
            state,
            local_port: self.local_port,
            service: self.service,
            revision,
            version: self.version.clone(),
            version_source: Some(self.version_source),
            compatibility: self.compatibility,
            contract_id: self.contract_id,
            capabilities: self
                .contract_id
                .map(|id| cc_compatibility::contract_by_id(id).capabilities),
            route_mode: Some(self.route_mode),
            instance_id: self.instance_id.clone(),
            install_identity: self.install_identity.clone(),
            install_kind: Some(self.install_kind),
            installed: Some(self.installed),
            candidate_count: Some(self.candidates.len()),
            candidates: (!self.candidates.is_empty()).then(|| self.candidates.clone()),
            error_code: self.error_code.clone(),
            host_platform: Some(self.host_platform),
            freshness: Some(self.freshness),
            scan_seq: Some(scan_seq),
        }
    }
}

#[derive(Default)]
pub(in crate::features::remote_bridge) struct CcServiceTracker {
    next_ticket: u64,
    published_ticket: u64,
    revision: u64,
    last: Option<CcServiceObservation>,
}

impl CcServiceTracker {
    pub(in crate::features::remote_bridge) fn begin(&mut self) -> u64 {
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.next_ticket
    }

    pub(in crate::features::remote_bridge) fn publish(
        &mut self,
        ticket: u64,
        observed: CcServiceObservation,
    ) -> CcDetection {
        if ticket > self.published_ticket {
            if self.last.as_ref() != Some(&observed) {
                self.revision = self.revision.wrapping_add(1);
            }
            self.published_ticket = ticket;
            self.last = Some(observed);
        }
        let current = self
            .last
            .as_ref()
            .expect("tracker has observation after publish");
        current.to_detection(self.revision, self.published_ticket)
    }

    pub(in crate::features::remote_bridge) fn published_ticket(&self) -> u64 {
        self.published_ticket
    }

    pub(in crate::features::remote_bridge) fn current_observation(
        &self,
    ) -> Option<&CcServiceObservation> {
        self.last.as_ref()
    }
}

pub fn detect_cc(local_port: u16) -> BridgeResult<CcDetection> {
    check(local_port, false, None, None)
}

// Setup may discover a new port. Established tunnels keep the bound endpoint
// until explicit/controlled AI migration runs (D03 + D04).
pub fn discover_cc(preferred_port: u16) -> BridgeResult<CcDetection> {
    check(preferred_port, true, None, None)
}

pub(in crate::features::remote_bridge) fn discover_cc_for_migration(
    preferred_port: u16,
    preferred_install_identity: Option<&str>,
    preferred_instance_id: Option<&str>,
) -> BridgeResult<(CcDetection, CcServiceObservation, u64)> {
    port(preferred_port)?;
    let ticket = lock()?.cc_service.begin();
    let host = HostPlatform::current();
    let observed = observe_host(
        preferred_port,
        true,
        preferred_install_identity,
        preferred_instance_id,
    )
    .unwrap_or_else(|code| CcServiceObservation::failed_tombstone(preferred_port, host, code));
    let mut state = lock()?;
    let detection = state.cc_service.publish(ticket, observed.clone());
    state.cc_detected = detection.state == CcDetectionState::Confirmed;
    let applied_scan_seq = state.cc_service.published_ticket();
    Ok((detection, observed, applied_scan_seq))
}

fn check(
    preferred_port: u16,
    discover: bool,
    preferred_install_identity: Option<&str>,
    preferred_instance_id: Option<&str>,
) -> BridgeResult<CcDetection> {
    port(preferred_port)?;
    let ticket = lock()?.cc_service.begin();
    let host = HostPlatform::current();
    let observed = observe_host(
        preferred_port,
        discover,
        preferred_install_identity,
        preferred_instance_id,
    )
    .unwrap_or_else(|code| CcServiceObservation::failed_tombstone(preferred_port, host, code));
    let mut state = lock()?;
    let result = state.cc_service.publish(ticket, observed);
    state.cc_detected = result.state == CcDetectionState::Confirmed;
    Ok(if discover {
        result
    } else {
        result.at_requested_port(preferred_port)
    })
}

pub(super) fn verify_endpoint_for_connect(local_port: u16) -> BridgeResult<CcBoundInstance> {
    port(local_port)?;
    let ticket = lock()?.cc_service.begin();
    let host = HostPlatform::current();
    let observed = observe_host(local_port, false, None, None)
        .unwrap_or_else(|code| CcServiceObservation::failed_tombstone(local_port, host, code));
    let mut state = lock()?;
    let detection = state.cc_service.publish(ticket, observed.clone());
    state.cc_detected = detection.state == CcDetectionState::Confirmed;
    if let Some(bound) =
        observed.to_bound_instance(detection.revision, state.cc_service.published_ticket())
    {
        Ok(bound)
    } else {
        Err(observed
            .error_code
            .unwrap_or_else(|| "ccUnavailable".into()))
    }
}

fn observe_host(
    preferred_port: u16,
    discover: bool,
    preferred_install_identity: Option<&str>,
    preferred_instance_id: Option<&str>,
) -> BridgeResult<CcServiceObservation> {
    let host = HostPlatform::current();
    if !host.cc_discovery_supported() {
        return Ok(CcServiceObservation {
            service: CcServiceState::Unavailable,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: false,
            host_platform: host,
            installed: false,
            version: None,
            version_source: CcVersionSource::Unknown,
            compatibility: Some(CcCompatibilityStatus::UnsupportedPlatform),
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: None,
            install_kind: CcInstallKind::Unknown,
            candidates: Vec::new(),
            error_code: Some("ccHostPlatformUnsupported".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        });
    }
    let listeners = listeners::enumerate_raw().map_err(|_| "stateUnavailable")?;
    let processes = processes::enumerate();
    let installed = cc_identity::discover_installed_binary(host);
    let client = cc_compatibility::build_local_probe_client()?;
    Ok(observe_verified(
        host,
        &listeners,
        &processes,
        installed.as_ref(),
        preferred_port,
        discover,
        preferred_install_identity,
        preferred_instance_id,
        |process| cc_identity::verify_running_process(process, host),
        |port| cc_compatibility::probe_local_health(&client, port),
    ))
}

fn is_cc_switch(process: &RunningProcess) -> bool {
    cc_identity::is_cc_switch_process_name(&process.name)
}

#[cfg(test)]
fn owns_loopback(listener: &TcpListener, processes: &HashMap<u32, RunningProcess>) -> Option<u32> {
    if listener.host != "127.0.0.1" || listener.port < 1024 {
        return None;
    }
    let [pid] = *listener.pids.as_slice() else {
        return None;
    };
    processes.get(&pid).is_some_and(is_cc_switch).then_some(pid)
}

#[cfg(test)]
pub(super) fn cc_route_ports(
    listeners: &[TcpListener],
    processes: &HashMap<u32, RunningProcess>,
    preferred_port: u16,
) -> Vec<u16> {
    let mut ports: Vec<_> = listeners
        .iter()
        .filter(|listener| owns_loopback(listener, processes).is_some())
        .map(|listener| listener.port)
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports.sort_by_key(|candidate| (*candidate != preferred_port, *candidate));
    ports
}

#[cfg(test)]
pub(super) fn cc_route_healthy(client: &reqwest::blocking::Client, local_port: u16) -> bool {
    let probe = cc_compatibility::probe_local_health(client, local_port);
    probe.healthy && probe.mode == CcRouteMode::Routing
}

#[allow(clippy::too_many_arguments)]
pub(in crate::features::remote_bridge) fn observe_verified(
    host: HostPlatform,
    listeners: &[RawTcpListener],
    processes: &HashMap<u32, RunningProcess>,
    installed: Option<&CcInstalledBinary>,
    preferred_port: u16,
    discover: bool,
    preferred_install_identity: Option<&str>,
    preferred_instance_id: Option<&str>,
    mut verify_process: impl FnMut(&RunningProcess) -> CcProcessIdentity,
    mut probe_health: impl FnMut(u16) -> CcHealthProbe,
) -> CcServiceObservation {
    if !host.cc_discovery_supported() {
        return CcServiceObservation {
            service: CcServiceState::Unavailable,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: false,
            host_platform: host,
            installed: false,
            version: None,
            version_source: CcVersionSource::Unknown,
            compatibility: Some(CcCompatibilityStatus::UnsupportedPlatform),
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: None,
            install_kind: CcInstallKind::Unknown,
            candidates: Vec::new(),
            error_code: Some("ccHostPlatformUnsupported".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    // Verify all CC-named processes once per scan (avoiding redundant PE reads).
    let mut cc_identities: HashMap<u32, CcProcessIdentity> = HashMap::new();
    let mut has_verified_cc_process = false;
    let mut has_untrusted_cc_process = false;
    for (pid, process) in processes {
        if is_cc_switch(process) {
            let identity = verify_process(process);
            match identity.status {
                CcIdentityStatus::Verified | CcIdentityStatus::UnknownVersion => {
                    has_verified_cc_process = true;
                }
                CcIdentityStatus::UntrustedSource => {
                    has_untrusted_cc_process = true;
                }
                CcIdentityStatus::UnsupportedPlatform => {}
            }
            cc_identities.insert(*pid, identity);
        }
    }

    let mut ipv4_loopback_owned: Vec<(u16, &CcProcessIdentity)> = Vec::new();
    let mut non_loopback_cc_seen = false;
    let mut ipv6_only_cc_seen = false;
    let mut untrusted_cc_on_preferred = false;
    let mut foreign_on_preferred = false;
    let mut observed_any_on_preferred = false;

    for listener in listeners {
        if listener.port < 1024 {
            continue;
        }
        if listener.port == preferred_port {
            observed_any_on_preferred = true;
        }
        let [pid] = *listener.pids.as_slice() else {
            if listener.port == preferred_port {
                foreign_on_preferred = true;
            }
            continue;
        };
        let Some(identity) = cc_identities.get(&pid) else {
            if listener.port == preferred_port {
                foreign_on_preferred = true;
            }
            continue;
        };
        if identity.status == CcIdentityStatus::UntrustedSource {
            if listener.port == preferred_port {
                untrusted_cc_on_preferred = true;
            }
            continue;
        }
        if !matches!(
            identity.status,
            CcIdentityStatus::Verified | CcIdentityStatus::UnknownVersion
        ) {
            continue;
        }
        match listener.addr {
            IpAddr::V4(v4) if v4.is_loopback() => {
                if !ipv4_loopback_owned.iter().any(|(p, _)| *p == listener.port) {
                    ipv4_loopback_owned.push((listener.port, identity));
                }
            }
            IpAddr::V6(v6) if v6.is_loopback() => {
                ipv6_only_cc_seen = true;
            }
            // Wildcard `0.0.0.0`, `::`, or LAN IP is explicitly rejected (D03).
            _ => {
                non_loopback_cc_seen = true;
            }
        }
    }

    ipv4_loopback_owned.sort_by_key(|(p, _)| (*p != preferred_port, *p));

    let scoped: Vec<(u16, &CcProcessIdentity)> = ipv4_loopback_owned
        .into_iter()
        .filter(|(port, _)| discover || *port == preferred_port)
        .take(8)
        .collect();

    let mut candidates: Vec<CcInstanceCandidate> = Vec::new();
    let mut compatible_entries: Vec<(
        u16,
        &CcProcessIdentity,
        cc_compatibility::CcCompatibilityVerdict,
    )> = Vec::new();
    let mut first_rejected: Option<(
        u16,
        &CcProcessIdentity,
        cc_compatibility::CcCompatibilityVerdict,
    )> = None;

    for (cand_port, identity) in &scoped {
        let health = probe_health(*cand_port);
        let verdict = cc_compatibility::evaluate_compatibility(host, identity, health);
        if let (Some(instance_id), Some(install_identity)) = (
            identity.instance_id.as_ref(),
            identity.install_identity.as_ref(),
        ) {
            candidates.push(CcInstanceCandidate {
                local_port: *cand_port,
                instance_id: instance_id.clone(),
                install_identity: install_identity.clone(),
                install_kind: identity.install_kind,
                version: identity.version.clone(),
                version_source: identity.version_source,
                compatibility: verdict.status,
                contract_id: verdict.contract,
                route_mode: verdict.route_mode,
                healthy: health.healthy,
                error_code: verdict.error_code.map(str::to_owned),
            });
        }
        if verdict.status == CcCompatibilityStatus::Compatible {
            compatible_entries.push((*cand_port, *identity, verdict));
        } else if first_rejected.is_none() {
            first_rejected = Some((*cand_port, *identity, verdict));
        }
    }

    // Multi-instance selection policy (D03):
    // - If an explicit instance_id or install_identity was requested, match ONLY that.
    // - If exactly ONE compatible instance exists, select it.
    // - If >1 compatible instances exist without explicit selection, report
    //   `ccInstanceAmbiguous` and NEVER silently choose lowest port!
    let selected = if let Some(target_instance) = preferred_instance_id.filter(|s| !s.is_empty()) {
        compatible_entries
            .iter()
            .find(|(_, id, _)| id.instance_id.as_deref() == Some(target_instance))
            .copied()
    } else if let Some(target_install) = preferred_install_identity.filter(|s| !s.is_empty()) {
        let matching: Vec<_> = compatible_entries
            .iter()
            .filter(|(_, id, _)| id.install_identity.as_deref() == Some(target_install))
            .copied()
            .collect();
        if matching.len() == 1 {
            Some(matching[0])
        } else if matching.len() > 1 {
            return CcServiceObservation {
                service: CcServiceState::Uncertain,
                local_port: preferred_port,
                owner_pid: None,
                owner_start_time: None,
                observed_listener: true,
                host_platform: host,
                installed: true,
                version: matching[0].1.version.clone(),
                version_source: matching[0].1.version_source,
                compatibility: Some(CcCompatibilityStatus::Compatible),
                contract_id: None,
                route_mode: CcRouteMode::Routing,
                instance_id: None,
                install_identity: None,
                install_kind: matching[0].1.install_kind,
                candidates,
                error_code: Some("ccInstanceAmbiguous".into()),
                freshness: CcObservationFreshness::Fresh,
            };
        } else {
            None
        }
    } else if compatible_entries.len() == 1 {
        Some(compatible_entries[0])
    } else if compatible_entries.len() > 1 {
        return CcServiceObservation {
            service: CcServiceState::Uncertain,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: true,
            host_platform: host,
            installed: true,
            version: None,
            version_source: CcVersionSource::Unknown,
            compatibility: Some(CcCompatibilityStatus::Compatible),
            contract_id: None,
            route_mode: CcRouteMode::Routing,
            instance_id: None,
            install_identity: None,
            install_kind: CcInstallKind::Unknown,
            candidates,
            error_code: Some("ccInstanceAmbiguous".into()),
            freshness: CcObservationFreshness::Fresh,
        };
    } else {
        None
    };

    if let Some((cand_port, identity, verdict)) = selected {
        return CcServiceObservation {
            service: CcServiceState::Recognized,
            local_port: cand_port,
            owner_pid: Some(identity.pid),
            owner_start_time: Some(identity.start_time),
            observed_listener: true,
            host_platform: host,
            installed: true,
            version: identity.version.clone(),
            version_source: identity.version_source,
            compatibility: Some(verdict.status),
            contract_id: verdict.contract,
            route_mode: verdict.route_mode,
            instance_id: identity.instance_id.clone(),
            install_identity: identity.install_identity.clone(),
            install_kind: identity.install_kind,
            candidates,
            error_code: None,
            freshness: CcObservationFreshness::Fresh,
        };
    }

    // If a verified CC Switch loopback listener was found but rejected due to
    // version/mode/health, surface the exact diagnostic verdict & error code.
    if let Some((cand_port, identity, verdict)) = first_rejected {
        return CcServiceObservation {
            service: CcServiceState::Unavailable,
            local_port: cand_port,
            owner_pid: Some(identity.pid),
            owner_start_time: Some(identity.start_time),
            observed_listener: true,
            host_platform: host,
            installed: true,
            version: identity.version.clone(),
            version_source: identity.version_source,
            compatibility: Some(verdict.status),
            contract_id: verdict.contract,
            route_mode: verdict.route_mode,
            instance_id: identity.instance_id.clone(),
            install_identity: identity.install_identity.clone(),
            install_kind: identity.install_kind,
            candidates,
            error_code: verdict.error_code.map(str::to_owned),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    if untrusted_cc_on_preferred || (!has_verified_cc_process && has_untrusted_cc_process) {
        return CcServiceObservation {
            service: CcServiceState::Uncertain,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: observed_any_on_preferred,
            host_platform: host,
            installed: installed.is_some(),
            version: installed.and_then(|b| b.version.clone()),
            version_source: installed.map_or(CcVersionSource::Unknown, |b| b.version_source),
            compatibility: Some(CcCompatibilityStatus::UntrustedProcess),
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: installed.map(|b| b.install_identity.clone()),
            install_kind: installed.map_or(CcInstallKind::Unknown, |b| b.install_kind),
            candidates,
            error_code: Some("ccUntrustedProcess".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    if non_loopback_cc_seen {
        return CcServiceObservation {
            service: CcServiceState::Unavailable,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: true,
            host_platform: host,
            installed: true,
            version: installed.and_then(|b| b.version.clone()),
            version_source: installed.map_or(CcVersionSource::Unknown, |b| b.version_source),
            compatibility: None,
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: installed.map(|b| b.install_identity.clone()),
            install_kind: installed.map_or(CcInstallKind::Unknown, |b| b.install_kind),
            candidates,
            error_code: Some("ccNonLoopbackUnsupported".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    if ipv6_only_cc_seen {
        return CcServiceObservation {
            service: CcServiceState::Unavailable,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: true,
            host_platform: host,
            installed: true,
            version: installed.and_then(|b| b.version.clone()),
            version_source: installed.map_or(CcVersionSource::Unknown, |b| b.version_source),
            compatibility: None,
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: installed.map(|b| b.install_identity.clone()),
            install_kind: installed.map_or(CcInstallKind::Unknown, |b| b.install_kind),
            candidates,
            error_code: Some("ccIpv6Unsupported".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    if foreign_on_preferred || observed_any_on_preferred {
        return CcServiceObservation {
            service: CcServiceState::Uncertain,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: true,
            host_platform: host,
            installed: has_verified_cc_process || installed.is_some(),
            version: installed.and_then(|b| b.version.clone()),
            version_source: installed.map_or(CcVersionSource::Unknown, |b| b.version_source),
            compatibility: None,
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: installed.map(|b| b.install_identity.clone()),
            install_kind: installed.map_or(CcInstallKind::Unknown, |b| b.install_kind),
            candidates,
            error_code: Some("ccPortOccupied".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    if has_verified_cc_process {
        let first_running = cc_identities.values().find(|id| {
            matches!(
                id.status,
                CcIdentityStatus::Verified | CcIdentityStatus::UnknownVersion
            )
        });
        return CcServiceObservation {
            service: CcServiceState::NotListening,
            local_port: preferred_port,
            owner_pid: first_running.map(|id| id.pid),
            owner_start_time: first_running.map(|id| id.start_time),
            observed_listener: false,
            host_platform: host,
            installed: true,
            version: first_running.and_then(|id| id.version.clone()),
            version_source: first_running.map_or(CcVersionSource::Unknown, |id| id.version_source),
            compatibility: None,
            contract_id: None,
            route_mode: CcRouteMode::Direct,
            instance_id: first_running.and_then(|id| id.instance_id.clone()),
            install_identity: first_running.and_then(|id| id.install_identity.clone()),
            install_kind: first_running.map_or(CcInstallKind::Unknown, |id| id.install_kind),
            candidates,
            error_code: Some("ccUnavailable".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    if let Some(binary) = installed {
        return CcServiceObservation {
            service: CcServiceState::NotRunning,
            local_port: preferred_port,
            owner_pid: None,
            owner_start_time: None,
            observed_listener: false,
            host_platform: host,
            installed: true,
            version: binary.version.clone(),
            version_source: binary.version_source,
            compatibility: None,
            contract_id: None,
            route_mode: CcRouteMode::Unknown,
            instance_id: None,
            install_identity: Some(binary.install_identity.clone()),
            install_kind: binary.install_kind,
            candidates,
            error_code: Some("ccNotRunning".into()),
            freshness: CcObservationFreshness::FailedTombstone,
        };
    }

    CcServiceObservation {
        service: CcServiceState::NotRunning,
        local_port: preferred_port,
        owner_pid: None,
        owner_start_time: None,
        observed_listener: false,
        host_platform: host,
        installed: false,
        version: None,
        version_source: CcVersionSource::Unknown,
        compatibility: None,
        contract_id: None,
        route_mode: CcRouteMode::Unknown,
        instance_id: None,
        install_identity: None,
        install_kind: CcInstallKind::Unknown,
        candidates,
        error_code: Some("ccNotInstalled".into()),
        freshness: CcObservationFreshness::FailedTombstone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn verified_identity(
        pid: u32,
        start_time: u64,
        install_id: &str,
        version: &str,
    ) -> CcProcessIdentity {
        CcProcessIdentity {
            pid,
            start_time,
            install_identity: Some(install_id.into()),
            instance_id: Some(cc_identity::make_instance_id(install_id, pid, start_time)),
            install_kind: CcInstallKind::Installed,
            version: Some(version.into()),
            version_source: CcVersionSource::BinaryMetadata,
            status: CcIdentityStatus::Verified,
        }
    }

    fn cc_proc(pid: u32, start_time: u64) -> RunningProcess {
        RunningProcess {
            pid,
            name: "cc-switch.exe".into(),
            start_time,
            parent_pid: None,
            exe_path: Some(std::path::PathBuf::from(
                "C:\\Program Files\\CC Switch\\cc-switch.exe",
            )),
        }
    }

    fn v4_listener(port: u16, pid: u32) -> RawTcpListener {
        RawTcpListener {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            pids: vec![pid],
        }
    }

    #[test]
    fn d_t01_distinguishes_not_installed_installed_not_running_and_not_listening() {
        // Not installed & not running
        let not_installed = observe_verified(
            HostPlatform::Windows,
            &[],
            &HashMap::new(),
            None,
            15721,
            true,
            None,
            None,
            |_| unreachable!(),
            |_| CcHealthProbe::failed("ccHealthFailed"),
        );
        assert_eq!(not_installed.service, CcServiceState::NotRunning);
        assert!(!not_installed.installed);
        assert_eq!(not_installed.error_code.as_deref(), Some("ccNotInstalled"));

        // Installed on disk, not running
        let installed_bin = CcInstalledBinary {
            install_identity: "ccinst:1111".into(),
            install_kind: CcInstallKind::Installed,
            version: Some("4.0.51".into()),
            version_source: CcVersionSource::BinaryMetadata,
            status: CcIdentityStatus::Verified,
        };
        let not_running = observe_verified(
            HostPlatform::Windows,
            &[],
            &HashMap::new(),
            Some(&installed_bin),
            15721,
            true,
            None,
            None,
            |_| unreachable!(),
            |_| CcHealthProbe::failed("ccHealthFailed"),
        );
        assert_eq!(not_running.service, CcServiceState::NotRunning);
        assert!(not_running.installed);
        assert_eq!(not_running.version.as_deref(), Some("4.0.51"));
        assert_eq!(not_running.error_code.as_deref(), Some("ccNotRunning"));

        // Running process, service not listening (Direct mode / service stopped)
        let processes = HashMap::from([(10, cc_proc(10, 500))]);
        let not_listening = observe_verified(
            HostPlatform::Windows,
            &[],
            &processes,
            Some(&installed_bin),
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:1111", "4.0.51"),
            |_| CcHealthProbe::failed("ccHealthFailed"),
        );
        assert_eq!(not_listening.service, CcServiceState::NotListening);
        assert!(!not_listening.is_authorized_for_ai());
    }

    #[test]
    fn d_t03_and_d_t08_rejects_foreign_port_spoof_and_late_scan_resurrection() {
        let processes = HashMap::from([(1, cc_proc(1, 100)), (2, cc_proc(2, 200))]);
        // Foreign process occupying 15721 -> ccPortOccupied
        let occupied = observe_verified(
            HostPlatform::Windows,
            &[v4_listener(15721, 999)],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
            |_| CcHealthProbe::healthy_routing(),
        );
        assert_eq!(occupied.service, CcServiceState::Uncertain);
        assert_eq!(occupied.error_code.as_deref(), Some("ccPortOccupied"));

        // Spoofed same-name process -> ccUntrustedProcess
        let spoofed = observe_verified(
            HostPlatform::Windows,
            &[v4_listener(15721, 1)],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| CcProcessIdentity {
                pid: p.pid,
                start_time: p.start_time,
                install_identity: None,
                instance_id: None,
                install_kind: CcInstallKind::Unknown,
                version: None,
                version_source: CcVersionSource::Unknown,
                status: CcIdentityStatus::UntrustedSource,
            },
            |_| CcHealthProbe::healthy_routing(),
        );
        assert_eq!(spoofed.error_code.as_deref(), Some("ccUntrustedProcess"));
        assert!(!spoofed.is_authorized_for_ai());

        // Tracker revision + failure tombstone + late scan rejection (D-T08)
        let mut tracker = CcServiceTracker::default();
        let t1 = tracker.begin();
        let ok_obs = observe_verified(
            HostPlatform::Windows,
            &[v4_listener(15721, 1)],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
            |_| CcHealthProbe::healthy_routing(),
        );
        let ready = tracker.publish(t1, ok_obs.clone());
        assert_eq!(ready.state, CcDetectionState::Confirmed);
        assert_eq!(ready.version.as_deref(), Some("4.0.51"));
        assert_eq!(ready.contract_id, Some(CcContractId::V4_0_51));

        // Start a slow scan t2, then a newer failing scan t3 publishes a failure tombstone.
        let late_t2 = tracker.begin();
        let fail_t3 = tracker.begin();
        let failed = tracker.publish(
            fail_t3,
            CcServiceObservation::failed_tombstone(15721, HostPlatform::Windows, "ccHealthFailed"),
        );
        assert_eq!(failed.state, CcDetectionState::NotDetected);
        assert_eq!(
            failed.freshness,
            Some(CcObservationFreshness::FailedTombstone)
        );
        assert!(failed.revision > ready.revision);

        // Late t2 arrives with stale healthy snapshot -> MUST NOT resurrect!
        let after_late = tracker.publish(late_t2, ok_obs);
        assert_eq!(after_late.state, CcDetectionState::NotDetected);
        assert_eq!(after_late.revision, failed.revision);
        assert_eq!(
            after_late.freshness,
            Some(CcObservationFreshness::FailedTombstone)
        );

        // Exact check at different port returns ListeningUnknown / Uncertain.
        let moved_t4 = tracker.begin();
        let moved_obs = observe_verified(
            HostPlatform::Windows,
            &[v4_listener(15723, 2)],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
            |_| CcHealthProbe::healthy_routing(),
        );
        let moved = tracker.publish(moved_t4, moved_obs);
        assert_eq!(moved.local_port, 15723);
        assert_eq!(
            moved.at_requested_port(15721).state,
            CcDetectionState::ListeningUnknown
        );
    }

    #[test]
    fn d_t04_multiple_verified_instances_require_explicit_selection_and_never_guess() {
        let processes = HashMap::from([(1, cc_proc(1, 100)), (2, cc_proc(2, 200))]);
        let listeners = vec![v4_listener(15721, 1), v4_listener(15722, 2)];

        // Unselected discovery with two verified CC instances -> ccInstanceAmbiguous
        let ambiguous = observe_verified(
            HostPlatform::Windows,
            &listeners,
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| {
                if p.pid == 1 {
                    verified_identity(1, 100, "ccinst:first", "4.0.18")
                } else {
                    verified_identity(2, 200, "ccinst:second", "4.0.51")
                }
            },
            |_| CcHealthProbe::healthy_routing(),
        );
        assert_eq!(ambiguous.service, CcServiceState::Uncertain);
        assert_eq!(ambiguous.error_code.as_deref(), Some("ccInstanceAmbiguous"));
        assert_eq!(ambiguous.candidates.len(), 2);
        assert!(!ambiguous.is_authorized_for_ai());

        // Explicit install_identity picks ONLY the chosen instance
        let chosen = observe_verified(
            HostPlatform::Windows,
            &listeners,
            &processes,
            None,
            15721,
            true,
            Some("ccinst:second"),
            None,
            |p| {
                if p.pid == 1 {
                    verified_identity(1, 100, "ccinst:first", "4.0.18")
                } else {
                    verified_identity(2, 200, "ccinst:second", "4.0.51")
                }
            },
            |_| CcHealthProbe::healthy_routing(),
        );
        assert!(chosen.is_authorized_for_ai());
        assert_eq!(chosen.local_port, 15722);
        assert_eq!(chosen.install_identity.as_deref(), Some("ccinst:second"));
        assert_eq!(chosen.contract_id, Some(CcContractId::V4_0_51));
    }

    #[test]
    fn d_t07_rejects_wildcard_lan_ipv6_only_and_unsupported_host_platforms() {
        let processes = HashMap::from([(1, cc_proc(1, 100))]);
        // 0.0.0.0 wildcard MUST be rejected (not treated as 127.0.0.1)
        let wildcard = observe_verified(
            HostPlatform::Windows,
            &[RawTcpListener {
                addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                port: 15721,
                pids: vec![1],
            }],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
            |_| CcHealthProbe::healthy_routing(),
        );
        assert!(!wildcard.is_authorized_for_ai());
        assert_eq!(
            wildcard.error_code.as_deref(),
            Some("ccNonLoopbackUnsupported")
        );

        // LAN IP rejected
        let lan = observe_verified(
            HostPlatform::Windows,
            &[RawTcpListener {
                addr: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                port: 15721,
                pids: vec![1],
            }],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
            |_| CcHealthProbe::healthy_routing(),
        );
        assert!(!lan.is_authorized_for_ai());
        assert_eq!(lan.error_code.as_deref(), Some("ccNonLoopbackUnsupported"));

        // IPv6-only loopback explicitly rejected per support matrix
        let v6 = observe_verified(
            HostPlatform::Windows,
            &[RawTcpListener {
                addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
                port: 15721,
                pids: vec![1],
            }],
            &processes,
            None,
            15721,
            true,
            None,
            None,
            |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
            |_| CcHealthProbe::healthy_routing(),
        );
        assert!(!v6.is_authorized_for_ai());
        assert_eq!(v6.error_code.as_deref(), Some("ccIpv6Unsupported"));

        // Linux/macOS/Other host platforms explicitly return ccHostPlatformUnsupported
        for platform in [
            HostPlatform::Linux,
            HostPlatform::MacOs,
            HostPlatform::Other,
        ] {
            let unsupported = observe_verified(
                platform,
                &[v4_listener(15721, 1)],
                &processes,
                None,
                15721,
                true,
                None,
                None,
                |p| verified_identity(p.pid, p.start_time, "ccinst:a", "4.0.51"),
                |_| CcHealthProbe::healthy_routing(),
            );
            assert!(!unsupported.is_authorized_for_ai());
            assert_eq!(
                unsupported.error_code.as_deref(),
                Some("ccHostPlatformUnsupported")
            );
        }
    }
}
