// Read-only PowerShell helper and strict unverified-report parser for inspecting
// existing account, IPv4/IPv6 candidates, active network profile, OS build/arch,
// and sshd status on a target Windows computer without requiring elevation or
// mutating system state (DF-CLOSE-05 / R-10).

export const WINDOWS_REPORT_BEGIN_MARKER = "---ROUTESPAN_WIN_REPORT_V1_BEGIN---";
export const WINDOWS_REPORT_END_MARKER = "---ROUTESPAN_WIN_REPORT_V1_END---";
export const MAX_WINDOWS_REPORT_BYTES = 32 * 1024;
export const MAX_REPORT_CANDIDATES = 8;

export const WINDOWS_CONNECTION_QUERY_COMMAND = [
  "$comp = $env:COMPUTERNAME",
  "$who = (& whoami).Trim()",
  "$domain, $user = $who -split '\\\\', 2",
  "$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User",
  "$isAdmin = [bool]([Security.Principal.WindowsIdentity]::GetCurrent().Groups | Where-Object { $_.Value -eq 'S-1-5-32-544' })",
  "$localAccount = if (Get-Command Get-LocalUser -ErrorAction SilentlyContinue) { Get-LocalUser -SID $sid -ErrorAction SilentlyContinue }",
  "$entra = $domain -eq 'AzureAD' -or $sid.Value -like 'S-1-12-1-*'",
  "$source = if ($entra) { 'Microsoft Entra' } elseif ($localAccount) { [string]$localAccount.PrincipalSource } elseif ($domain -and $domain -ne $comp) { 'Domain' } else { 'Unconfirmed' }",
  "$sshUser = if ($user -and !$entra) { if ($localAccount) { $localAccount.Name } elseif ($domain -eq $comp) { $user } else { $who } }",
  "$osBuild = [Environment]::OSVersion.Version.Build",
  "$cpuArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }",
  "$sshdErr = $null",
  "$sshd = Get-Service -Name sshd -ErrorAction SilentlyContinue -ErrorVariable sshdErr",
  "$sshdState = if ($sshd) { [string]$sshd.Status } elseif ($sshdErr -and ($sshdErr[0].FullyQualifiedErrorId -like '*NoServiceFoundForGivenName*')) { 'NotFound' } else { 'Unknown' }",
  "$sshdStart = if ($sshd) { [string]$sshd.StartType } else { 'Unknown' }",
  '$sshdText = if ($sshd) { "$($sshd.Status) (StartType: $($sshd.StartType))" } elseif ($sshdState -eq \'NotFound\') { \'NotFound (may be not installed)\' } else { \'Unconfirmed (check OpenSSH Server capability in Admin PowerShell)\' }',
  "$sshdPids = @(Get-Process -Name sshd -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)",
  "$sshdPorts = @()",
  "if ($sshdPids.Count -gt 0) { $sshdPorts = @(Get-NetTCPConnection -State Listen -ErrorAction SilentlyContinue | Where-Object { $_.OwningProcess -in $sshdPids } | Select-Object -ExpandProperty LocalPort -Unique | Sort-Object) }",
  "if ($sshdPorts.Count -eq 0) { $sshdPorts = @(22) }",
  "$profiles = @(Get-NetConnectionProfile -ErrorAction SilentlyContinue)",
  "$profileMap = @{}",
  "foreach ($p in $profiles) { if ($p.InterfaceAlias) { $profileMap[$p.InterfaceAlias] = [string]$p.NetworkCategory } }",
  "$fwReadable = $true; try { $null = Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction Stop } catch { if ($_.FullyQualifiedErrorId -notlike '*CmdletizationQuery_NotFound*') { $fwReadable = $false } }",
  'Write-Host "ComputerName      : $comp"',
  'Write-Host "CurrentAccount    : $who (PowerShell process identity)"',
  'Write-Host "LocalUsername     : $user (Source: $source)"',
  'Write-Host "OSBuild / Arch    : $osBuild / $cpuArch"',
  'Write-Host "OpenSSH (sshd)    : $sshdText"',
  'Write-Host "DefaultSSHPort    : 22"',
  'Write-Host ("SSHListeningPorts : {0}" -f ($sshdPorts -join ", "))',
  'Write-Host "Note              : local IP != remotely reachable (verify reachability from primary PC)"',
  "$v4 = @(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object { $_.IPAddress -and $_.IPAddress -ne '0.0.0.0' -and $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' -and $_.AddressState -ne 'Invalid' } | Sort-Object InterfaceIndex, IPAddress)",
  "$v6 = @(Get-NetIPAddress -AddressFamily IPv6 -ErrorAction SilentlyContinue | Where-Object { $_.IPAddress -and $_.IPAddress -ne '::1' -and $_.IPAddress -notlike 'fe80*' -and $_.IPAddress -notlike 'ff*' -and $_.AddressState -ne 'Invalid' } | Sort-Object InterfaceIndex, IPAddress)",
  "$candidates = @()",
  "foreach ($ip in @($v4 + $v6)) {",
  "  $cat = if ($profileMap.ContainsKey($ip.InterfaceAlias)) { $profileMap[$ip.InterfaceAlias] } else { 'Unknown' }",
  "  $fam = if ($ip.AddressFamily -eq 'IPv6') { 'IPv6' } else { 'IPv4' }",
  "  $cleanIp = ($ip.IPAddress -split '%', 2)[0]",
  "  $candidates += [ordered]@{ interfaceAlias = $ip.InterfaceAlias; networkProfile = $cat; addressFamily = $fam; ip = $cleanIp; sshUser = $sshUser }",
  '  if ($sshUser) { Write-Host ("  - [{0} | {1} | {2}] {3}  ->  SSH: {4}@{3}" -f $ip.InterfaceAlias, $cat, $fam, $cleanIp, $sshUser) } else { Write-Host ("  - [{0} | {1} | {2}] {3}" -f $ip.InterfaceAlias, $cat, $fam, $cleanIp) }',
  "}",
  "$report = [ordered]@{ version = 1; computerName = $comp; currentAccount = $who; localUsername = $user; accountSource = $source; isAdmin = $isAdmin; osBuild = $osBuild; cpuArch = $cpuArch; sshdStatus = $sshdState; sshdStartType = $sshdStart; sshdPorts = $sshdPorts; firewallReadable = $fwReadable; candidates = @($candidates | Select-Object -First 8) }",
  `Write-Host '${WINDOWS_REPORT_BEGIN_MARKER}'`,
  "$report | ConvertTo-Json -Depth 4 -Compress",
  `Write-Host '${WINDOWS_REPORT_END_MARKER}'`,
].join("\n");

export const WINDOWS_SSH_ADDRESS_EXAMPLES = {
  localAccount: "alice@192.168.1.24",
  domainAccount: "CONTOSO\\alice@192.168.10.50",
  defaultPort: 22,
} as const;

export type WindowsAccountSourceKind =
  | "Local"
  | "MicrosoftAccount"
  | "MicrosoftEntra"
  | "Domain"
  | "Unconfirmed";

export type WindowsCpuArch = "amd64" | "arm64" | "x86" | "unknown";

export interface WindowsReportCandidate {
  interfaceAlias: string;
  networkProfile: "Public" | "Private" | "DomainAuthenticated" | "Unknown";
  addressFamily: "IPv4" | "IPv6";
  ip: string;
  sshUser: string | null;
  destination: string;
  port: number;
}

export interface ParsedWindowsConnectionReport {
  version: 1;
  format: "json" | "legacyText";
  computerName: string;
  currentAccount: string;
  localUsername: string;
  accountSource: WindowsAccountSourceKind;
  isAdmin: boolean | null;
  osBuild: number | null;
  cpuArch: WindowsCpuArch;
  sshdStatus: "Running" | "Stopped" | "NotFound" | "Unknown";
  sshdStartType: "Automatic" | "Manual" | "Disabled" | "Unknown";
  sshdPorts: number[];
  firewallReadable: boolean | null;
  candidates: WindowsReportCandidate[];
  warnings: (
    | "pinNotSupported"
    | "entraUnsupported"
    | "microsoftAccountUseShortName"
    | "adminUsesSharedAuthorizedKeys"
    | "sshdNotFound"
    | "sshdStopped"
    | "unverifiedCandidateData"
  )[];
}

export type WindowsReportParseResult =
  | { ok: true; report: ParsedWindowsConnectionReport }
  | { ok: false; error: "empty" | "oversized" | "unsafeContent" | "invalidFormat" | "noCandidates" };

const IPV4_RE = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/;
const IPV6_SEG_RE = /^[0-9a-f]{1,4}$/i;
const SAFE_USER_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,120}(\\[A-Za-z0-9][A-Za-z0-9._-]{0,120})?$/;
const SAFE_LABEL_RE = /^[\p{L}\p{N}\s._()/-]{1,80}$/u;

function hasUnsafeControlChars(text: string): boolean {
  for (let i = 0; i < text.length; i += 1) {
    const code = text.charCodeAt(i);
    if (code < 0x20 && code !== 0x09 && code !== 0x0a && code !== 0x0d) return true;
    if (code === 0x7f) return true;
  }
  return false;
}

function isSafeCandidateIp(raw: string): "IPv4" | "IPv6" | null {
  const trimmed = raw.trim().split("%")[0].trim();
  if (!trimmed || trimmed.length > 64) return null;
  if (/[\s'"`$&|;<>\\/*?]/.test(trimmed)) return null;
  const v4 = IPV4_RE.exec(trimmed);
  if (v4) {
    const octets = v4.slice(1).map(Number);
    if (octets.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) return null;
    if (octets[0] === 0 || octets[0] === 127 || octets[0] >= 224) return null;
    if (octets[0] === 169 && octets[1] === 254) return null;
    return "IPv4";
  }
  if (trimmed.includes(":") && !trimmed.includes("/")) {
    const lower = trimmed.toLowerCase();
    if (lower === "::" || lower === "::1" || lower.startsWith("fe80") || lower.startsWith("ff")) return null;
    if (lower.split("::").length > 2) return null;
    const parts = lower.split(":").filter(Boolean);
    if (parts.length === 0 || parts.length > 8) return null;
    if (parts.every((seg) => IPV6_SEG_RE.test(seg))) return "IPv6";
  }
  return null;
}

function normalizeArch(raw: unknown): WindowsCpuArch {
  const s = typeof raw === "string" ? raw.trim().toLowerCase() : "";
  if (s === "amd64" || s === "x64" || s === "x86_64") return "amd64";
  if (s === "arm64" || s === "aarch64") return "arm64";
  if (s === "x86" || s === "i386") return "x86";
  return "unknown";
}

function normalizeProfile(raw: unknown): "Public" | "Private" | "DomainAuthenticated" | "Unknown" {
  const s = typeof raw === "string" ? raw.trim().toLowerCase() : "";
  if (s === "public") return "Public";
  if (s === "private") return "Private";
  if (s.includes("domain")) return "DomainAuthenticated";
  return "Unknown";
}

function normalizeAccountSource(raw: unknown, currentAccount: string): WindowsAccountSourceKind {
  const s = typeof raw === "string" ? raw.trim().toLowerCase() : "";
  if (s.includes("entra") || currentAccount.toLowerCase().startsWith("azuread\\")) return "MicrosoftEntra";
  if (s.includes("microsoft")) return "MicrosoftAccount";
  if (s === "domain" || s.includes("activedirectory")) return "Domain";
  if (s === "local") return "Local";
  return "Unconfirmed";
}

function normalizeSshdStatus(raw: unknown): "Running" | "Stopped" | "NotFound" | "Unknown" {
  const s = typeof raw === "string" ? raw.trim().toLowerCase() : "";
  if (s.startsWith("running")) return "Running";
  if (s.startsWith("stopped")) return "Stopped";
  if (s.startsWith("notfound")) return "NotFound";
  return "Unknown";
}

function normalizeStartType(raw: unknown): "Automatic" | "Manual" | "Disabled" | "Unknown" {
  const s = typeof raw === "string" ? raw.trim().toLowerCase() : "";
  if (s.includes("automatic")) return "Automatic";
  if (s.includes("manual")) return "Manual";
  if (s.includes("disabled")) return "Disabled";
  return "Unknown";
}

function sanitizeLabel(raw: unknown, fallback = ""): string {
  if (typeof raw !== "string") return fallback;
  const trimmed = raw.trim().slice(0, 80);
  if (!trimmed || !SAFE_LABEL_RE.test(trimmed)) return fallback;
  return trimmed;
}

function sanitizeUser(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.toLowerCase() === "root") return null;
  return SAFE_USER_RE.test(trimmed) ? trimmed : null;
}

function formatDestination(user: string | null, ip: string, family: "IPv4" | "IPv6"): string {
  const hostPart = family === "IPv6" ? `[${ip}]` : ip;
  return user ? `${user}@${hostPart}` : hostPart;
}

function buildWarnings(
  report: Omit<ParsedWindowsConnectionReport, "warnings">,
): ParsedWindowsConnectionReport["warnings"] {
  const warnings: ParsedWindowsConnectionReport["warnings"] = [
    "unverifiedCandidateData",
    "pinNotSupported",
  ];
  if (report.accountSource === "MicrosoftEntra") warnings.push("entraUnsupported");
  if (report.accountSource === "MicrosoftAccount") warnings.push("microsoftAccountUseShortName");
  if (report.isAdmin === true) warnings.push("adminUsesSharedAuthorizedKeys");
  if (report.sshdStatus === "NotFound") warnings.push("sshdNotFound");
  if (report.sshdStatus === "Stopped") warnings.push("sshdStopped");
  return warnings;
}

/**
 * Strictly parses a pasted or file-imported Windows connection query output
 * (either structured JSON v1 envelope or legacy key-value text) as UNVERIFIED
 * candidate data. Rejects oversized inputs, control characters, shell injection
 * payloads, and ignores any claimed host key fingerprints (DF-CLOSE-05 / R-10).
 */
export function parseWindowsConnectionReport(raw: string): WindowsReportParseResult {
  if (typeof raw !== "string") return { ok: false, error: "invalidFormat" };
  const trimmed = raw.trim();
  if (!trimmed) return { ok: false, error: "empty" };
  if (new TextEncoder().encode(trimmed).length > MAX_WINDOWS_REPORT_BYTES) {
    return { ok: false, error: "oversized" };
  }
  if (hasUnsafeControlChars(trimmed)) {
    return { ok: false, error: "unsafeContent" };
  }
  // Reject obvious command-injection / script paste attempts outside markers.
  if (/(?:^|\n)\s*(?:Invoke-Expression|iex\b|Start-Process|cmd\.exe|powershell\.exe)/i.test(trimmed)) {
    return { ok: false, error: "unsafeContent" };
  }

  // 1. Try structured JSON envelope first (between markers OR raw JSON object).
  const beginIdx = trimmed.indexOf(WINDOWS_REPORT_BEGIN_MARKER);
  const endIdx = trimmed.indexOf(WINDOWS_REPORT_END_MARKER);
  let jsonSlice: string | null = null;
  if (beginIdx !== -1 && endIdx > beginIdx) {
    jsonSlice = trimmed.slice(beginIdx + WINDOWS_REPORT_BEGIN_MARKER.length, endIdx).trim();
  } else if (trimmed.startsWith("{") && trimmed.endsWith("}")) {
    jsonSlice = trimmed;
  }

  if (jsonSlice) {
    try {
      const parsed = JSON.parse(jsonSlice) as Record<string, unknown>;
      if (!parsed || typeof parsed !== "object" || parsed.version !== 1) {
        return { ok: false, error: "invalidFormat" };
      }
      const computerName = sanitizeLabel(parsed.computerName, "Windows PC");
      const currentAccount = typeof parsed.currentAccount === "string"
        ? parsed.currentAccount.trim().slice(0, 128)
        : "";
      const localUsername = sanitizeUser(parsed.localUsername) ?? "";
      const accountSource = normalizeAccountSource(parsed.accountSource, currentAccount);
      const isAdmin = typeof parsed.isAdmin === "boolean" ? parsed.isAdmin : null;
      const osBuild = typeof parsed.osBuild === "number" && Number.isInteger(parsed.osBuild) && parsed.osBuild > 0
        ? parsed.osBuild
        : null;
      const cpuArch = normalizeArch(parsed.cpuArch);
      const sshdStatus = normalizeSshdStatus(parsed.sshdStatus);
      const sshdStartType = normalizeStartType(parsed.sshdStartType);
      const rawPorts = Array.isArray(parsed.sshdPorts) ? parsed.sshdPorts : [];
      const sshdPorts = [...new Set(
        rawPorts
          .map((p) => Number(p))
          .filter((p) => Number.isInteger(p) && p >= 1 && p <= 65535),
      )];
      if (sshdPorts.length === 0) sshdPorts.push(22);
      const primaryPort = sshdPorts[0];
      const firewallReadable = typeof parsed.firewallReadable === "boolean" ? parsed.firewallReadable : null;

      const rawCandidates = Array.isArray(parsed.candidates) ? parsed.candidates : [];
      const seenIps = new Set<string>();
      const candidates: WindowsReportCandidate[] = [];
      for (const entry of rawCandidates) {
        if (!entry || typeof entry !== "object") continue;
        const item = entry as Record<string, unknown>;
        const rawIp = typeof item.ip === "string" ? item.ip.trim().split("%")[0].trim() : "";
        const family = isSafeCandidateIp(rawIp);
        if (!family || seenIps.has(rawIp.toLowerCase())) continue;
        seenIps.add(rawIp.toLowerCase());
        const sshUser = accountSource === "MicrosoftEntra"
          ? null
          : sanitizeUser(item.sshUser) ?? (localUsername || null);
        candidates.push({
          interfaceAlias: sanitizeLabel(item.interfaceAlias, "Network"),
          networkProfile: normalizeProfile(item.networkProfile),
          addressFamily: family,
          ip: rawIp,
          sshUser,
          destination: formatDestination(sshUser, rawIp, family),
          port: primaryPort,
        });
        if (candidates.length >= MAX_REPORT_CANDIDATES) break;
      }
      if (candidates.length === 0) return { ok: false, error: "noCandidates" };
      const base: Omit<ParsedWindowsConnectionReport, "warnings"> = {
        version: 1,
        format: "json",
        computerName,
        currentAccount,
        localUsername,
        accountSource,
        isAdmin,
        osBuild,
        cpuArch,
        sshdStatus,
        sshdStartType,
        sshdPorts,
        firewallReadable,
        candidates,
      };
      return { ok: true, report: { ...base, warnings: buildWarnings(base) } };
    } catch {
      return { ok: false, error: "invalidFormat" };
    }
  }

  // 2. Fallback: parse legacy human-readable key-value text output.
  let computerName = "Windows PC";
  let currentAccount = "";
  let localUsername = "";
  let accountSource: WindowsAccountSourceKind = "Unconfirmed";
  let sshdStatus: "Running" | "Stopped" | "NotFound" | "Unknown" = "Unknown";
  let sshdStartType: "Automatic" | "Manual" | "Disabled" | "Unknown" = "Unknown";
  let osBuild: number | null = null;
  let cpuArch: WindowsCpuArch = "unknown";
  const sshdPorts: number[] = [];
  const seenIps = new Set<string>();
  const candidates: WindowsReportCandidate[] = [];

  for (const line of trimmed.split(/\r?\n/)) {
    const clean = line.trim();
    if (!clean) continue;
    const compMatch = /^ComputerName\s*:\s*(.+)$/i.exec(clean);
    if (compMatch) {
      computerName = sanitizeLabel(compMatch[1], "Windows PC");
      continue;
    }
    const acctMatch = /^CurrentAccount\s*:\s*([^\s(]+)/i.exec(clean);
    if (acctMatch) {
      currentAccount = acctMatch[1].trim().slice(0, 128);
      continue;
    }
    const localMatch = /^LocalUsername\s*:\s*([^\s(]+)(?:\s*\(Source:\s*([^)]+)\))?/i.exec(clean);
    if (localMatch) {
      localUsername = sanitizeUser(localMatch[1]) ?? "";
      accountSource = normalizeAccountSource(localMatch[2], currentAccount);
      continue;
    }
    const osMatch = /^OSBuild\s*\/\s*Arch\s*:\s*(\d+)\s*\/\s*([A-Za-z0-9_]+)/i.exec(clean);
    if (osMatch) {
      osBuild = Number(osMatch[1]);
      cpuArch = normalizeArch(osMatch[2]);
      continue;
    }
    const sshdMatch = /^OpenSSH\s*\(sshd\)\s*:\s*(.+)$/i.exec(clean);
    if (sshdMatch) {
      sshdStatus = normalizeSshdStatus(sshdMatch[1]);
      sshdStartType = normalizeStartType(sshdMatch[1]);
      continue;
    }
    const portMatch = /^(?:SSHListeningPorts|DefaultSSHPort)\s*:\s*([\d,\s]+)/i.exec(clean);
    if (portMatch) {
      for (const part of portMatch[1].split(",")) {
        const p = Number(part.trim());
        if (Number.isInteger(p) && p >= 1 && p <= 65535 && !sshdPorts.includes(p)) {
          sshdPorts.push(p);
        }
      }
      continue;
    }
    const candMatch = /^-\s*\[([^|\]]+)\|\s*([^|\]]+)(?:\|\s*(IPv4|IPv6))?\]\s*(?:IPv4:\s*)?([^\s]+)(?:\s*->\s*SSH:\s*([^\s@]+)@[^\s]+)?/i.exec(clean);
    if (candMatch) {
      const alias = sanitizeLabel(candMatch[1], "Network");
      const profile = normalizeProfile(candMatch[2]);
      const ip = candMatch[4].trim().split("%")[0].trim();
      const family = isSafeCandidateIp(ip);
      if (!family || seenIps.has(ip.toLowerCase())) continue;
      seenIps.add(ip.toLowerCase());
      const sshUser = accountSource === "MicrosoftEntra"
        ? null
        : sanitizeUser(candMatch[5]) ?? (localUsername || null);
      const port = sshdPorts[0] ?? 22;
      candidates.push({
        interfaceAlias: alias,
        networkProfile: profile,
        addressFamily: family,
        ip,
        sshUser,
        destination: formatDestination(sshUser, ip, family),
        port,
      });
      if (candidates.length >= MAX_REPORT_CANDIDATES) break;
    }
  }

  if (candidates.length === 0) return { ok: false, error: "noCandidates" };
  if (sshdPorts.length === 0) sshdPorts.push(22);
  for (const c of candidates) c.port = sshdPorts[0];

  const base: Omit<ParsedWindowsConnectionReport, "warnings"> = {
    version: 1,
    format: "legacyText",
    computerName,
    currentAccount,
    localUsername,
    accountSource,
    isAdmin: null,
    osBuild,
    cpuArch,
    sshdStatus,
    sshdStartType,
    sshdPorts,
    firewallReadable: null,
    candidates,
  };
  return { ok: true, report: { ...base, warnings: buildWarnings(base) } };
}
