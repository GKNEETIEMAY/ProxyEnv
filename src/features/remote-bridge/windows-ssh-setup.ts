// Fixed PowerShell commands, network/firewall readiness diagnosis, and
// minimal-scope rule builders for preparing OpenSSH Server on a target Windows
// device and verifying connectivity from the main device (C-R03 + D-F10).
// All commands are static or strictly validated text for user review and manual
// copy only; RouteSpan never auto-executes, elevates, or mutates system
// services, network profiles, or firewall policies.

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
  "Get-NetConnectionProfile | Select-Object InterfaceAlias, NetworkCategory",
  "Get-Service -Name sshd -ErrorAction SilentlyContinue | Select-Object Name, Status, StartType",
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

export type WindowsNetworkProfileCategory = "Public" | "Private" | "DomainAuthenticated" | "Unknown";
export type WindowsFirewallProfileScope = "Public" | "Private" | "Domain" | "Any";

export interface WindowsFirewallRuleObservation {
  name: string;
  enabled: boolean;
  direction: "Inbound" | "Outbound";
  action: "Allow" | "Block";
  profiles: readonly WindowsFirewallProfileScope[];
  protocol: "TCP" | "UDP" | "Any";
  localPorts: readonly (number | "Any")[];
  remoteAddresses: readonly string[];
}

export interface WindowsSshHostObservation {
  capabilityState: "Installed" | "NotPresent" | "Unknown";
  serviceStatus: "Running" | "Stopped" | "NotFound" | "Unknown";
  serviceStartType?: "Automatic" | "Manual" | "Disabled" | "Unknown";
  listeningPorts: readonly number[];
  expectedSshPort?: number;
  networkProfile: WindowsNetworkProfileCategory;
  firewallRules: readonly WindowsFirewallRuleObservation[];
  policyReadable?: boolean;
  thirdPartyFirewallDetected?: boolean;
  hasAdminPrivilege?: boolean;
}

export type WindowsSshReadinessStatus =
  | "ready"
  | "notInstalled"
  | "installedStopped"
  | "serviceDisabled"
  | "notListening"
  | "customPortDetected"
  | "firewallMissing"
  | "firewallBlocked"
  | "firewallProfileMismatch"
  | "uncertain";

export interface WindowsSshReadinessDiagnosis {
  status: WindowsSshReadinessStatus;
  reinstallNeeded: boolean;
  actualListeningPort: number | null;
  activeProfile: WindowsNetworkProfileCategory;
  keepPublicRecommended: boolean;
  canGenerateChangeCommand: boolean;
  neverChangeNetworkByDefault: true;
  neverDisableFirewall: true;
  neverModifyExistingRules: true;
  detailKey:
    | "ready"
    | "notInstalled"
    | "installedStopped"
    | "serviceDisabled"
    | "notListening"
    | "customPort"
    | "firewallMissing"
    | "firewallBlocked"
    | "publicPrivateMismatch"
    | "policyOrPrivilegeUncertain";
}

function profileMatchesNetworkCategory(
  ruleProfiles: readonly WindowsFirewallProfileScope[],
  category: WindowsNetworkProfileCategory,
): boolean {
  if (category === "Unknown") return false;
  if (ruleProfiles.includes("Any")) return true;
  if (category === "DomainAuthenticated") return ruleProfiles.includes("Domain");
  return ruleProfiles.includes(category);
}

function ruleAllowsPort(rule: WindowsFirewallRuleObservation, port: number): boolean {
  return rule.enabled
    && rule.direction === "Inbound"
    && rule.action === "Allow"
    && (rule.protocol === "TCP" || rule.protocol === "Any")
    && rule.localPorts.some((entry) => entry === "Any" || entry === port);
}

/**
 * Classifies target Windows OpenSSH + network profile + firewall readiness
 * strictly from read-only host observations (D-F10: T06, T07, T08).
 * Never recommends reinstalling when OpenSSH is already installed, never
 * recommends disabling Windows Firewall, and never recommends switching Public
 * to Private by default.
 */
export function diagnoseWindowsSshReadiness(
  observation: WindowsSshHostObservation,
): WindowsSshReadinessDiagnosis {
  const base = {
    activeProfile: observation.networkProfile,
    keepPublicRecommended: observation.networkProfile === "Public",
    neverChangeNetworkByDefault: true as const,
    neverDisableFirewall: true as const,
    neverModifyExistingRules: true as const,
  };

  if (observation.policyReadable === false || observation.thirdPartyFirewallDetected === true) {
    return {
      ...base,
      status: "uncertain",
      reinstallNeeded: false,
      actualListeningPort: observation.listeningPorts[0] ?? null,
      canGenerateChangeCommand: false,
      detailKey: "policyOrPrivilegeUncertain",
    };
  }

  if (observation.capabilityState === "NotPresent" && observation.serviceStatus === "NotFound") {
    return {
      ...base,
      status: "notInstalled",
      reinstallNeeded: true,
      actualListeningPort: null,
      canGenerateChangeCommand: observation.hasAdminPrivilege !== false,
      detailKey: "notInstalled",
    };
  }

  if (observation.serviceStatus === "Stopped") {
    if (observation.serviceStartType === "Disabled") {
      return {
        ...base,
        status: "serviceDisabled",
        reinstallNeeded: false,
        actualListeningPort: null,
        canGenerateChangeCommand: false,
        detailKey: "serviceDisabled",
      };
    }
    return {
      ...base,
      status: "installedStopped",
      reinstallNeeded: false,
      actualListeningPort: observation.listeningPorts[0] ?? observation.expectedSshPort ?? null,
      canGenerateChangeCommand: observation.hasAdminPrivilege !== false,
      detailKey: "installedStopped",
    };
  }

  if (observation.capabilityState === "Unknown" || observation.serviceStatus === "Unknown") {
    return {
      ...base,
      status: "uncertain",
      reinstallNeeded: false,
      actualListeningPort: observation.listeningPorts[0] ?? null,
      canGenerateChangeCommand: false,
      detailKey: "policyOrPrivilegeUncertain",
    };
  }

  const listeningPorts = observation.listeningPorts.filter((p) => Number.isInteger(p) && p >= 1 && p <= 65535);
  if (listeningPorts.length === 0) {
    return {
      ...base,
      status: "notListening",
      reinstallNeeded: false,
      actualListeningPort: null,
      canGenerateChangeCommand: false,
      detailKey: "notListening",
    };
  }

  const expectedPort = observation.expectedSshPort ?? 22;
  const activePort = listeningPorts.includes(expectedPort) ? expectedPort : listeningPorts[0];
  const isCustomPort = !listeningPorts.includes(expectedPort);

  if (observation.networkProfile === "Unknown") {
    return {
      ...base,
      status: "uncertain",
      reinstallNeeded: false,
      actualListeningPort: activePort,
      canGenerateChangeCommand: false,
      detailKey: "policyOrPrivilegeUncertain",
    };
  }

function ruleBlocksPortOnProfile(
  rule: WindowsFirewallRuleObservation,
  port: number,
  category: WindowsNetworkProfileCategory,
): boolean {
  return rule.enabled
    && rule.direction === "Inbound"
    && rule.action === "Block"
    && (rule.protocol === "TCP" || rule.protocol === "Any")
    && rule.localPorts.some((entry) => entry === "Any" || entry === port)
    && profileMatchesNetworkCategory(rule.profiles, category);
}

  const explicitBlock = observation.firewallRules.some((rule) =>
    ruleBlocksPortOnProfile(rule, activePort, observation.networkProfile),
  );
  if (explicitBlock) {
    return {
      ...base,
      status: "firewallBlocked",
      reinstallNeeded: false,
      actualListeningPort: activePort,
      canGenerateChangeCommand: false,
      detailKey: "firewallBlocked",
    };
  }

  const portMatchingRules = observation.firewallRules.filter((rule) => ruleAllowsPort(rule, activePort));
  if (portMatchingRules.length === 0) {
    return {
      ...base,
      status: isCustomPort ? "customPortDetected" : "firewallMissing",
      reinstallNeeded: false,
      actualListeningPort: activePort,
      canGenerateChangeCommand: observation.hasAdminPrivilege !== false,
      detailKey: isCustomPort ? "customPort" : "firewallMissing",
    };
  }

  const activeProfileMatched = portMatchingRules.some((rule) =>
    profileMatchesNetworkCategory(rule.profiles, observation.networkProfile),
  );
  if (!activeProfileMatched) {
    return {
      ...base,
      status: "firewallProfileMismatch",
      reinstallNeeded: false,
      actualListeningPort: activePort,
      canGenerateChangeCommand: observation.hasAdminPrivilege !== false,
      detailKey: "publicPrivateMismatch",
    };
  }

  if (isCustomPort) {
    return {
      ...base,
      status: "customPortDetected",
      reinstallNeeded: false,
      actualListeningPort: activePort,
      canGenerateChangeCommand: false,
      detailKey: "customPort",
    };
  }

  return {
    ...base,
    status: "ready",
    reinstallNeeded: false,
    actualListeningPort: activePort,
    canGenerateChangeCommand: false,
    detailKey: "ready",
  };
}

export interface ScopedFirewallRuleInput {
  clientIp: string;
  sshPort: number;
  networkProfile?: "Public" | "Private" | "Domain";
}

export interface ScopedFirewallRulePlan {
  ruleName: string;
  profile: "Public" | "Private" | "Domain";
  clientIp: string;
  sshPort: number;
  addCommand: string;
  removeCommand: string;
  manualOwnershipOnly: true;
}

const IPV4_PATTERN = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/;
const IPV6_HEX_GROUP = /^[0-9a-f]{1,4}$/i;

/**
 * Validates that a supplied client address is a single concrete IPv4 or IPv6
 * unicast host address (never wildcards, CIDR subnets, unspecified 0.0.0.0/::,
 * loopback, or shell metacharacters).
 */
export function isConcreteClientIp(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 64) return false;
  if (/[\s'"`$&|;<>\\/*?%]/.test(trimmed)) return false;

  const v4 = IPV4_PATTERN.exec(trimmed);
  if (v4) {
    const octets = v4.slice(1).map((part) => Number(part));
    if (octets.some((octet) => !Number.isInteger(octet) || octet < 0 || octet > 255)) return false;
    // Reject 0.0.0.0/8, loopback 127.0.0.0/8, multicast/reserved >= 224.0.0.0
    if (octets[0] === 0 || octets[0] === 127 || octets[0] >= 224) return false;
    return true;
  }

  if (trimmed.includes(":") && !trimmed.includes("/")) {
    const lower = trimmed.toLowerCase();
    if (lower === "::" || lower === "::1") return false;
    if (lower.split("::").length > 2) return false;
    const parts = lower.split(":").filter((segment) => segment.length > 0);
    if (parts.length === 0 || parts.length > 8) return false;
    return parts.every((segment) => IPV6_HEX_GROUP.test(segment));
  }

  return false;
}

/**
 * Builds a minimal-scope, uniquely named, reversible inbound firewall rule
 * command for a single verified client IP and actual SSH TCP port (D-F10).
 * Returns null if the client IP or SSH port cannot be strictly confirmed.
 * Never uses RemoteAddress Any, never opens all profiles, never disables
 * Windows Firewall, and never edits existing OpenSSH-Server-In-TCP rules.
 */
export function buildScopedFirewallRulePlan(
  input: ScopedFirewallRuleInput,
): ScopedFirewallRulePlan | null {
  const clientIp = input.clientIp.trim();
  const sshPort = input.sshPort;
  const profile = input.networkProfile ?? "Public";
  if (!isConcreteClientIp(clientIp)) return null;
  if (!Number.isInteger(sshPort) || sshPort < 1 || sshPort > 65535) return null;
  if (!["Public", "Private", "Domain"].includes(profile)) return null;

  const sanitizedIp = clientIp.replace(/[^0-9a-fA-F]/g, "-").slice(0, 32);
  const ruleName = `RouteSpan-OpenSSH-In-${profile}-${sshPort}-${sanitizedIp}`;
  const displayName = `RouteSpan OpenSSH (${profile} TCP ${sshPort} from ${clientIp})`;

  const addCommand = [
    `New-NetFirewallRule -Name '${ruleName}' \``,
    `    -DisplayName '${displayName}' \``,
    `    -Enabled True -Direction Inbound -Action Allow -Protocol TCP \``,
    `    -Profile ${profile} -LocalPort ${sshPort} -RemoteAddress '${clientIp}' -ErrorAction Stop`,
  ].join("\n");

  const removeCommand = `Remove-NetFirewallRule -Name '${ruleName}' -ErrorAction Stop`;

  return {
    ruleName,
    profile,
    clientIp,
    sshPort,
    addCommand,
    removeCommand,
    manualOwnershipOnly: true,
  };
}

/**
 * Reference-only manual network-category command for owners who explicitly
 * confirm a trusted private network and first record the original NetworkCategory.
 * Never recommended as the default path for Public networks.
 */
export const WINDOWS_SSH_OPTIONAL_PRIVATE_PROFILE_NOTE_COMMAND = [
  "# Optional (trusted private networks only): record the original NetworkCategory first",
  "Get-NetConnectionProfile | Select-Object InterfaceAlias, NetworkCategory",
  "# Only if you explicitly confirm this network is private and trusted:",
  "# Set-NetConnectionProfile -InterfaceAlias '<AdapterName>' -NetworkCategory Private",
].join("\n");

export type OfflineOpenSshPackageFormat = "fodCab" | "win32Zip";
export type OfflineOpenSshTargetArch = "amd64" | "arm64" | "x86";

export interface OfflineOpenSshBundleInput {
  packagePath: string;
  targetArch: OfflineOpenSshTargetArch;
  targetOsBuild?: number | null;
  observedSha256: string;
  expectedSha256: string;
  existingSshdInstalled?: boolean;
}

export type OfflineOpenSshValidationResult =
  | {
    ok: true;
    format: OfflineOpenSshPackageFormat;
    fileName: string;
    packagePath: string;
    sha256: string;
    installCommand: string;
  }
  | {
    ok: false;
    reason:
      | "alreadyInstalled"
      | "invalidPath"
      | "unsupportedFormat"
      | "archMismatch"
      | "sha256Invalid"
      | "sha256Mismatch";
  };

const SHA256_HEX_RE = /^[0-9a-f]{64}$/i;

function detectBundleArch(fileNameLower: string): OfflineOpenSshTargetArch | null {
  if (fileNameLower.includes("arm64") || fileNameLower.includes("aarch64")) return "arm64";
  if (fileNameLower.includes("amd64") || fileNameLower.includes("win64") || fileNameLower.includes("x64")) return "amd64";
  if (fileNameLower.includes("win32") || fileNameLower.includes("x86")) return "x86";
  return null;
}

/**
 * Strictly validates a user-imported offline OpenSSH Server package (Microsoft
 * Windows FoD CAB or official Win32-OpenSSH ZIP) before producing a reviewable
 * owner-executed Admin PowerShell command (DF-CLOSE-05 / R-10):
 * - Refuses to overwrite an already-installed OpenSSH Server.
 * - Rejects unsafe paths, traversal, shell metacharacters, and unverified executables.
 * - Enforces target CPU architecture match and exact SHA-256 checksum match.
 * - Never modifies Defender, Group Policy, or existing sshd configurations.
 */
export function validateOfflineOpenSshBundle(
  input: OfflineOpenSshBundleInput,
): OfflineOpenSshValidationResult {
  if (input.existingSshdInstalled) {
    return { ok: false, reason: "alreadyInstalled" };
  }
  const rawPath = input.packagePath.trim();
  if (
    !rawPath
    || rawPath.length > 260
    || rawPath.includes("..")
    || /[\r\n\t'"`$&|;<>?*%]/.test(rawPath)
  ) {
    return { ok: false, reason: "invalidPath" };
  }
  const normalizedPath = rawPath.replace(/\//g, "\\");
  const fileName = normalizedPath.split("\\").pop() ?? "";
  const lower = fileName.toLowerCase();

  let format: OfflineOpenSshPackageFormat | null = null;
  if (lower.endsWith(".cab") && lower.includes("openssh") && lower.includes("server")) {
    format = "fodCab";
  } else if (lower.endsWith(".zip") && lower.startsWith("openssh-")) {
    format = "win32Zip";
  }
  if (!format) {
    return { ok: false, reason: "unsupportedFormat" };
  }

  const pkgArch = detectBundleArch(lower);
  if (!pkgArch || pkgArch !== input.targetArch) {
    return { ok: false, reason: "archMismatch" };
  }

  const observed = input.observedSha256.trim().toLowerCase();
  const expected = input.expectedSha256.trim().toLowerCase();
  if (!SHA256_HEX_RE.test(observed) || !SHA256_HEX_RE.test(expected)) {
    return { ok: false, reason: "sha256Invalid" };
  }
  if (observed !== expected) {
    return { ok: false, reason: "sha256Mismatch" };
  }

  const parentDir = normalizedPath.includes("\\")
    ? normalizedPath.slice(0, normalizedPath.lastIndexOf("\\"))
    : ".";
  const installCommand = format === "fodCab"
    ? [
      "# Offline Windows OpenSSH Server FoD install (run in Admin PowerShell on target PC)",
      "if (Get-Service -Name sshd -ErrorAction SilentlyContinue) { throw 'sshd already exists; refusing to overwrite existing OpenSSH installation.' }",
      `$pkg = '${normalizedPath}'`,
      `$hash = (Get-FileHash -LiteralPath $pkg -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant()`,
      `if ($hash -ne '${expected}') { throw "SHA-256 mismatch: $hash" }`,
      `Add-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0' -Source '${parentDir}' -LimitAccess -ErrorAction Stop`,
      "Get-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0'",
    ].join("\n")
    : [
      "# Offline official Win32-OpenSSH ZIP install (run in Admin PowerShell on target PC)",
      "if (Get-Service -Name sshd -ErrorAction SilentlyContinue) { throw 'sshd already exists; refusing to overwrite existing OpenSSH installation.' }",
      `$zip = '${normalizedPath}'`,
      `$hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant()`,
      `if ($hash -ne '${expected}') { throw "SHA-256 mismatch: $hash" }`,
      "$dest = Join-Path $env:ProgramFiles 'OpenSSH'",
      "if (Test-Path -LiteralPath $dest) { throw 'Destination already exists; inspect manually before replacing.' }",
      "Expand-Archive -LiteralPath $zip -DestinationPath $dest -ErrorAction Stop",
      "$script = Get-ChildItem -LiteralPath $dest -Filter 'install-sshd.ps1' -Recurse | Select-Object -First 1",
      "if (-not $script) { throw 'install-sshd.ps1 not found inside archive' }",
      "& $script.FullName",
      "Get-Service -Name sshd",
    ].join("\n");

  return {
    ok: true,
    format,
    fileName,
    packagePath: normalizedPath,
    sha256: expected,
    installCommand,
  };
}
