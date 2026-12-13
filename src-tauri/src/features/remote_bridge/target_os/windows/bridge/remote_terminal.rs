//! Real remote Windows managed terminal (CMD, Windows PowerShell 5.1, PowerShell 7)
//! and child-scoped proxy environment injection (C07 + C08).
//!
//! Security & isolation invariants:
//! - Only accepts a `VerifiedRemoteEndpoint` minted by `transport.rs` after
//!   listener & forwarded-receipt verification (compile-time isolated from
//!   local proxy endpoints and `LocalRelayToolEndpoint`).
//! - Never writes `setx`, registry, WinHTTP, system proxy, Git config, or
//!   PowerShell profiles; proxy variables exist strictly inside the spawned
//!   remote shell process and its descendants.
//! - Requires independent authority shell supervision registration before
//!   reporting readiness, and never claims cleanup complete if remote
//!   supervision termination cannot be proven.
//! - Terminal launch failure or closure never tears down a healthy network
//!   forwarding lane.

use super::{
    authority::{AuthorityClient, ShellSupervisionReceipt},
    safety::{
        owned_process::{CloseReport, OwnedProcess},
        policy::ReviewScope,
    },
};
#[cfg(test)]
use crate::features::remote_bridge::base64_bytes;
use crate::features::{
    proxy::ProxyProtocol,
    remote_bridge::{
        target_os::{windows::WindowsShell, WindowsTerminalState},
        BridgeResult,
    },
};

/// C-R04 production capability gate: Windows managed remote terminal stays
/// explicitly blocked (`BLOCKED_IMPLEMENTATION` + `BLOCKED_APPROVAL`) until
/// interactive remote SSH PTY I/O and target-user Win32 Job supervision share
/// one verifiable process tree under the target SSH account identity.
pub(in crate::features::remote_bridge) const WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE: bool =
    false;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Production remote endpoint issued ONLY after complete Windows listener +
/// forwarded-receipt verification for one specific session generation.
/// Cannot be constructed from IPC, local proxy snapshots, or AI tool endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::features::remote_bridge) struct VerifiedRemoteEndpoint {
    generation: u64,
    remote_port: u16,
    protocol: ProxyProtocol,
}

impl VerifiedRemoteEndpoint {
    pub(super) fn issue(
        generation: u64,
        remote_port: u16,
        protocol: ProxyProtocol,
    ) -> BridgeResult<Self> {
        if remote_port < 1024 || protocol == ProxyProtocol::Unknown {
            return Err("invalidPort".into());
        }
        Ok(Self {
            generation,
            remote_port,
            protocol,
        })
    }

    pub(in crate::features::remote_bridge) fn generation(&self) -> u64 {
        self.generation
    }

    pub(in crate::features::remote_bridge) fn remote_port(&self) -> u16 {
        self.remote_port
    }

    pub(in crate::features::remote_bridge) fn protocol(&self) -> ProxyProtocol {
        self.protocol
    }
}

/// Supported native Windows remote shells for managed terminal launch (C07).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RemoteWindowsShell {
    Cmd,
    WindowsPowerShell51,
    PowerShell7,
}

impl RemoteWindowsShell {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cmd => "cmd",
            Self::WindowsPowerShell51 => "powershell51",
            Self::PowerShell7 => "pwsh7",
        }
    }

    pub fn from_detected(shell: WindowsShell) -> Self {
        match shell {
            WindowsShell::Cmd => Self::Cmd,
            WindowsShell::PowerShell => Self::WindowsPowerShell51,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "cmd" => Some(Self::Cmd),
            "powershell51" | "powershell" | "windowspowershell51" => {
                Some(Self::WindowsPowerShell51)
            }
            "pwsh7" | "pwsh" | "powershell7" => Some(Self::PowerShell7),
            _ => None,
        }
    }
}

/// Exact child-scoped proxy environment mapping derived from a
/// `VerifiedRemoteEndpoint` (mirrors `ProcessEnvironment::prepare` rules).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RemoteProxyEnvPlan {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub all_proxy: Option<String>,
    pub required_no_proxy: [&'static str; 3],
}

impl RemoteProxyEnvPlan {
    pub(super) fn from_verified(endpoint: &VerifiedRemoteEndpoint) -> Self {
        let authority = format!("127.0.0.1:{}", endpoint.remote_port);
        let http = matches!(
            endpoint.protocol,
            ProxyProtocol::Http | ProxyProtocol::Mixed
        )
        .then(|| format!("http://{authority}"));
        let all = matches!(
            endpoint.protocol,
            ProxyProtocol::Socks5 | ProxyProtocol::Mixed
        )
        .then(|| format!("socks5h://{authority}"));
        Self {
            http_proxy: http.clone(),
            https_proxy: http,
            all_proxy: all,
            required_no_proxy: ["localhost", "127.0.0.1", "::1"],
        }
    }
}

/// Process-scoped proxy commands for a user's manual Windows SSH terminal,
/// derived strictly from a `VerifiedRemoteEndpoint` (D-F06 / T15).
/// Never uses `setx`, registry writes, WinHTTP, system proxy, or local relay ports.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::features::remote_bridge) struct WindowsSessionProxyEnvCommands {
    pub remote_port: u16,
    pub powershell: String,
    pub cmd: String,
}

#[allow(dead_code)]
pub(in crate::features::remote_bridge) fn session_proxy_env_commands(
    endpoint: &VerifiedRemoteEndpoint,
) -> WindowsSessionProxyEnvCommands {
    let plan = RemoteProxyEnvPlan::from_verified(endpoint);
    let no_proxy = plan.required_no_proxy.join(",");
    let mut ps = Vec::new();
    let mut cmd = Vec::new();
    if let Some(http) = &plan.http_proxy {
        ps.push(format!("$env:HTTP_PROXY='{http}'"));
        ps.push(format!("$env:HTTPS_PROXY='{http}'"));
        cmd.push(format!("set \"HTTP_PROXY={http}\""));
        cmd.push(format!("set \"HTTPS_PROXY={http}\""));
    }
    if let Some(all) = &plan.all_proxy {
        ps.push(format!("$env:ALL_PROXY='{all}'"));
        cmd.push(format!("set \"ALL_PROXY={all}\""));
    }
    ps.push(format!("$env:NO_PROXY='{no_proxy}'"));
    cmd.push(format!("set \"NO_PROXY={no_proxy}\""));
    WindowsSessionProxyEnvCommands {
        remote_port: endpoint.remote_port(),
        powershell: ps.join("; "),
        cmd: cmd.join(" && "),
    }
}

/// Validates an optional remote Windows working directory (allows drive paths
/// with spaces & Unicode; rejects host injection metacharacters & UNC/device paths).
pub(in crate::features::remote_bridge) fn validate_remote_working_directory(
    path: &str,
) -> BridgeResult<&str> {
    let trimmed = path.trim();
    let bytes = trimmed.as_bytes();
    if trimmed.is_empty()
        || trimmed.len() > 260
        || bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return Err("windowsWorkingDirectoryInvalid".into());
    }
    if trimmed.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '"' | '\'' | '&' | '|' | ';' | '`' | '$' | '>' | '<' | '^' | '%' | '\0'
            )
    }) {
        return Err("windowsWorkingDirectoryInvalid".into());
    }
    Ok(trimmed)
}

#[cfg(test)]
pub(super) fn expected_managed_receipt(nonce_hex: &str, shell: RemoteWindowsShell) -> String {
    format!("ROUTESPAN-MANAGED/1 {} {}", nonce_hex, shell.as_str())
}

/// Builds the fixed, allowlisted remote command for launching a managed shell
/// with process-scoped proxy variables and a bound startup receipt.
/// Never modifies registry, `setx`, WinHTTP, system proxy, Git config, or profiles.
#[cfg(test)]
pub(super) fn build_remote_shell_command(
    shell: RemoteWindowsShell,
    endpoint: &VerifiedRemoteEndpoint,
    working_dir: Option<&str>,
    nonce_hex: &str,
) -> BridgeResult<String> {
    if nonce_hex.len() != 32 || !nonce_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalidRequest".into());
    }
    let validated_dir = match working_dir {
        Some(dir) => Some(validate_remote_working_directory(dir)?),
        None => None,
    };
    let env_plan = RemoteProxyEnvPlan::from_verified(endpoint);
    let receipt = expected_managed_receipt(nonce_hex, shell);

    match shell {
        RemoteWindowsShell::Cmd => {
            // Process-local `set` statements only (never `setx`).
            let mut steps: Vec<String> = Vec::new();
            if let Some(http) = &env_plan.http_proxy {
                steps.push(format!("set \"HTTP_PROXY={http}\""));
            } else {
                steps.push("set \"HTTP_PROXY=\"".into());
            }
            if let Some(https) = &env_plan.https_proxy {
                steps.push(format!("set \"HTTPS_PROXY={https}\""));
            } else {
                steps.push("set \"HTTPS_PROXY=\"".into());
            }
            if let Some(all) = &env_plan.all_proxy {
                steps.push(format!("set \"ALL_PROXY={all}\""));
            } else {
                steps.push("set \"ALL_PROXY=\"".into());
            }
            steps.push(
                "if defined NO_PROXY (if not \"%NO_PROXY%\"==\"*\" set \"NO_PROXY=%NO_PROXY%,localhost,127.0.0.1,::1\") else (set \"NO_PROXY=localhost,127.0.0.1,::1\")"
                    .into(),
            );
            if let Some(dir) = validated_dir {
                steps.push(format!("cd /d \"{dir}\""));
            }
            steps.push(format!("echo {receipt}"));
            let joined = steps.join(" && ");
            Ok(format!("cmd.exe /d /k \"{joined}\""))
        }
        RemoteWindowsShell::WindowsPowerShell51 | RemoteWindowsShell::PowerShell7 => {
            let mut script = String::new();
            script.push_str("$ErrorActionPreference='Stop'; ");
            script.push_str("foreach ($k in @('HTTP_PROXY','HTTPS_PROXY','ALL_PROXY')) { Remove-Item -Path (\"Env:\" + $k) -ErrorAction SilentlyContinue }; ");
            if let Some(http) = &env_plan.http_proxy {
                script.push_str(&format!("$env:HTTP_PROXY='{http}'; "));
            }
            if let Some(https) = &env_plan.https_proxy {
                script.push_str(&format!("$env:HTTPS_PROXY='{https}'; "));
            }
            if let Some(all) = &env_plan.all_proxy {
                script.push_str(&format!("$env:ALL_PROXY='{all}'; "));
            }
            script.push_str(
                "$cur=$env:NO_PROXY; if ($cur -and $cur.Trim() -eq '*') { $env:NO_PROXY='*' } else { $items=@(); if ($cur) { foreach ($p in $cur.Split(',')) { $t=$p.Trim(); if ($t -and -not ($items | Where-Object { $_.Equals($t,[StringComparison]::OrdinalIgnoreCase) })) { $items+=$t } } }; foreach ($r in @('localhost','127.0.0.1','::1')) { if (-not ($items | Where-Object { $_.Equals($r,[StringComparison]::OrdinalIgnoreCase) })) { $items+=$r } }; $env:NO_PROXY=($items -join ',') }; ",
            );
            if let Some(dir) = validated_dir {
                // Single quotes are already rejected by validate_remote_working_directory.
                script.push_str(&format!("Set-Location -LiteralPath '{dir}'; "));
            }
            script.push_str(&format!("[Console]::WriteLine('{receipt}')"));
            let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64_bytes(&utf16);
            let exe = match shell {
                RemoteWindowsShell::WindowsPowerShell51 => {
                    r#""C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe""#
                }
                RemoteWindowsShell::PowerShell7 => "pwsh.exe",
                RemoteWindowsShell::Cmd => unreachable!(),
            };
            Ok(format!(
                "{exe} -NoLogo -NoProfile -NoExit -EncodedCommand {encoded}"
            ))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ManagedTerminalAttempt {
    pub nonce_hex: String,
    pub shell: RemoteWindowsShell,
    #[allow(dead_code)]
    pub supervision: ShellSupervisionReceipt,
}

#[derive(Default)]
pub(super) struct RemoteTerminalSlot {
    process: Option<OwnedProcess>,
    attempt: Option<ManagedTerminalAttempt>,
    state: WindowsTerminalState,
    last_close: Option<CloseReport>,
    remote_cleanup_incomplete: bool,
}

impl RemoteTerminalSlot {
    pub(super) fn new_unavailable() -> Self {
        Self {
            process: None,
            attempt: None,
            state: WindowsTerminalState::Unavailable,
            last_close: None,
            remote_cleanup_incomplete: false,
        }
    }

    #[cfg(test)]
    pub(super) fn new_unprepared() -> Self {
        Self {
            process: None,
            attempt: None,
            state: WindowsTerminalState::Unprepared,
            last_close: None,
            remote_cleanup_incomplete: false,
        }
    }

    pub(super) fn state(&self) -> WindowsTerminalState {
        self.state
    }

    pub(super) fn active_shell(&self) -> Option<RemoteWindowsShell> {
        self.attempt.as_ref().map(|item| item.shell)
    }

    pub(super) fn remote_cleanup_incomplete(&self) -> bool {
        self.remote_cleanup_incomplete
    }

    #[cfg(test)]
    pub(super) fn can_launch(&self) -> bool {
        if self.remote_cleanup_incomplete {
            return false;
        }
        match self.state {
            WindowsTerminalState::Unprepared | WindowsTerminalState::Closed => {
                self.process.is_none()
                    && self.last_close.is_none_or(|report| {
                        report.process_exited
                            && report.job_empty
                            && report.termination_error.is_none()
                            && !report.timed_out
                    })
            }
            WindowsTerminalState::AwaitingEnvironment
            | WindowsTerminalState::Prepared
            | WindowsTerminalState::Unavailable => false,
        }
    }

    #[cfg(test)]
    pub(super) fn begin_attempt(
        &mut self,
        shell: RemoteWindowsShell,
        nonce_hex: String,
        supervision: ShellSupervisionReceipt,
        process: OwnedProcess,
    ) -> BridgeResult<()> {
        if !self.can_launch() {
            return Err("windowsManagedTerminalBusy".into());
        }
        self.last_close = None;
        self.process = Some(process);
        self.attempt = Some(ManagedTerminalAttempt {
            nonce_hex,
            shell,
            supervision,
        });
        self.state = WindowsTerminalState::AwaitingEnvironment;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn confirm_receipt(
        &mut self,
        nonce_hex: &str,
        observed_line: &str,
    ) -> BridgeResult<()> {
        if self.state != WindowsTerminalState::AwaitingEnvironment {
            return Err("windowsManagedTerminalReceiptInvalid".into());
        }
        let Some(attempt) = self.attempt.as_ref() else {
            return Err("windowsManagedTerminalReceiptInvalid".into());
        };
        if attempt.nonce_hex != nonce_hex {
            return Err("windowsManagedTerminalReceiptInvalid".into());
        }
        let expected = expected_managed_receipt(&attempt.nonce_hex, attempt.shell);
        if observed_line.trim() != expected {
            return Err("windowsManagedTerminalReceiptInvalid".into());
        }
        if !self
            .process
            .as_ref()
            .is_some_and(|proc| matches!(proc.is_running(), Ok(true)))
        {
            return Err("windowsManagedTerminalExited".into());
        }
        self.state = WindowsTerminalState::Prepared;
        Ok(())
    }

    pub(super) fn poll_running(&mut self) -> bool {
        if !matches!(
            self.state,
            WindowsTerminalState::AwaitingEnvironment | WindowsTerminalState::Prepared
        ) {
            return false;
        }
        matches!(
            self.process.as_ref().map(OwnedProcess::is_running),
            Some(Ok(true))
        )
    }

    /// Closes the managed terminal locally (Job/process) AND notifies the
    /// target-side authority to terminate supervised remote shell descendants.
    /// Never claims clean release if remote supervision termination fails.
    pub(super) fn close(
        &mut self,
        authority: Option<&mut AuthorityClient>,
        review: &ReviewScope,
        generation: u64,
        deadline: Instant,
    ) -> (Option<CloseReport>, bool) {
        let mut remote_ok = true;
        if let Some(attempt) = self.attempt.take() {
            if let Some(client) = authority {
                let remote_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
                if client
                    .terminate_shell_supervision(
                        review,
                        generation,
                        &attempt.nonce_hex,
                        remote_deadline,
                    )
                    .is_err()
                {
                    remote_ok = false;
                    self.remote_cleanup_incomplete = true;
                }
            } else {
                // Without confirmed authority termination, remote cleanup cannot be claimed.
                remote_ok = false;
                self.remote_cleanup_incomplete = true;
            }
        }
        let local_report = self
            .process
            .take()
            .map(|mut process| process.close_until(deadline));
        self.last_close = local_report;
        let local_ok = local_report.is_none_or(|report| {
            report.process_exited
                && report.job_empty
                && report.termination_error.is_none()
                && !report.timed_out
        });
        self.state = if local_ok && remote_ok {
            WindowsTerminalState::Closed
        } else {
            WindowsTerminalState::Unavailable
        };
        (local_report, local_ok && remote_ok)
    }
}
