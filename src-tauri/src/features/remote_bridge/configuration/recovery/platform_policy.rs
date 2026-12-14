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

use super::model::{ManagedResourceKind, TargetPlatformKind};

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

/// Generates target-platform-specific manual recovery guidance when automatic
/// execution is unavailable or unverified (Requirement 9).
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
            "Run on Windows target (Admin): Set-NetConnectionProfile -InterfaceAlias '{safe_scope}' -NetworkCategory Public"
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::FirewallRule) => format!(
            "Run on Windows target (Admin): Remove-NetFirewallRule -DisplayName '{safe_scope}'"
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::SshdServiceState) => {
            "Run on Windows target (Admin): Stop-Service sshd".to_owned()
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::SshdStartupType) => {
            "Run on Windows target (Admin): Set-Service -Name sshd -StartupType Manual".to_owned()
        }
        (TargetPlatformKind::Windows, ManagedResourceKind::OpenSshServerInstall) => format!(
            "Run on Windows target (Admin): Remove-WindowsCapability -Online -Name '{safe_scope}'"
        ),
        (TargetPlatformKind::Windows, ManagedResourceKind::DedicatedAuthorizedKey) => format!(
            "Remove only the RouteSpan-tagged key entry for '{safe_scope}' from {}.",
            desc.authorized_keys_path_hint
                .unwrap_or("%USERPROFILE%\\.ssh\\authorized_keys")
        ),
        (TargetPlatformKind::Linux, ManagedResourceKind::DedicatedAuthorizedKey) => format!(
            "Remove only the RouteSpan-tagged key entry for '{safe_scope}' from {}.",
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
            "Verify and revert managed resource '{safe_scope}' manually on the {:?} target.",
            platform
        ),
    }
}
