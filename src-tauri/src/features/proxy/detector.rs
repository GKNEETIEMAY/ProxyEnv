use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use crate::error::Result;

use super::{
    listeners::{self, TcpListener},
    models::{Confidence, DetectionSource, ProxyCandidate, ProxyProtocol},
    probe, processes, system_proxy,
};

struct ClientRule {
    name: &'static str,
    icon: &'static str,
    frontends: &'static [&'static str],
    exclusive: &'static [&'static str],
    cores: &'static [&'static str],
}

const CLIENTS: &[ClientRule] = &[
    ClientRule {
        name: "Clash Verge Rev",
        icon: "clash-verge-rev",
        frontends: &["clash-verge.exe"],
        exclusive: &[
            "clash-verge-service.exe",
            "verge-mihomo.exe",
            "verge-mihomo-alpha.exe",
            "verge-mihomo-smart.exe",
        ],
        cores: &["mihomo.exe"],
    },
    ClientRule {
        name: "v2rayN",
        icon: "v2rayn",
        frontends: &["v2rayn.exe"],
        exclusive: &[],
        cores: &[
            "xray.exe",
            "sing-box.exe",
            "mihomo.exe",
            "mihomo-alpha.exe",
            "clash-meta.exe",
            "v2ray.exe",
            "hysteria.exe",
        ],
    },
    ClientRule {
        name: "FlClash",
        icon: "flclash",
        frontends: &["flclash.exe"],
        exclusive: &["flclashcore.exe"],
        cores: &["mihomo.exe"],
    },
    ClientRule {
        name: "Hiddify",
        icon: "hiddify",
        frontends: &["hiddify.exe", "hiddifynext.exe"],
        exclusive: &["hiddifycli.exe"],
        cores: &["sing-box.exe"],
    },
    ClientRule {
        name: "Clash Nyanpasu",
        icon: "clash-nyanpasu",
        frontends: &["clash-nyanpasu.exe"],
        exclusive: &[
            "clash-rs.exe",
            "nyanpasu-mihomo.exe",
            "nyanpasu-mihomo-alpha.exe",
        ],
        cores: &["mihomo.exe"],
    },
    ClientRule {
        name: "Clash Party",
        icon: "mihomo-party",
        frontends: &["clash party.exe", "clash-party.exe"],
        exclusive: &[],
        cores: &["mihomo.exe", "mihomo-alpha.exe", "mihomo-smart.exe"],
    },
    ClientRule {
        name: "Mihomo Party",
        icon: "mihomo-party",
        frontends: &["mihomo party.exe", "mihomo-party.exe"],
        exclusive: &[],
        cores: &["mihomo.exe", "mihomo-alpha.exe", "mihomo-smart.exe"],
    },
    ClientRule {
        name: "NekoBox",
        icon: "nekobox",
        frontends: &["nekobox.exe", "nekoray.exe"],
        exclusive: &["nekobox_core.exe", "nekoray_core.exe"],
        cores: &["sing-box.exe", "xray.exe"],
    },
    ClientRule {
        name: "Clash for Windows",
        icon: "clash-for-windows",
        frontends: &["clash for windows.exe"],
        exclusive: &[],
        cores: &["clash-win64.exe", "clash-win32.exe", "clash.exe"],
    },
    ClientRule {
        name: "GUI.for.Clash",
        icon: "gui-for-clash",
        frontends: &["gui.for.clash.exe"],
        exclusive: &[],
        cores: &["mihomo.exe", "mihomo-alpha.exe"],
    },
];

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn normalized_dir_hash(path: Option<&Path>) -> Option<String> {
    let dir = path.and_then(|p| {
        if p.extension().is_some() {
            p.parent()
        } else {
            Some(p)
        }
    })?;
    let normalized = dir
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    let trimmed = normalized.trim_end_matches('\\');
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("{:016x}", fnv1a_64(trimmed.as_bytes())))
}

fn client_category_slug(rule: &ClientRule) -> String {
    rule.name.to_ascii_lowercase().replace([' ', '.'], "-")
}

fn client_identity_key(rule: &ClientRule, install_path: Option<&Path>) -> Option<String> {
    let slug = client_category_slug(rule);
    normalized_dir_hash(install_path).map(|hash| format!("client:{slug}:{hash}"))
}

struct ClientAttribution {
    rule: &'static ClientRule,
    /// Present only when backed by strong verifiable attribution (exclusive binary with
    /// resolved path, parent-process chain with verified start time, or unambiguous install
    /// directory affinity). Weak path hints, path-less binaries, dual-stack fallbacks, and
    /// sole-frontend fallbacks leave this None so UI category grouping works without
    /// authorizing automatic recovery.
    trusted_identity: Option<String>,
}

fn dirs_related(core_dir: &Path, frontend_dir: &Path) -> bool {
    if core_dir == frontend_dir {
        return true;
    }
    // Common Windows client layout: <install>/clash-verge.exe and <install>/resources/sidecar/mihomo.exe
    core_dir
        .ancestors()
        .take(4)
        .any(|ancestor| ancestor == frontend_dir)
        || frontend_dir
            .ancestors()
            .take(3)
            .any(|ancestor| ancestor == core_dir)
}

fn identify_by_parent_chain<'a>(
    process: &'a processes::RunningProcess,
    processes: &'a HashMap<u32, processes::RunningProcess>,
) -> Option<(&'static ClientRule, Option<&'a Path>)> {
    let core_name = process.name.as_str();
    let mut visited = HashSet::from([process.pid]);
    let mut cursor = process.parent_pid;
    let mut child_start_time = process.start_time;
    for _ in 0..4 {
        let pid = cursor?;
        if !visited.insert(pid) {
            break;
        }
        let parent = processes.get(&pid)?;
        // Reject PID reuse: an ancestor cannot have started after its child process.
        if parent.start_time != 0 && child_start_time != 0 && parent.start_time > child_start_time {
            break;
        }
        let parent_name = parent.name.as_str();
        if let Some(rule) = CLIENTS.iter().find(|rule| {
            rule.cores.contains(&core_name)
                && (rule.frontends.contains(&parent_name) || rule.exclusive.contains(&parent_name))
        }) {
            let install_path = parent.exe_path.as_deref().or(process.exe_path.as_deref());
            return Some((rule, install_path));
        }
        child_start_time = parent.start_time;
        cursor = parent.parent_pid;
    }
    None
}

fn identify_by_exe_directory<'a>(
    process: &'a processes::RunningProcess,
    processes: &'a HashMap<u32, processes::RunningProcess>,
) -> Option<(&'static ClientRule, Option<&'a Path>)> {
    let core_dir = process.exe_path.as_deref().and_then(Path::parent)?;
    let core_name = process.name.as_str();
    let mut matched: Vec<(&'static ClientRule, &'a Path)> = Vec::new();
    for rule in CLIENTS
        .iter()
        .filter(|rule| rule.cores.contains(&core_name))
    {
        let related_dirs = processes
            .values()
            .filter(|other| {
                other.pid != process.pid
                    && (rule.frontends.contains(&other.name.as_str())
                        || rule.exclusive.contains(&other.name.as_str()))
            })
            .filter_map(|other| other.exe_path.as_deref().and_then(Path::parent))
            .filter(|dir| dirs_related(core_dir, dir))
            .collect::<Vec<_>>();
        if related_dirs.len() == 1 {
            matched.push((rule, related_dirs[0]));
        } else if related_dirs.len() > 1 {
            // Multiple distinct installs in the same category are ambiguous.
            return None;
        }
    }
    if matched.len() == 1 {
        Some((matched[0].0, Some(matched[0].1)))
    } else {
        None
    }
}

fn identify_by_path_hint<'a>(
    process: &'a processes::RunningProcess,
    running_names: &HashSet<&str>,
) -> Option<(&'static ClientRule, &'a Path)> {
    let path = process.exe_path.as_deref()?;
    let core_name = process.name.as_str();
    let segments = path
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .to_ascii_lowercase()
                .replace([' ', '_', '.'], "-")
        })
        .collect::<Vec<_>>();
    let matches = CLIENTS
        .iter()
        .filter(|rule| {
            rule.cores.contains(&core_name)
                && rule
                    .frontends
                    .iter()
                    .any(|name| running_names.contains(name))
                && {
                    let slug = rule.name.to_ascii_lowercase().replace([' ', '_', '.'], "-");
                    let icon = rule.icon;
                    segments
                        .iter()
                        .any(|seg| seg == &slug || seg == icon || seg.contains(&slug))
                }
        })
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        Some((matches[0], path))
    } else {
        None
    }
}

fn identify_process_attribution(
    process: Option<&processes::RunningProcess>,
    processes: &HashMap<u32, processes::RunningProcess>,
    running_names: &HashSet<&str>,
) -> Option<ClientAttribution> {
    let process = process?;
    let process_name = process.name.as_str();
    if let Some(rule) = CLIENTS.iter().find(|rule| {
        rule.frontends.contains(&process_name) || rule.exclusive.contains(&process_name)
    }) {
        return Some(ClientAttribution {
            rule,
            trusted_identity: client_identity_key(rule, process.exe_path.as_deref()),
        });
    }
    if let Some((rule, install_path)) = identify_by_parent_chain(process, processes) {
        return Some(ClientAttribution {
            rule,
            trusted_identity: client_identity_key(rule, install_path),
        });
    }
    if let Some((rule, install_path)) = identify_by_exe_directory(process, processes) {
        return Some(ClientAttribution {
            rule,
            trusted_identity: client_identity_key(rule, install_path),
        });
    }
    // Path substring hints stay UI-display-only and never grant strong auto-recovery identity.
    if let Some((rule, _path)) = identify_by_path_hint(process, running_names) {
        return Some(ClientAttribution {
            rule,
            trusted_identity: None,
        });
    }
    // Weak sole-frontend fallback: display category in UI, but do NOT issue trusted_identity.
    identify(Some(process_name), running_names).map(|rule| ClientAttribution {
        rule,
        trusted_identity: None,
    })
}

#[cfg(test)]
fn identify_process(
    process: Option<&processes::RunningProcess>,
    processes: &HashMap<u32, processes::RunningProcess>,
    running_names: &HashSet<&str>,
) -> Option<&'static ClientRule> {
    identify_process_attribution(process, processes, running_names).map(|attr| attr.rule)
}

fn identify(
    process_name: Option<&str>,
    running_names: &HashSet<&str>,
) -> Option<&'static ClientRule> {
    let process_name = process_name?;
    if let Some(rule) = CLIENTS.iter().find(|rule| {
        rule.frontends.contains(&process_name) || rule.exclusive.contains(&process_name)
    }) {
        return Some(rule);
    }
    let matches = CLIENTS
        .iter()
        .filter(|rule| {
            rule.cores.contains(&process_name)
                && rule
                    .frontends
                    .iter()
                    .any(|name| running_names.contains(name))
        })
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn owner<'a>(
    listener: &TcpListener,
    processes: &'a HashMap<u32, processes::RunningProcess>,
) -> Option<&'a processes::RunningProcess> {
    listener.pids.iter().find_map(|pid| processes.get(pid))
}

fn is_frontend_only(process_name: &str) -> bool {
    CLIENTS
        .iter()
        .any(|rule| rule.frontends.contains(&process_name))
        && !CLIENTS.iter().any(|rule| {
            rule.exclusive.contains(&process_name) || rule.cores.contains(&process_name)
        })
}

pub(crate) fn report_client_name(name: Option<&str>) -> Option<String> {
    crate::services::redaction::report_label(
        name,
        &CLIENTS.iter().map(|client| client.name).collect::<Vec<_>>(),
    )
}

pub fn detect() -> Result<Vec<ProxyCandidate>> {
    let processes = processes::enumerate();
    let running_names = processes
        .values()
        .map(|process| process.name.as_str())
        .collect::<HashSet<_>>();
    // Propagate listener enumeration failures so callers report stale/unknown state
    // instead of misinterpreting a scan failure as "zero proxy clients running".
    let listeners = listeners::enumerate()?;
    let system_observation = system_proxy::observe();
    let system_endpoint = system_observation.as_ref().map(|obs| &obs.endpoint);
    let system_is_pac = system_observation
        .as_ref()
        .is_some_and(|obs| obs.kind == system_proxy::SystemProxyKind::PacScript);
    let mut candidates = Vec::new();

    for listener in &listeners {
        let is_system = system_endpoint.is_some_and(|endpoint| {
            matches_system_endpoint(&listener.host, listener.port, endpoint)
        });
        let process = owner(listener, &processes);
        let attribution = identify_process_attribution(process, &processes, &running_names);
        let client = attribution.as_ref().map(|attr| attr.rule);
        if !is_system && process.is_some_and(|process| is_frontend_only(process.name.as_str())) {
            continue;
        }
        if !is_system && client.is_none() {
            continue;
        }
        let protocol = probe::protocol(&listener.host, listener.port);
        if !is_system && matches!(protocol, ProxyProtocol::Unknown) {
            continue;
        }
        let mut source = Vec::new();
        if is_system {
            source.push(DetectionSource::WindowsSystemProxy);
        }
        if process.is_some() {
            source.push(DetectionSource::ProcessListener);
        }
        if !matches!(protocol, ProxyProtocol::Unknown) {
            source.push(DetectionSource::ProtocolProbe);
        }
        let confidence = if is_system && system_is_pac && matches!(protocol, ProxyProtocol::Unknown)
        {
            Confidence::Low
        } else {
            match (is_system, client.is_some()) {
                (true, true) => Confidence::VeryHigh,
                (true, false) | (false, true) => Confidence::High,
                _ => Confidence::Medium,
            }
        };
        candidates.push(ProxyCandidate {
            id: format!(
                "{}:{}:{}:{:?}",
                listener.host,
                listener.port,
                process.map_or(0, |process| process.pid),
                protocol
            ),
            client_name: Some(client.map_or("其他代理", |client| client.name).into()),
            icon_key: Some(client.map_or("generic-proxy", |client| client.icon).into()),
            client_identity: attribution.and_then(|attr| attr.trusted_identity),
            instance_id: process.map(|process| format!("{}:{}", process.pid, process.start_time)),
            process_name: process.map(|process| process.name.clone()),
            pid: process.map(|process| process.pid),
            host: listener.host.clone(),
            port: listener.port,
            protocol,
            source,
            confidence,
            listening: true,
        });
    }

    if let Some(obs) = system_observation {
        let endpoint = obs.endpoint;
        let is_pac = obs.kind == system_proxy::SystemProxyKind::PacScript;
        if !candidates
            .iter()
            .any(|candidate| matches_system_endpoint(&candidate.host, candidate.port, &endpoint))
        {
            let listening = probe::listening(&endpoint.host, endpoint.port);
            let protocol = if listening {
                probe::protocol(&endpoint.host, endpoint.port)
            } else {
                ProxyProtocol::Unknown
            };
            // Dual-stack IPv6 sockets ([::]:port) accept 127.0.0.1:port on Windows while
            // netstat2 reports them only under IPv6. Inherit ownership from a unique same-port
            // listener only when the endpoint actually speaks a proxy protocol.
            let same_port = candidates
                .iter()
                .filter(|candidate| candidate.port == endpoint.port)
                .collect::<Vec<_>>();
            let dual_stack_peer =
                if same_port.len() == 1 && !matches!(protocol, ProxyProtocol::Unknown) {
                    Some(same_port[0].clone())
                } else {
                    None
                };

            let (
                client_name,
                icon_key,
                client_identity,
                instance_id,
                process_name,
                pid,
                identified,
            ) = if let Some(peer) = dual_stack_peer {
                let identified = peer.client_identity.is_some();
                (
                    peer.client_name,
                    peer.icon_key,
                    // Synthetic dual-stack system-proxy fallback preserves UI client grouping
                    // and deduplication without granting strong automatic-recovery identity.
                    None,
                    peer.instance_id,
                    peer.process_name,
                    peer.pid,
                    identified,
                )
            } else {
                let running_clients = CLIENTS
                    .iter()
                    .filter(|rule| {
                        rule.frontends
                            .iter()
                            .any(|name| running_names.contains(name))
                    })
                    .collect::<Vec<_>>();
                let client = if running_clients.len() == 1 {
                    Some(running_clients[0])
                } else {
                    None
                };
                (
                    Some(client.map_or("其他代理", |client| client.name).into()),
                    Some(client.map_or("generic-proxy", |client| client.icon).into()),
                    None,
                    None,
                    None,
                    None,
                    client.is_some(),
                )
            };

            let mut source = vec![DetectionSource::WindowsSystemProxy];
            if pid.is_some() {
                source.push(DetectionSource::ProcessListener);
            }
            if !matches!(protocol, ProxyProtocol::Unknown) {
                source.push(DetectionSource::ProtocolProbe);
            }

            let confidence = if is_pac && matches!(protocol, ProxyProtocol::Unknown) {
                Confidence::Low
            } else if identified {
                Confidence::VeryHigh
            } else {
                Confidence::High
            };

            candidates.push(ProxyCandidate {
                id: if let Some(pid) = pid {
                    format!("{}:{}:{}:{:?}", endpoint.host, endpoint.port, pid, protocol)
                } else {
                    format!("{}:{}", endpoint.host, endpoint.port)
                },
                client_name,
                icon_key,
                client_identity,
                instance_id,
                process_name,
                pid,
                host: endpoint.host,
                port: endpoint.port,
                protocol,
                source,
                confidence,
                listening,
            });
        }
    }

    candidates.sort_by(|a, b| candidate_priority(a).cmp(&candidate_priority(b)));
    Ok(candidates)
}

fn matches_system_endpoint(host: &str, port: u16, endpoint: &system_proxy::ProxyEndpoint) -> bool {
    // Both detector and system-proxy parser normalize wildcard/localhost hosts.
    host == endpoint.host && port == endpoint.port
}

fn candidate_priority(
    candidate: &ProxyCandidate,
) -> (u8, u8, u8, u8, bool, &str, u16, Option<u32>, &str) {
    let unavailable =
        u8::from(!candidate.listening || matches!(candidate.protocol, ProxyProtocol::Unknown));
    let system_proxy = u8::from(
        !candidate
            .source
            .iter()
            .any(|source| matches!(source, DetectionSource::WindowsSystemProxy)),
    );
    let protocol = match candidate.protocol {
        ProxyProtocol::Mixed => 0,
        ProxyProtocol::Http => 1,
        ProxyProtocol::Socks5 => 2,
        ProxyProtocol::Unknown => 3,
    };
    let confidence = match candidate.confidence {
        Confidence::VeryHigh => 0,
        Confidence::High => 1,
        Confidence::Medium => 2,
        Confidence::Low => 3,
    };
    (
        unavailable,
        system_proxy,
        protocol,
        confidence,
        candidate.host.contains(':'),
        &candidate.host,
        candidate.port,
        candidate.pid,
        &candidate.id,
    )
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    #[ignore = "requires a running local proxy client"]
    fn detects_running_local_proxy() {
        let candidates = detect().expect("proxy detection should complete");
        eprintln!(
            "detected {} proxy candidate(s), {} listening",
            candidates.len(),
            candidates
                .iter()
                .filter(|candidate| candidate.listening)
                .count()
        );
        assert!(
            candidates.iter().any(|candidate| candidate.listening),
            "expected at least one listening local proxy candidate"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(port: u16, protocol: ProxyProtocol, listening: bool) -> ProxyCandidate {
        ProxyCandidate {
            id: format!("127.0.0.1:{port}"),
            client_name: Some("test".into()),
            icon_key: Some("generic-proxy".into()),
            client_identity: None,
            instance_id: None,
            process_name: None,
            pid: None,
            host: "127.0.0.1".into(),
            port,
            protocol,
            source: vec![],
            confidence: Confidence::High,
            listening,
        }
    }

    #[test]
    fn active_http_proxy_beats_stale_system_endpoint() {
        let active = candidate(10809, ProxyProtocol::Http, true);
        let stale = candidate(7897, ProxyProtocol::Unknown, false);
        assert!(candidate_priority(&active) < candidate_priority(&stale));
    }

    #[test]
    fn http_proxy_beats_socks_when_both_are_active() {
        let http = candidate(10809, ProxyProtocol::Http, true);
        let socks = candidate(10808, ProxyProtocol::Socks5, true);
        assert!(candidate_priority(&http) < candidate_priority(&socks));
    }

    #[test]
    fn current_windows_proxy_beats_another_active_client() {
        let mut current = candidate(10809, ProxyProtocol::Http, true);
        current.source.push(DetectionSource::WindowsSystemProxy);
        current.confidence = Confidence::VeryHigh;
        let old_client = candidate(7897, ProxyProtocol::Mixed, true);
        assert!(candidate_priority(&current) < candidate_priority(&old_client));
    }

    #[test]
    fn unrecognized_system_listener_never_beats_a_verified_proxy() {
        let mut system = candidate(7897, ProxyProtocol::Unknown, true);
        system.source.push(DetectionSource::WindowsSystemProxy);
        system.confidence = Confidence::VeryHigh;
        let verified = candidate(10808, ProxyProtocol::Socks5, true);
        assert!(candidate_priority(&verified) < candidate_priority(&system));
    }

    #[test]
    fn equal_endpoints_prefer_ipv4_and_have_stable_port_order() {
        let ipv4 = candidate(10808, ProxyProtocol::Mixed, true);
        let mut ipv6 = ipv4.clone();
        ipv6.host = "::1".into();
        assert!(candidate_priority(&ipv4) < candidate_priority(&ipv6));
        assert!(
            candidate_priority(&ipv4)
                < candidate_priority(&candidate(10812, ProxyProtocol::Mixed, true))
        );
    }

    #[test]
    fn system_proxy_match_requires_host_and_port() {
        let system = system_proxy::ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: 10808,
        };
        assert!(matches_system_endpoint("127.0.0.1", 10808, &system));
        assert!(!matches_system_endpoint("::1", 10808, &system));
        assert!(!matches_system_endpoint("127.0.0.1", 10809, &system));
    }

    #[test]
    fn identifies_additional_mainstream_clients_by_frontend_and_core() {
        let clash_party = HashSet::from(["clash party.exe", "mihomo.exe"]);
        assert_eq!(
            identify(Some("mihomo.exe"), &clash_party).map(|client| client.name),
            Some("Clash Party")
        );
        assert_eq!(
            identify(Some("mihomo.exe"), &clash_party).map(|client| client.icon),
            Some("mihomo-party")
        );

        let mihomo_party = HashSet::from(["mihomo party.exe", "mihomo.exe"]);
        assert_eq!(
            identify(Some("mihomo.exe"), &mihomo_party).map(|client| (client.name, client.icon)),
            Some(("Mihomo Party", "mihomo-party"))
        );

        let nekobox = HashSet::from(["nekobox.exe", "sing-box.exe"]);
        assert_eq!(
            identify(Some("sing-box.exe"), &nekobox).map(|client| client.name),
            Some("NekoBox")
        );
        assert_eq!(
            identify(Some("sing-box.exe"), &nekobox).map(|client| client.icon),
            Some("nekobox")
        );

        let clash_for_windows = HashSet::from(["clash for windows.exe", "clash-win64.exe"]);
        assert_eq!(
            identify(Some("clash-win64.exe"), &clash_for_windows).map(|client| client.name),
            Some("Clash for Windows")
        );
        assert_eq!(
            identify(Some("clash-win64.exe"), &clash_for_windows).map(|client| client.icon),
            Some("clash-for-windows")
        );

        let gui_for_clash = HashSet::from(["gui.for.clash.exe"]);
        assert_eq!(
            identify(Some("gui.for.clash.exe"), &gui_for_clash).map(|client| client.icon),
            Some("gui-for-clash")
        );
    }

    #[test]
    fn disambiguates_shared_core_by_parent_chain_and_exe_directory() {
        use std::path::PathBuf;

        let mut processes = HashMap::new();
        processes.insert(
            10,
            processes::RunningProcess {
                pid: 10,
                name: "clash-verge.exe".into(),
                start_time: 100,
                parent_pid: None,
                exe_path: Some(PathBuf::from(r"C:\Apps\ClashVerge\clash-verge.exe")),
            },
        );
        processes.insert(
            20,
            processes::RunningProcess {
                pid: 20,
                name: "v2rayn.exe".into(),
                start_time: 101,
                parent_pid: None,
                exe_path: Some(PathBuf::from(r"C:\Apps\v2rayN\v2rayN.exe")),
            },
        );
        let child_mihomo = processes::RunningProcess {
            pid: 30,
            name: "mihomo.exe".into(),
            start_time: 102,
            parent_pid: Some(10),
            exe_path: None,
        };
        let dir_mihomo = processes::RunningProcess {
            pid: 31,
            name: "mihomo.exe".into(),
            start_time: 103,
            parent_pid: Some(999),
            exe_path: Some(PathBuf::from(r"C:\Apps\v2rayN\bin\mihomo\mihomo.exe")),
        };
        let ambiguous_mihomo = processes::RunningProcess {
            pid: 32,
            name: "mihomo.exe".into(),
            start_time: 104,
            parent_pid: Some(999),
            exe_path: Some(PathBuf::from(r"C:\Standalone\mihomo.exe")),
        };
        processes.insert(30, child_mihomo.clone());
        processes.insert(31, dir_mihomo.clone());
        processes.insert(32, ambiguous_mihomo.clone());
        let running = processes
            .values()
            .map(|p| p.name.as_str())
            .collect::<HashSet<_>>();

        // Parent chain disambiguates even when both Clash Verge and v2rayN run.
        let by_parent =
            identify_process_attribution(Some(&child_mihomo), &processes, &running).unwrap();
        assert_eq!(by_parent.rule.name, "Clash Verge Rev");
        assert!(by_parent
            .trusted_identity
            .as_deref()
            .is_some_and(|id| id.starts_with("client:clash-verge-rev:")));

        // Directory affinity disambiguates when parent is detached.
        let by_dir = identify_process_attribution(Some(&dir_mihomo), &processes, &running).unwrap();
        assert_eq!(by_dir.rule.name, "v2rayN");
        assert!(by_dir
            .trusted_identity
            .as_deref()
            .is_some_and(|id| id.starts_with("client:v2rayn:")));

        // Shared core without parent or directory affinity stays ambiguous (None).
        assert!(identify_process(Some(&ambiguous_mihomo), &processes, &running).is_none());

        // Detached core in AppData\<client> is disambiguated by path hint equally alongside Clash.
        let appdata_v2rayn = processes::RunningProcess {
            pid: 33,
            name: "mihomo.exe".into(),
            start_time: 105,
            parent_pid: Some(999),
            exe_path: Some(PathBuf::from(
                r"C:\Users\Dev\AppData\Roaming\v2rayN\bin\mihomo\mihomo.exe",
            )),
        };
        let by_path_hint =
            identify_process_attribution(Some(&appdata_v2rayn), &processes, &running).unwrap();
        assert_eq!(by_path_hint.rule.name, "v2rayN");
        // Path hints display the client category in UI without granting strong recovery identity.
        assert!(by_path_hint.trusted_identity.is_none());
        assert_ne!(by_dir.trusted_identity, by_path_hint.trusted_identity);

        // Path-less exclusive binaries keep UI display without a weak path-less recovery identity.
        let pathless_exclusive = processes::RunningProcess {
            pid: 34,
            name: "verge-mihomo.exe".into(),
            start_time: 105,
            parent_pid: None,
            exe_path: None,
        };
        let pathless_attr =
            identify_process_attribution(Some(&pathless_exclusive), &processes, &running).unwrap();
        assert_eq!(pathless_attr.rule.name, "Clash Verge Rev");
        assert!(pathless_attr.trusted_identity.is_none());

        // Reused parent PID (parent started AFTER child) must not establish parent-chain attribution.
        let mut reused_processes = processes.clone();
        reused_processes.insert(
            50,
            processes::RunningProcess {
                pid: 50,
                name: "clash-verge.exe".into(),
                start_time: 500,
                parent_pid: None,
                exe_path: Some(PathBuf::from(r"C:\Apps\ClashVerge\clash-verge.exe")),
            },
        );
        let older_child = processes::RunningProcess {
            pid: 51,
            name: "mihomo.exe".into(),
            start_time: 200,
            parent_pid: Some(50),
            exe_path: None,
        };
        assert!(identify_by_parent_chain(&older_child, &reused_processes).is_none());

        // Weak sole-frontend fallback displays the category in UI but does NOT grant trusted_identity.
        let mut solo_processes = HashMap::new();
        solo_processes.insert(
            20,
            processes::RunningProcess {
                pid: 20,
                name: "v2rayn.exe".into(),
                start_time: 101,
                parent_pid: None,
                exe_path: Some(PathBuf::from(r"C:\Apps\v2rayN\v2rayN.exe")),
            },
        );
        let detached_solo = processes::RunningProcess {
            pid: 40,
            name: "mihomo.exe".into(),
            start_time: 106,
            parent_pid: Some(999),
            exe_path: Some(PathBuf::from(r"C:\Standalone\mihomo.exe")),
        };
        solo_processes.insert(40, detached_solo.clone());
        let solo_names = solo_processes
            .values()
            .map(|p| p.name.as_str())
            .collect::<HashSet<_>>();
        let weak = identify_process_attribution(Some(&detached_solo), &solo_processes, &solo_names)
            .unwrap();
        assert_eq!(weak.rule.name, "v2rayN");
        assert!(weak.trusted_identity.is_none());
    }
}
