// Read-only PowerShell helper to inspect existing account, IPv4 candidates, and sshd status
// on a target Windows computer without requiring elevation or mutating system state.
export const WINDOWS_CONNECTION_QUERY_COMMAND = [
  "$comp = $env:COMPUTERNAME",
  "$who = (& whoami).Trim()",
  "$user = $env:USERNAME",
  "$domain = $env:USERDOMAIN",
  "$localAccount = if (Get-Command Get-LocalUser -ErrorAction SilentlyContinue) { Get-LocalUser -Name $user -ErrorAction SilentlyContinue } else { $null }",
  "$source = if ($localAccount -and $localAccount.PrincipalSource) { [string]$localAccount.PrincipalSource } elseif ($domain -and $domain -ne $comp) { 'DomainOrEntra' } else { 'Local' }",
  '$sshUser = if ($domain -and $domain -ne $comp) { "$domain\\$user" } else { $user }',
  "$sshd = Get-Service -Name sshd -ErrorAction SilentlyContinue",
  '$sshdText = if ($sshd) { "$($sshd.Status) (StartType: $($sshd.StartType))" } else { \'NotInstalled\' }',
  'Write-Host "ComputerName      : $comp"',
  'Write-Host "CurrentAccount    : $who"',
  'Write-Host "LocalUsername     : $user (Source: $source)"',
  'Write-Host "OpenSSH (sshd)    : $sshdText"',
  'Write-Host "DefaultSSHPort    : 22 (enter actual port if customized in sshd_config)"',
  "$ips = @(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {",
  "  $_.IPAddress -and $_.IPAddress -ne '0.0.0.0' -and $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' -and $_.AddressState -ne 'Invalid'",
  "} | Sort-Object InterfaceIndex, IPAddress)",
  "if ($ips.Count -eq 0) {",
  "  Write-Host 'IPv4Candidates    : None found (check network connection)'",
  "} else {",
  "  Write-Host 'IPv4Candidates    : (choose the adapter reachable from your client PC; local IP != remotely reachable)'",
  "  foreach ($ip in $ips) {",
  '    Write-Host ("  - [{0}] IPv4: {1}  ->  SSH: {2}@{1}" -f $ip.InterfaceAlias, $ip.IPAddress, $sshUser)',
  "  }",
  "}",
].join("\n");

export const WINDOWS_SSH_ADDRESS_EXAMPLES = {
  localAccount: "alice@192.168.1.24",
  domainAccount: "CONTOSO\\alice@192.168.10.50",
  defaultPort: 22,
} as const;
