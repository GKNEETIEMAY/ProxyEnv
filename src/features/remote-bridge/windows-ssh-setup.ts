// Fixed PowerShell commands and metadata for preparing OpenSSH Server on a
// target Windows device and verifying connectivity from the main device.
// All commands are static strings for user review and manual copy only;
// RouteSpan never auto-executes, elevates, or mutates system services/firewalls.

export const WINDOWS_SSH_CHECK_CAPABILITY_COMMAND =
  "Get-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0'";

export const WINDOWS_SSH_INSTALL_SERVER_COMMAND = [
  "$cap = Get-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0' -ErrorAction Stop",
  "if ($cap.State -eq 'NotPresent') {",
  "    Add-WindowsCapability -Online -Name $cap.Name -ErrorAction Stop",
  "} elseif ($cap.State -ne 'Installed') {",
  '    throw "OpenSSH Server capability state: $($cap.State)"',
  "}",
  "Get-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0'",
].join("\n");

export const WINDOWS_SSH_START_SERVICE_COMMAND = [
  "Get-Service -Name sshd -ErrorAction Stop",
  "Start-Service -Name sshd -ErrorAction Stop",
  "Get-Service -Name sshd",
].join("\n");

export const WINDOWS_SSH_AUTOSTART_SERVICE_COMMAND = [
  "Set-Service -Name sshd -StartupType Automatic -ErrorAction Stop",
  "Get-Service -Name sshd",
].join("\n");

export const WINDOWS_SSH_CHECK_FIREWALL_COMMAND = [
  "Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue |",
  "    Format-List Name, Enabled, Direction, Action, Profile",
  "Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue |",
  "    Get-NetFirewallPortFilter | Format-List Protocol, LocalPort",
  "Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue |",
  "    Get-NetFirewallAddressFilter | Format-List RemoteAddress",
  "Get-NetTCPConnection -State Listen -ErrorAction SilentlyContinue |",
  "    Where-Object { $_.OwningProcess -in @(Get-Process sshd -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id) } |",
  "    Select-Object LocalAddress, LocalPort, OwningProcess",
].join("\n");

export const WINDOWS_SSH_MANUAL_VERIFY_COMMAND = [
  "# Replace the example host, user, and port with your actual target values",
  "Test-NetConnection -ComputerName 192.168.1.24 -Port 22",
  "ssh -p 22 alice@192.168.1.24",
].join("\n");

export type WindowsCommandPrivilege = "user" | "admin" | "client";
export type WindowsCommandMode = "readonly" | "change" | "optional";

export interface WindowsSetupCommandSpec {
  id: "checkCapability" | "installServer" | "startService" | "enableAutoStart" | "checkFirewall" | "manualVerify";
  section: "adminSetup" | "clientVerify";
  privilege: WindowsCommandPrivilege;
  mode: WindowsCommandMode;
  command: string;
}

export const WINDOWS_SSH_ADMIN_SETUP_SPECS: readonly WindowsSetupCommandSpec[] = [
  {
    id: "checkCapability",
    section: "adminSetup",
    privilege: "admin",
    mode: "readonly",
    command: WINDOWS_SSH_CHECK_CAPABILITY_COMMAND,
  },
  {
    id: "installServer",
    section: "adminSetup",
    privilege: "admin",
    mode: "change",
    command: WINDOWS_SSH_INSTALL_SERVER_COMMAND,
  },
  {
    id: "startService",
    section: "adminSetup",
    privilege: "admin",
    mode: "change",
    command: WINDOWS_SSH_START_SERVICE_COMMAND,
  },
  {
    id: "enableAutoStart",
    section: "adminSetup",
    privilege: "admin",
    mode: "optional",
    command: WINDOWS_SSH_AUTOSTART_SERVICE_COMMAND,
  },
  {
    id: "checkFirewall",
    section: "adminSetup",
    privilege: "admin",
    mode: "readonly",
    command: WINDOWS_SSH_CHECK_FIREWALL_COMMAND,
  },
] as const;

export const WINDOWS_SSH_CLIENT_VERIFY_SPEC: WindowsSetupCommandSpec = {
  id: "manualVerify",
  section: "clientVerify",
  privilege: "client",
  mode: "optional",
  command: WINDOWS_SSH_MANUAL_VERIFY_COMMAND,
} as const;
