//! Target-platform recovery policy, resource applicability, default retention,
//! risk classification, and platform-specific path/service metadata (FINAL-09 – FINAL-14).
//!
//! CRITICAL INVARIANT:
//! Every decision in this module dispatches STRICTLY on the **target device's
//! verified platform (`TargetPlatformKind`)** — NEVER on the host machine's
//! compile-time OS (`#[cfg(windows)]` / `#[cfg(unix)]`).
//!
//! - `Windows`: full Windows target applicability (OpenSSH Server, sshd,
//!   firewall rules, network category, authorized_keys, known_hosts, AI configs,
//!   skills, helper files); default partial-retain keeps `OpenSshServerInstall`
//!   and `HelperStaticFiles`.
//! - `Linux`: user-space bridge resources ONLY (`AiToolConfig`, `AiToolTemplate`,
//!   `ProjectedSkill`, `HelperStaticFiles`, `DedicatedAuthorizedKey`,
//!   `KnownHostsEntry`). Windows system-initialization resources are STRICTLY
//!   inapplicable and NEVER enter the Linux auto-restore queue.
//! - `MacOsReserved`: explicit reserved boundary — zero auto-executable
//!   resources; read-only / manual-only guard.
//! - `Unknown`: fail-closed for all target-side resources (only local client
//!   `KnownHostsEntry` may be staged during pre-connect host verification before
//!   the target platform is positively identified).

use super::model::{
    safe_display_scope, ManagedResourceKind, ManagedResourceRecord, OriginalValue,
    ResourceOwnership, TargetPlatformKind,
};

/// Target-platform resource paths, service/package/firewall mechanisms, and
/// applicability metadata supplied strictly by the target platform adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformDescriptor {
    pub platform: TargetPlatformKind,
    pub auto_execution_supported: bool,
    pub ssh_service_name: Option<&'static str>,
    pub package_manager: Option<&'static str>,
    pub firewall_mechanism: Option<&'static str>,
    pub authorized_keys_path_hint: Option<&'static str>,
    pub claude_config_path_hint: Option<&'static str>,
    pub codex_config_path_hint: Option<&'static str>,
}

const WINDOWS_APPLICABLE: &[ManagedResourceKind] = &[
    ManagedResourceKind::OpenSshServerInstall,
    ManagedResourceKind::SshdServiceState,
    ManagedResourceKind::SshdStartupType,
    ManagedResourceKind::FirewallRule,
    ManagedResourceKind::NetworkProfileCategory,
    ManagedResourceKind::KnownHostsEntry,
    ManagedResourceKind::DedicatedAuthorizedKey,
    ManagedResourceKind::HelperStaticFiles,
    ManagedResourceKind::AiToolConfig,
    ManagedResourceKind::AiToolTemplate,
    ManagedResourceKind::ProjectedSkill,
];

const LINUX_APPLICABLE: &[ManagedResourceKind] = &[
    ManagedResourceKind::KnownHostsEntry,
    ManagedResourceKind::DedicatedAuthorizedKey,
    ManagedResourceKind::HelperStaticFiles,
    ManagedResourceKind::AiToolConfig,
    ManagedResourceKind::AiToolTemplate,
    ManagedResourceKind::ProjectedSkill,
];

const WINDOWS_DEFAULT_RETAIN: &[ManagedResourceKind] = &[
    ManagedResourceKind::OpenSshServerInstall,
    ManagedResourceKind::HelperStaticFiles,
];

const LINUX_DEFAULT_RETAIN: &[ManagedResourceKind] = &[
    ManagedResourceKind::ProjectedSkill,
    ManagedResourceKind::HelperStaticFiles,
];

/// Returns static target-platform descriptors (paths, service names, package
/// & firewall mechanisms) strictly by target OS, never by host OS.
pub fn descriptor_for_platform(platform: TargetPlatformKind) -> PlatformDescriptor {
    match platform {
        TargetPlatformKind::Windows => PlatformDescriptor {
            platform,
            auto_execution_supported: true,
            ssh_service_name: Some("sshd"),
            package_manager: Some("Add-WindowsCapability (OpenSSH.Server)"),
            firewall_mechanism: Some("NetFirewallRule"),
            authorized_keys_path_hint: Some("%USERPROFILE%\\.ssh\\authorized_keys"),
            claude_config_path_hint: Some("%USERPROFILE%\\.claude\\settings.json"),
            codex_config_path_hint: Some("%USERPROFILE%\\.codex\\config.toml"),
        },
        TargetPlatformKind::Linux => PlatformDescriptor {
            platform,
            auto_execution_supported: true,
            ssh_service_name: Some("sshd (systemd)"),
            package_manager: Some("distro-package-manager"),
            firewall_mechanism: Some("ufw/firewalld/nftables"),
            authorized_keys_path_hint: Some("~/.ssh/authorized_keys"),
            claude_config_path_hint: Some("~/.claude/settings.json"),
            codex_config_path_hint: Some("~/.codex/config.toml"),
        },
        TargetPlatformKind::MacOsReserved => PlatformDescriptor {
            platform,
            auto_execution_supported: false,
            ssh_service_name: Some("com.openssh.sshd (launchd, reserved)"),
            package_manager: None,
            firewall_mechanism: Some("pf (reserved)"),
            authorized_keys_path_hint: Some("~/.ssh/authorized_keys"),
            claude_config_path_hint: Some("~/.claude/settings.json"),
            codex_config_path_hint: Some("~/.codex/config.toml"),
        },
        TargetPlatformKind::Unknown => PlatformDescriptor {
            platform,
            auto_execution_supported: false,
            ssh_service_name: None,
            package_manager: None,
            firewall_mechanism: None,
            authorized_keys_path_hint: None,
            claude_config_path_hint: None,
            codex_config_path_hint: None,
        },
    }
}

/// Returns whether `kind` is permitted to be registered and auto-restored on a
/// device of `platform` (FINAL-09 / FINAL-10).
pub fn is_kind_applicable_for_execution(
    platform: TargetPlatformKind,
    kind: ManagedResourceKind,
) -> bool {
    match platform {
        TargetPlatformKind::Windows => WINDOWS_APPLICABLE.contains(&kind),
        TargetPlatformKind::Linux => LINUX_APPLICABLE.contains(&kind),
        TargetPlatformKind::MacOsReserved => false,
        // Local client `known_hosts` removal only targets the local host file,
        // never an unverified remote OS; all remote target-side resources are
        // strictly blocked when target platform is Unknown.
        TargetPlatformKind::Unknown => kind == ManagedResourceKind::KnownHostsEntry,
    }
}

/// Returns whether `kind` may be registered in `RecoveryJournal::record_intent`
/// for `platform`. Rejects `MacOsReserved` and cross-platform injections (e.g.
/// Windows OpenSSH/firewall/network kinds on Linux).
pub fn is_kind_allowed_for_registration(
    platform: TargetPlatformKind,
    kind: ManagedResourceKind,
) -> bool {
    is_kind_applicable_for_execution(platform, kind)
}

/// Returns whether a Windows-exclusive system initialization resource kind is
/// being referenced. Used for strict cross-platform audit guards.
#[cfg(test)]
pub fn is_windows_system_only_kind(kind: ManagedResourceKind) -> bool {
    matches!(
        kind,
        ManagedResourceKind::OpenSshServerInstall
            | ManagedResourceKind::SshdServiceState
            | ManagedResourceKind::SshdStartupType
            | ManagedResourceKind::FirewallRule
            | ManagedResourceKind::NetworkProfileCategory
    )
}

/// Target-platform default retained resource kinds in Partial Restore mode.
pub fn default_retain_kinds_for_platform(platform: TargetPlatformKind) -> Vec<ManagedResourceKind> {
    match platform {
        TargetPlatformKind::Windows => WINDOWS_DEFAULT_RETAIN.to_vec(),
        TargetPlatformKind::Linux => LINUX_DEFAULT_RETAIN.to_vec(),
        TargetPlatformKind::MacOsReserved | TargetPlatformKind::Unknown => Vec::new(),
    }
}

/// Returns whether restoring `kind` on `platform` may interrupt active SSH or
/// Remote Desktop access (Requirement 8: ONLY warn when actual restoration of
/// that resource on that target platform carries remote-access cut risk).
pub fn can_interrupt_ssh(platform: TargetPlatformKind, kind: ManagedResourceKind) -> bool {
    match platform {
        TargetPlatformKind::Windows => matches!(
            kind,
            ManagedResourceKind::OpenSshServerInstall
                | ManagedResourceKind::SshdServiceState
                | ManagedResourceKind::SshdStartupType
                | ManagedResourceKind::FirewallRule
                | ManagedResourceKind::NetworkProfileCategory
        ),
        TargetPlatformKind::Linux => matches!(
            kind,
            ManagedResourceKind::OpenSshServerInstall
                | ManagedResourceKind::SshdServiceState
                | ManagedResourceKind::SshdStartupType
                | ManagedResourceKind::FirewallRule
        ),
        TargetPlatformKind::MacOsReserved | TargetPlatformKind::Unknown => false,
    }
}

pub fn can_interrupt_remote_desktop(
    platform: TargetPlatformKind,
    kind: ManagedResourceKind,
) -> bool {
    match platform {
        TargetPlatformKind::Windows => matches!(
            kind,
            ManagedResourceKind::NetworkProfileCategory | ManagedResourceKind::FirewallRule
        ),
        TargetPlatformKind::Linux
        | TargetPlatformKind::MacOsReserved
        | TargetPlatformKind::Unknown => false,
    }
}

/// Generates target-platform-specific, **original-value-aware** manual recovery
/// guidance (DF-CLOSE-03 / R-09).
///
/// Safety invariants:
/// - NEVER hardcodes `-NetworkCategory Public`, `Stop-Service sshd`, or
///   `-StartupType Manual` when the true pre-session `original_value` differs
///   or is `Unknown` / `ExternalManual`.
/// - Outputs concrete revert commands ONLY when `original_value` is proven
///   (`Known(val)` or `Absent`) AND ownership is RouteSpan-managed.
/// - Otherwise outputs read-only inspection commands so the operator inspects
///   the device safely without breaking an already-configured host.
pub fn manual_guidance_for_record(
    platform: TargetPlatformKind,
    record: &ManagedResourceRecord,
) -> String {
    let safe_scope = safe_display_scope(record.kind, &record.scope);
    let desc = descriptor_for_platform(platform);
    let is_managed = record.ownership != ResourceOwnership::ExternalManual;
    match (platform, record.kind) {
        (TargetPlatformKind::MacOsReserved, _) => format!(
            "macOS target recovery is currently reserved; manually inspect '{safe_scope}' on the macOS host."
        ),
        (TargetPlatformKind::Unknown, _) => format!(
            "Target platform could not be verified; reconnect to confirm OS before modifying '{safe_scope}'."
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::NetworkProfileCategory) => {
            if is_managed {
                match record.original_value.canonical_str() {
                    Some(v) if v.eq_ignore_ascii_case("public") => format!(
                        "Run on Windows target (Admin): Set-NetConnectionProfile -InterfaceAlias '{safe_scope}' -NetworkCategory Public"
                    ),
                    Some(v) if v.eq_ignore_ascii_case("private") => format!(
                        "Run on Windows target (Admin): Set-NetConnectionProfile -InterfaceAlias '{safe_scope}' -NetworkCategory Private"
                    ),
                    Some(v) if v.to_ascii_lowercase().contains("domain") => format!(
                        "Inspect domain network profile on Windows target (Admin): Get-NetConnectionProfile -InterfaceAlias '{safe_scope}' (DomainAuthenticated profiles are managed by Active Directory; do not force Public)."
                    ),
                    _ => format!(
                        "Original network profile category for '{safe_scope}' is unknown; inspect read-only on Windows target: Get-NetConnectionProfile"
                    ),
                }
            } else {
                format!(
                    "Network profile for '{safe_scope}' is externally managed; inspect read-only on Windows target: Get-NetConnectionProfile"
                )
            }
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::FirewallRule) => {
            if is_managed
                && record.original_value == OriginalValue::Absent
                && record.scope.starts_with("RouteSpan-")
            {
                format!(
                    "Run on Windows target (Admin): Remove-NetFirewallRule -DisplayName '{safe_scope}'"
                )
            } else {
                format!(
                    "Inspect firewall rules read-only on Windows target before making changes: Get-NetFirewallRule -DisplayName '{safe_scope}'"
                )
            }
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::SshdServiceState) => {
            if is_managed {
                match record.original_value.canonical_str() {
                    Some(v) if v.eq_ignore_ascii_case("stopped") => {
                        "Run on Windows target (Admin): Stop-Service sshd".to_owned()
                    }
                    Some(v) if v.eq_ignore_ascii_case("running") => {
                        "sshd was already Running before RouteSpan; inspect read-only on Windows target (do not stop it): Get-Service sshd".to_owned()
                    }
                    _ => {
                        "Original sshd service state is unknown; inspect read-only on Windows target: Get-Service sshd".to_owned()
                    }
                }
            } else {
                "sshd service is externally managed; inspect read-only on Windows target: Get-Service sshd".to_owned()
            }
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::SshdStartupType) => {
            if is_managed {
                match record.original_value.canonical_str() {
                    Some(v) if v.eq_ignore_ascii_case("manual") => {
                        "Run on Windows target (Admin): Set-Service -Name sshd -StartupType Manual"
                            .to_owned()
                    }
                    Some(v) if v.eq_ignore_ascii_case("disabled") => {
                        "Run on Windows target (Admin): Set-Service -Name sshd -StartupType Disabled"
                            .to_owned()
                    }
                    Some(v) if v.eq_ignore_ascii_case("automatic") => {
                        "Run on Windows target (Admin): Set-Service -Name sshd -StartupType Automatic"
                            .to_owned()
                    }
                    _ => {
                        "Original sshd startup type is unknown; inspect read-only on Windows target: Get-Service sshd | Select-Object Name,StartType,Status".to_owned()
                    }
                }
            } else {
                "sshd startup type is externally managed; inspect read-only on Windows target: Get-Service sshd | Select-Object Name,StartType,Status".to_owned()
            }
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::OpenSshServerInstall) => {
            if is_managed && record.original_value == OriginalValue::Absent {
                format!(
                    "Run on Windows target (Admin): Remove-WindowsCapability -Online -Name '{safe_scope}'"
                )
            } else {
                "OpenSSH Server was pre-installed or baseline is unknown; inspect read-only on Windows target (do not uninstall): Get-WindowsCapability -Online -Name 'OpenSSH.Server*'".to_owned()
            }
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::DedicatedAuthorizedKey) => {
            if is_managed && record.original_value == OriginalValue::Absent {
                format!(
                    "Remove only the RouteSpan-tagged key entry for '{safe_scope}' from {}.",
                    desc.authorized_keys_path_hint
                        .unwrap_or("%USERPROFILE%\\.ssh\\authorized_keys")
                )
            } else {
                format!(
                    "Inspect {} read-only; do not delete pre-existing SSH keys.",
                    desc.authorized_keys_path_hint
                        .unwrap_or("%USERPROFILE%\\.ssh\\authorized_keys")
                )
            }
        }
        (TargetPlatformKind::Linux, ManagedResourceKind::DedicatedAuthorizedKey) => {
            if is_managed && record.original_value == OriginalValue::Absent {
                format!(
                    "Remove only the RouteSpan-tagged key entry for '{safe_scope}' from {}.",
                    desc.authorized_keys_path_hint
                        .unwrap_or("~/.ssh/authorized_keys")
                )
            } else {
                format!(
                    "Inspect {} read-only; do not delete pre-existing SSH keys.",
                    desc.authorized_keys_path_hint
                        .unwrap_or("~/.ssh/authorized_keys")
                )
            }
        }
        (TargetPlatformKind::Linux, ManagedResourceKind::AiToolConfig) => format!(
            "Reconnect to the Linux target to verify and restore '{safe_scope}' from its RouteSpan backup."
        ),
        (TargetPlatformKind::Linux, ManagedResourceKind::ProjectedSkill) => format!(
            "Reconnect to the Linux target to remove projected skill '{safe_scope}'."
        ),
        (_, ManagedResourceKind::KnownHostsEntry) => format!(
            "Remove only the RouteSpan-added host key entry '{safe_scope}' from local ~/.ssh/known_hosts."
        ),
        _ => format!(
            "Inspect managed resource '{safe_scope}' read-only on the {:?} target before modifying.",
            platform
        ),
    }
}

/// Safe fallback guidance when only `(platform, kind, safe_scope)` is known
/// (NEVER emits destructive Windows commands without a proven original snapshot!).
#[allow(dead_code)]
pub fn default_manual_guidance(
    platform: TargetPlatformKind,
    kind: ManagedResourceKind,
    safe_scope: &str,
) -> String {
    let desc = descriptor_for_platform(platform);
    match (platform, kind) {
        (TargetPlatformKind::MacOsReserved, _) => format!(
            "macOS target recovery is currently reserved; manually inspect '{safe_scope}' on the macOS host."
        ),
        (TargetPlatformKind::Unknown, _) => format!(
            "Target platform could not be verified; reconnect to confirm OS before modifying '{safe_scope}'."
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::NetworkProfileCategory) => format!(
            "Inspect network profile read-only on Windows target: Get-NetConnectionProfile -InterfaceAlias '{safe_scope}'"
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::FirewallRule) => format!(
            "Inspect RouteSpan firewall rule read-only on Windows target: Get-NetFirewallRule -DisplayName '{safe_scope}'"
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::SshdServiceState) => {
            "Inspect sshd service read-only on Windows target: Get-Service sshd".to_owned()
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::SshdStartupType) => {
            "Inspect sshd startup type read-only on Windows target: Get-Service sshd | Select-Object Name,StartType,Status".to_owned()
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::OpenSshServerInstall) => {
            "Inspect OpenSSH Server capability read-only on Windows target: Get-WindowsCapability -Online -Name 'OpenSSH.Server*'".to_owned()
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::DedicatedAuthorizedKey) => format!(
            "Inspect or remove only the RouteSpan-tagged key entry for '{safe_scope}' in {}.",
            desc.authorized_keys_path_hint
                .unwrap_or("%USERPROFILE%\\.ssh\\authorized_keys")
        ),
        (TargetPlatformKind::Linux, ManagedResourceKind::DedicatedAuthorizedKey) => format!(
            "Inspect or remove only the RouteSpan-tagged key entry for '{safe_scope}' in {}.",
            desc.authorized_keys_path_hint
                .unwrap_or("~/.ssh/authorized_keys")
        ),
        (TargetPlatformKind::Linux, ManagedResourceKind::AiToolConfig) => format!(
            "Reconnect to the Linux target to verify and restore '{safe_scope}' from its RouteSpan backup."
        ),
        (TargetPlatformKind::Linux, ManagedResourceKind::ProjectedSkill) => format!(
            "Reconnect to the Linux target to remove projected skill '{safe_scope}'."
        ),
        (_, ManagedResourceKind::KnownHostsEntry) => format!(
            "Remove only the RouteSpan-added host key entry '{safe_scope}' from local ~/.ssh/known_hosts."
        ),
        _ => format!(
            "Inspect managed resource '{safe_scope}' read-only on the {:?} target before modifying.",
            platform
        ),
    }
}
