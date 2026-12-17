import { onBeforeUnmount, onMounted, ref } from "vue";
import { invoke, isTauri } from "@tauri-apps/api/core";
import type { ProxyEndpoint } from "../../shared/types";
import type { RemoteToolId } from "./tool-adapters";
export interface BridgeSummary { reconnectState?: "idle" | "waiting" | "retrying" | "attentionRequired" }
export type BridgeStatus = "disconnected" | "connecting" | "connected" | "stale" | "unavailable" | "error";
export type PostConnectStatus = "idle" | "preparing" | "ready" | "partial";
export type RemoteRuntimeState = "pending" | "preparing" | "launched" | "ready" | "warning";
export type VscodeNetworkPolicy = "followActiveProxy" | "directServerNetwork" | "preserveExisting";
export interface PhaseTiming { phase:string; durationMs:number; outcome:string }
export type DiagnosticState = "notTested" | "testing" | "passed" | "failed";
export type BridgeErrorCategory = "network" | "ssh" | "authentication" | "conflict" | "unsupported" | "unavailable" | "invalidResponse" | "invalidLocalProfile" | "localRouteInactive" | "unsafePath" | "dependencyMissing" | "writeFailed" | "verificationFailed" | "rolledBack" | "rollbackFailed" | "unknown";
export interface DiagnosticObservation { state:DiagnosticState; checkedAt:number|null; errorCode:BridgeErrorCategory|null; durationMs:number|null }
export interface DiagnosticSnapshot { generalProxyEgress:DiagnosticObservation; aiRouteVerification:DiagnosticObservation; serverDirect?:DiagnosticObservation; serverInternet?:"reachable"|"unreachable"|"unknown"|null }
export interface SecuritySnapshot { generalProxyAuth:"none"; aiRouteAuth:"session"; remoteBindScope:"loopback"; shellScope:"sessionOnly" }
export interface RuntimeDiagnostics { running:boolean; observations:DiagnosticSnapshot; ssh:BridgeStatus; vscode:RemoteRuntimeState; serverInternet:"reachable"|"unreachable"|"unknown"|null }
export interface BridgeSummary { diagnostics?:DiagnosticSnapshot; security?:SecuritySnapshot }
export interface BridgeSummary { sessionEnvironmentCommand?:string|null }
export type UserProxyPortState = "unknown" | "matched" | "mismatch" | "notSet" | "disabled" | "invalidSettings" | "readFailed" | "unsupportedProxy" | "notCompared";
export interface BridgeEvent { timestamp:number; level:"info"|"warning"|"error"; component:"ssh"|"generalProxy"|"aiRoute"|"sessionEnvironment"|"vscode"|"codex"|"claude"|"skills"; action:"connect"|"disconnect"|"transportLost"|"reconnect"|"serverDirect"|"egressTest"|"toolVerify"|"toolDiscovery"|"environmentSetup"|"vscodeSetup"|"toolSetup"|"credentialClear"|"enable"|"disable"|"migrate"; outcome:"success"|"warning"|"failed"|"started"; errorCode:BridgeErrorCategory|null; durationMs:number|null }
export type RemoteTargetSource = "openssh" | "vscode" | "mobaxterm" | "manual";
export type SshAuthMode = "nonInteractive" | "interactive";
export type SshAuthMethod = "identityFile" | "agent" | "password" | "keyboardInteractive" | "unknown";
export interface SshAuthState { mode: SshAuthMode; method: SshAuthMethod; authenticated: boolean; passwordStored: boolean }
export type SshAuthOperation = "check" | "connect" | "probePlatform";
export type SshPromptType = "password" | "keyPassphrase" | "hostKeyConfirmation" | "verificationCode" | "keyboardInteractive" | "unknown";
export type SshAuthSessionStatus = "starting" | "waitingPrompt" | "waitingUser" | "submitting" | "waitingServer" | "authenticated" | "succeeded" | "promptUnavailable" | "failed";
export interface SshAuthPrompt { id: string; type: SshPromptType; message: string; secret: boolean; attempt: number; target: string | null; fingerprint: string | null }
export interface SshPtyDiagnostic { bytesReceived: number; printableBytes: number; cprRequests: number; promptDetected: boolean; authMarkerDetected: boolean; remoteResultDetected: boolean; outputClosed: boolean }
export interface SshAuthSnapshot { sessionId: string; operation: SshAuthOperation; status: SshAuthSessionStatus; auth: SshAuthState; prompt: SshAuthPrompt | null; diagnostic: SshPtyDiagnostic; error: string | null }
export interface SshAuthOutcome { operation: SshAuthOperation; ports: PortAllocation | null; summary: BridgeSummary | null; platform?: TargetPlatformProbe }
export interface RemoteTarget { id: string; displayName: string; source: RemoteTargetSource; sourceLabel: string; configPath: string; sshAlias: string | null; host: string | null; user: string | null; port: number | null; identityFile: string | null; authenticationMethod: SshAuthMethod; available: boolean; compatibility: "compatible" | "unsupported"; unavailableReason: string | null; canOpenVscode: boolean; canOpenMobaxterm: boolean }
export interface ManualConnectionInput { displayName:string; destination:string; port:number; authentication:"automatic"|"password"|"identityFile"; identityFile:string|null }
export interface BridgeEndpoint { local: ProxyEndpoint; remotePort: number }
export type RemoteToolVerification = "notConfigured" | "verifyPending" | "verified" | "authenticationRequired" | "routeUnavailable" | "timedOut" | "failed";
export type RemoteToolInstallState = "unknown" | "checking" | "installed" | "missing" | "unsupported" | "broken";
export type RemoteToolInstallError = "cliMissing" | "cliUnsupported" | "cliBroken" | "dependencyMissing" | "sshUnavailable" | "remoteUnsupported";
export interface RemoteToolInstallation { tool:RemoteToolId; state:RemoteToolInstallState; version:string|null; checkedAt:number|null; errorCode:RemoteToolInstallError|null; extensionState?:RemoteToolInstallState; extensionVersion?:string|null }
export interface RemoteInstallCapabilities { curl:boolean; npm:boolean; brew:boolean; nodeVersion:string|null }
export interface RemoteToolDiscoverySnapshot { tools:RemoteToolInstallation[]; capabilities:RemoteInstallCapabilities }
export interface BridgeSummary { toolInstallations?:RemoteToolInstallation[]; installCapabilities?:RemoteInstallCapabilities }
export interface RemoteToolState { id: RemoteToolId; displayName: string; configured: boolean; verification: RemoteToolVerification; verificationSupported: boolean; supportedRouteModes: "ccSwitch"[]; requestPolicy: "passthrough"; configProjection: "routeOnly" | "routeAndClientProfile" }
export type ProfileSyncState = "disabled" | "notStarted" | "synced" | "localChanged" | "remoteChanged" | "conflict" | "invalidLocalProfile" | "remoteUnavailable" | "restartRequired";
export interface RemoteBridgeModelSettings { followLocalCodexProfile:boolean; profileState:ProfileSyncState; model:string|null; profileHash:string|null }
export interface ToolVerificationResult { tool: RemoteToolId; verification: RemoteToolVerification }
export interface BridgeSummary { status: BridgeStatus; target: RemoteTarget | null; proxy: BridgeEndpoint | null; runtimeExpectedProxyPort?: number | null; runtimeProxyMatch?: UserProxyPortState; cc: BridgeEndpoint | null; proxyStatus: BridgeStatus | null; ccStatus: BridgeStatus | null; activeProxyRevision: number | null; environment: string; codexConfigured: boolean; claudeConfigured: boolean; codexProfileState?: ProfileSyncState; claudeProfileState?: ProfileSyncState; tools?: RemoteToolState[]; codexExtension?: string | null; claudeExtension?: string | null; error: string | null; sshAuth: SshAuthState; postConnectStatus?:PostConnectStatus; sessionEnvironmentState?:RemoteRuntimeState; vscodeState?:RemoteRuntimeState; vscodeNetworkPolicy?:VscodeNetworkPolicy; codexState?:RemoteRuntimeState; claudeState?:RemoteRuntimeState; skillsState?:RemoteRuntimeState; postConnectError?:string|null; timings?:PhaseTiming[] }
export interface BridgeRequest { targetId: string; proxyPort: number | null; ccPort: number | null; ccLocalPort: number; expectedRevision: number }
export type TargetPlatform = "linux" | "windows" | "unknown" | "unsupported";
export type WindowsApprovalState = "unreviewed" | "approved" | "expired" | "revoked";
export type RemoteWindowsShell = "cmd" | "powershell51" | "pwsh7";
export type WindowsAiState = "notEnabled" | "awaitingAuthorization" | "preparing" | "prepared" | "unavailable" | "configurationConflict" | "closed" | "invalidated" | "cleanupIncomplete" | "cleanupFailed";
export interface WindowsBridgeView {
  transport: "notPrepared" | "preparing" | "awaitingAuthorization" | "verifyingListener" | "connected" | "authorizationExpired" | "revoked" | "unavailable" | "closing" | "disconnected" | "closedAbnormally" | "cleanupIncomplete";
  terminal: "unprepared" | "awaitingEnvironment" | "prepared" | "unavailable" | "closed";
  ai?: WindowsAiState;
  approvalState?: WindowsApprovalState;
  remotePort?: number;
  supportedShells?: RemoteWindowsShell[];
  activeShell?: RemoteWindowsShell;
}
export interface TargetPlatformProbe {
  targetId: string;
  platform: TargetPlatform;
  status: "confirmed" | "unknown";
  shell?: "cmd" | "powerShell";
  windowsBridge?: WindowsBridgeView;
}
export type NetworkMigrationState = "idle" | "switching" | "paused" | "cleanupIncomplete";
export interface NetworkMigrationCandidate {
  candidateId: string;
  clientName: string;
  host: string;
  port: number;
  protocol: ProxyEndpoint["protocol"];
  protocolCompatible: boolean;
  sameClientIdentity: boolean;
  revision: number;
}
export type AiMigrationState = "idle" | "switching" | "paused" | "cleanupIncomplete";
export type CcCompatibilityStatus =
  | "compatible"
  | "unknownVersion"
  | "incompatibleVersion"
  | "directModeOnly"
  | "aggregationUnsupported"
  | "healthFailed"
  | "untrustedProcess"
  | "unsupportedPlatform";
export type CcRouteMode = "routing" | "direct" | "aggregation" | "unknown";
export interface AiMigrationCandidate {
  instanceId: string;
  installIdentity: string;
  localPort: number;
  version?: string | null;
  contractId?: string | null;
  sameInstallIdentity: boolean;
  compatible: boolean;
  serviceRevision: number;
  scanSeq: number;
  errorCode?: string | null;
}
export interface PendingConfigRecovery {
  targetId: string;
  tool: RemoteToolId;
  configPath: string;
  reason: string;
  generation: number;
}
export interface BridgeSummary {
  targetPlatform?: TargetPlatform;
  windowsBridge?: WindowsBridgeView;
  routeGeneration?: number;
  networkMigrationState?: NetworkMigrationState;
  networkMigrationCandidate?: NetworkMigrationCandidate | null;
  aiRouteGeneration?: number;
  aiMigrationState?: AiMigrationState;
  aiMigrationCandidate?: AiMigrationCandidate | null;
  pendingConfigRecoveries?: PendingConfigRecovery[];
}
export type BridgeCapability = "proxy" | "cc";
export interface BridgeCapabilityChange { targetId: string; capability: BridgeCapability; enabled: boolean; expectedRevision: number; ccLocalPort: number }
export type TargetPlatformKind = "windows" | "linux" | "macOsReserved" | "unknown";
export type ExitRestoreModeKind = "fullRestore" | "partialRestore" | "retainConfiguration";
export type ExitRestoreMode =
  | { mode: "fullRestore" }
  | { mode: "partialRestore"; retainResourceIds: string[] }
  | { mode: "retainConfiguration" };
export type ManagedResourceKind =
  | "openSshServerInstall"
  | "sshdServiceState"
  | "sshdStartupType"
  | "firewallRule"
  | "networkProfileCategory"
  | "knownHostsEntry"
  | "dedicatedAuthorizedKey"
  | "helperStaticFiles"
  | "aiToolConfig"
  | "aiToolTemplate"
  | "projectedSkill";
export type ResourceOwnership = "managedBySession" | "retainedFromPriorSession" | "externalManual";
export type PrivilegeLevel = "user" | "elevatedAdmin";
export type ResourceState = "prepared" | "applied" | "retained" | "restoring" | "restored" | "conflict" | "pending" | "failed" | "manualOnly";
export type PreviewItemAction = "restore" | "retain" | "manualOnly";
export type PreviewExecutableStatus =
  | "willRestore"
  | "willRetain"
  | "alreadyRestored"
  | "needsReadVerification"
  | "conflictSkipped"
  | "manualOnly"
  | "platformBlocked";
export type ReadReason = "offline" | "permissionDenied" | "unsupported" | "readFailed" | "missingBaseline" | "corruptState";
export type ObservationStatus = "liveVerified" | "staleCached" | "offline" | "permissionDenied" | "unsupported" | "readFailed";
export type CompareState = "alreadyRestored" | "matchesWritten" | "externalConflict" | "unmanagedOrUnknown" | "unverified";
export type ExecutionClass = "localDirect" | "remoteUser" | "remoteElevated" | "targetOneShot" | "manualOnly";
export type ExecutionOutcome =
  | "verifiedRestored"
  | "alreadyRestored"
  | "dispatchedUnverified"
  | "deliveryUnknown"
  | "retained"
  | "manualRequired"
  | "pending"
  | "conflictSkipped"
  | "failed";
export type RecoveryRisk = "mayInterruptSsh" | "mayInterruptRemoteDesktop" | "requiresAdminPrivilege" | "offlinePending";
export type DiffValue =
  | { kind: "absent" }
  | { kind: "unknown"; reason: ReadReason }
  | { kind: "serviceState"; state: "running" | "stopped" | "unknown" }
  | { kind: "startupType"; state: "automatic" | "manual" | "disabled" | "unknown" }
  | { kind: "networkCategory"; category: "public" | "private" | "domainAuthenticated" | "unknown" }
  | { kind: "packageState"; state: "installed" | "notInstalled" | "unknown" }
  | { kind: "managedRule"; present: boolean; port: number; profile: "public" | "private" | "domain" | "any" | "unknown" }
  | { kind: "managedKey"; present: boolean; fingerprintHint: string }
  | { kind: "configState"; state: "original" | "managedRoute" | "externalModified" | "absent" | "unknown" }
  | { kind: "managedFiles"; count: number; state: "original" | "managedRoute" | "externalModified" | "absent" | "unknown" }
  | { kind: "redacted" };
export interface DependencyConflict { resourceId: string; dependsOnId: string; code: string }
export interface RestorePreviewItem {
  resourceId: string;
  kind: ManagedResourceKind;
  scope: string;
  ownership: ResourceOwnership;
  privilege: PrivilegeLevel;
  state: ResourceState;
  autoRestorable: boolean;
  retainable: boolean;
  defaultRetain: boolean;
  selectedAction: PreviewItemAction;
  executableStatus?: PreviewExecutableStatus;
  nonRestorableReason?: string | null;
  dependencies?: string[];
  manualGuidance?: string | null;
  original?: DiffValue;
  sessionBefore?: DiffValue | null;
  written?: DiffValue;
  current?: DiffValue;
  desired?: DiffValue;
  observedAt?: number | null;
  observationStatus?: ObservationStatus;
  compareState?: CompareState;
  executionClass?: ExecutionClass;
  risks?: RecoveryRisk[];
  unmodifiedPreexisting?: boolean;
}
export interface RestorePreview {
  planId?: string;
  deviceId: string;
  targetDisplayName?: string | null;
  targetAddress?: string | null;
  platform: TargetPlatformKind;
  generation: number;
  journalRevision?: number;
  changeSetDigest: string;
  mode: ExitRestoreModeKind;
  observedAt?: number;
  expiresAt?: number;
  isLiveSession?: boolean;
  targetReachable?: boolean;
  dataPlaneCutoffAlways: boolean;
  items: RestorePreviewItem[];
  conflicts: DependencyConflict[];
  risks?: RecoveryRisk[];
  canExecute: boolean;
}
export interface RestoreItemResult {
  resourceId: string;
  kind: ManagedResourceKind;
  scope: string;
  finalState: ResourceState;
  outcome?: ExecutionOutcome;
  verified?: boolean;
  original?: DiffValue;
  current?: DiffValue;
  desired?: DiffValue;
  reason?: string | null;
  manualGuidance?: string | null;
}
export interface RestoreReport {
  planId?: string | null;
  deviceId: string;
  generation: number;
  mode: ExitRestoreModeKind;
  dataPlaneClosed: boolean;
  cleanupIncomplete?: boolean;
  haltedByRevocation: boolean;
  verifiedCount?: number;
  dispatchedUnverifiedCount?: number;
  deliveryUnknownCount?: number;
  retainedCount?: number;
  attentionCount?: number;
  items: RestoreItemResult[];
}
export interface DeviceRecoverySummary {
  version: number;
  deviceId: string;
  platform: TargetPlatformKind;
  defaultMode: ExitRestoreModeKind;
  defaultRetainKinds: ManagedResourceKind[];
  revision: number;
  updatedAt: number;
  activeCount: number;
  retainedCount: number;
  pendingCount: number;
  conflictCount: number;
  manualCount: number;
  hasRestorable: boolean;
}
export interface DisconnectWithModeRequest {
  confirmed: boolean;
  planId?: string;
  generation: number;
  changeSetDigest: string;
  mode: ExitRestoreMode;
}
export interface DisconnectWithModeResult {
  summary: BridgeSummary;
  report: RestoreReport;
}
export interface CandidateEndpointProbeInput {
  host: string;
  port: number;
}

export interface CandidateEndpointProbeResult {
  host: string;
  port: number;
  reachable: boolean;
  latencyMs?: number | null;
  error?: string | null;
}

export interface RestoreRetainedRequest {
  deviceId: string;
  planId?: string;
  expectedRevision: number;
  changeSetDigest: string;
  mode: ExitRestoreMode;
}
export interface PortAllocation { proxyPort: number; ccPort: number; runtimeExpectedProxyPort?: number | null; runtimePortConflict?: boolean }
export interface CcDetection {
  state: "confirmed" | "listeningUnknown" | "notDetected";
  localPort: number;
  service?: "notRunning" | "notListening" | "uncertain" | "recognized" | "unavailable";
  revision?: number;
  version?: string | null;
  compatibility?: CcCompatibilityStatus;
  contractId?: string | null;
  routeMode?: CcRouteMode;
  instanceId?: string | null;
  installIdentity?: string | null;
  installed?: boolean;
  candidateCount?: number;
  errorCode?: string | null;
  scanSeq?: number;
}
export interface RemoteNetworkObservation { serverInternet: "reachable" | "unreachable" | "unknown" }
export type SkillProjectionState = "notSynced" | "synced" | "localChanged" | "conflict" | "unavailable";
export interface RemoteSkill { id:string; tool:RemoteToolId; name:string; hash:string; fileCount:number; totalSize:number; state:SkillProjectionState; enabled:boolean }
export interface ConfigPreview { id: string; tool: RemoteToolId; path: string; before: string; after: string; version: string; launch: string; alias:string; restore:boolean; existingConfig:boolean; routeUpdate:boolean; permissionHardening:boolean }
export type VscodeRemoteContextStatus = "detected" | "ambiguous" | "unsupported";
export type ExtensionLocationState = "locationUnknown" | "activeUnknown" | "remoteConfirmed";
export interface VscodeRemoteContext {
  status: VscodeRemoteContextStatus;
  edition: "stable" | "insiders" | "legacy" | "custom" | "unknown";
  serverRoot: string;
  serverVersion: string;
  serverVersions: string[];
  dataPath: string;
  remoteSettingsPath: string;
  extensionRoot: string;
  evidence: "defaultStableRoot" | "defaultInsidersRoot" | "legacyRoot" | "agentFolderEnvironment" | "multipleServerRoots" | "noServerRoot";
  confidence: "high" | "medium" | "low";
  candidateCount: number;
}
export interface ExtensionCapability {
  tool: RemoteToolId;
  detected: boolean;
  supported: boolean;
  version: string;
  versions: string[];
  runtimeVersion: string;
  runtimeVersions: string[];
  candidateCount: number;
  location: Exclude<ExtensionLocationState, "remoteConfirmed">;
  configuration: "configured" | "notConfigured" | "conflict" | "unknown";
}
export interface ExtensionInspection { user: string; contextHash: string; vscode: VscodeRemoteContext; extensions: ExtensionCapability[] }
export interface ExtensionPreview { id: string; alias: string; tool: RemoteToolId; path: string; version: string; runtimeVersion: string; port: number; previousPort: number | null; originalExists: boolean; restore: boolean; loginPromptChange: "add" | "unchanged" | "overrideFalse" | null }
export const emptySummary = (): BridgeSummary => ({ status:"disconnected", target:null, proxy:null, cc:null, proxyStatus:null, ccStatus:null, activeProxyRevision:null, environment:"", codexConfigured:false, claudeConfigured:false, error:null, sshAuth:{mode:"nonInteractive",method:"unknown",authenticated:false,passwordStored:false} });
export const targetLabel = (target:RemoteTarget|null|undefined) => target ? `${target.displayName} · ${target.sourceLabel}` : "";
export const remoteBackend = {
  discoverTools: (targetId:string) => invoke<RemoteToolDiscoverySnapshot>("remote_bridge_discover_tools", {targetId}),
  runDiagnostics: () => invoke<RuntimeDiagnostics>("remote_bridge_run_diagnostics"),
  diagnosticsSnapshot: () => invoke<RuntimeDiagnostics>("remote_bridge_diagnostics_snapshot"),
  logStatus: () => invoke<{available:boolean}>("remote_bridge_log_status"),
  openLogDirectory: () => invoke<void>("remote_bridge_open_log_directory"),
  clearLogs: () => invoke<void>("remote_bridge_clear_logs"),
  events: (limit=50) => invoke<BridgeEvent[]>("remote_bridge_events", {limit}),
  modelSettings: () => invoke<RemoteBridgeModelSettings>("remote_bridge_model_settings"),
  saveModelSettings: (settings: { followLocalCodexProfile:boolean }) => invoke<RemoteBridgeModelSettings>("remote_bridge_save_model_settings", { settings }),
  extensionInspect: (targetId: string) => invoke<ExtensionInspection>("remote_bridge_extension_inspect", { targetId }),
  extensionPreview: (selection: { alias: string; tool: RemoteToolId; contextHash: string; remoteConfirmed: boolean; restore: boolean }) => invoke<ExtensionPreview>("remote_bridge_extension_preview", { selection }),
  extensionApply: (id: string) => invoke<void>("remote_bridge_extension_apply", { id, confirmed: true }),
  targets: () => invoke<RemoteTarget[]>("remote_bridge_targets"),
  probeTargetPlatform: (targetId: string, probeId?: string | null) => invoke<TargetPlatformProbe>("remote_bridge_probe_target_os", { targetId, probeId: probeId ?? null }),
  cancelProbe: (targetId: string | null = null, probeId: string | null = null) => invoke<void>("remote_bridge_cancel_probe", { targetId, probeId }),
  windowsStatus: (targetId: string) => invoke<WindowsBridgeView>("remote_bridge_windows_status", { targetId }),
  launchWindowsTerminal: (shell: RemoteWindowsShell, workingDir: string | null = null) => invoke<BridgeSummary>("remote_bridge_launch_windows_terminal", { shell, workingDir }),
  closeWindowsTerminal: () => invoke<BridgeSummary>("remote_bridge_close_windows_terminal"),
  addConnection: (input:ManualConnectionInput) => invoke<RemoteTarget>("remote_bridge_add_connection", { input }),
  pickIdentityFile: (initialPath: string | null = null) => invoke<string | null>("remote_bridge_pick_identity_file", { initialPath }),
  updateConnection: (id:string, input:ManualConnectionInput) => invoke<RemoteTarget>("remote_bridge_update_connection", { id, input }),
  removeConnection: (id:string) => invoke<void>("remote_bridge_remove_connection", { id }),
  summary: () => invoke<BridgeSummary>("remote_bridge_summary"),
  skills: () => invoke<RemoteSkill[]>("remote_bridge_skills"),
  enableSkill: (id:string) => invoke<RemoteSkill>("remote_bridge_enable_skill", { id }),
  disableSkill: (id:string) => invoke<RemoteSkill>("remote_bridge_disable_skill", { id }),
  check: (targetId: string) => invoke<PortAllocation>("remote_bridge_check", { targetId }),
  checkNetwork: (targetId: string) => invoke<RemoteNetworkObservation>("remote_bridge_check_network", { targetId }),
  sshAuthBegin: (operation: SshAuthOperation, targetId: string, request: BridgeRequest | null = null) => invoke<SshAuthSnapshot>("ssh_auth_begin", { operation, targetId, request }),
  sshAuthState: (sessionId: string) => invoke<SshAuthSnapshot>("ssh_auth_state", { sessionId }),
  sshAuthSubmit: (sessionId: string, promptId: string, response: string) => invoke<SshAuthSnapshot>("ssh_auth_submit", { sessionId, promptId, response }),
  sshAuthConfirmHost: (sessionId: string, promptId: string) => invoke<SshAuthSnapshot>("ssh_auth_confirm_host", { sessionId, promptId }),
  sshAuthFinish: (sessionId: string) => invoke<SshAuthOutcome>("ssh_auth_finish", { sessionId }),
  sshAuthCancel: (sessionId: string) => invoke<void>("ssh_auth_cancel", { sessionId }),
  allocatePorts: (targetId: string, preferDefaults = true) => invoke<PortAllocation>("remote_bridge_allocate_ports", { targetId, preferDefaults }),
  detectCc: (localPort: number, discover = false) => invoke<CcDetection>("remote_bridge_detect_cc", { localPort, discover }),
  preview: (request: BridgeRequest) => invoke<BridgeSummary>("remote_bridge_preview", { request }),
  connect: (request: BridgeRequest) => invoke<BridgeSummary>("remote_bridge_connect", { request, confirmed:true }),
  disconnect: () => invoke<BridgeSummary>("remote_bridge_disconnect", { confirmed:true }),
  setCapability: (change: BridgeCapabilityChange) => invoke<BridgeSummary>("remote_bridge_set_capability", { change, confirmed:true }),
  migrateProxy: (candidateId: string, expectedRevision: number) => invoke<BridgeSummary>("remote_bridge_migrate_proxy", { candidateId, expectedRevision, confirmed: true }),
  migrateAi: (candidateInstanceId: string | null, targetPort: number | null, expectedRevision: number, allowInstanceSwitch = false) =>
    invoke<BridgeSummary>("remote_bridge_migrate_ai", { candidateInstanceId, targetPort, expectedRevision, confirmed: true, allowInstanceSwitch }),
  retryReconnect: () => invoke<BridgeSummary>("remote_bridge_retry_reconnect"),
  test: () => invoke<void>("remote_bridge_test"),
  launchProxyTerminal: () => invoke<void>("remote_bridge_launch_proxy_terminal"),
  sessionEnvironmentCommand: () => invoke<string>("remote_bridge_session_environment_command"),
  launchManualTerminal: () => invoke<void>("remote_bridge_launch_manual_terminal"),
  clearSessionCredential: () => invoke<void>("remote_bridge_clear_session_credential"),
  configPreview: (tool: RemoteToolId) => invoke<ConfigPreview>("remote_bridge_config_preview", { tool }),
  configApply: (id: string) => invoke<void>("remote_bridge_config_apply", { id, confirmed:true }),
  configRestorePreview: (targetId:string, tool:RemoteToolId) => invoke<ConfigPreview>("remote_bridge_config_restore_preview", { targetId,tool }),
  configRestore: (id: string) => invoke<void>("remote_bridge_config_restore", { id, confirmed:true }),
  toolVerify: (tool: RemoteToolId) => invoke<ToolVerificationResult>("remote_bridge_tool_verify", { tool }),
  openVscode: (targetId:string) => invoke<string | null>("remote_bridge_open_vscode",{targetId}),
  setVscodeNetworkPolicy: (policy: VscodeNetworkPolicy) => invoke<BridgeSummary>("remote_bridge_set_vscode_network_policy", { policy }),
  openVscodeSettings: () => invoke<void>("remote_bridge_open_vscode_settings"),
  revealTargetConfig: (targetId:string) => invoke<void>("remote_bridge_reveal_target_config",{targetId}),
  openTargetConfig: (targetId:string) => invoke<void>("remote_bridge_open_target_config",{targetId}),
  launchMobaxterm: (targetId:string) => invoke<void>("remote_bridge_launch_mobaxterm", { targetId }),
  disconnectPreview: (mode: ExitRestoreMode, useDefaultRetain = false) => invoke<RestorePreview>("remote_bridge_disconnect_preview", { mode, useDefaultRetain }),
  restoreRetainedPreview: (deviceId: string, platform: TargetPlatformKind | undefined, mode: ExitRestoreMode, useDefaultRetain = false) => invoke<RestorePreview>("remote_bridge_restore_retained_preview", { deviceId, platform, mode, useDefaultRetain }),
  disconnectWithMode: (request: DisconnectWithModeRequest) => invoke<DisconnectWithModeResult>("remote_bridge_disconnect_with_mode", { request }),
  deviceRecoveryProfile: (deviceId: string, platform?: TargetPlatformKind) => invoke<DeviceRecoverySummary>("remote_bridge_device_recovery_profile", { deviceId, platform }),
  saveRestorePreference: (deviceId: string, platform: TargetPlatformKind | undefined, defaultMode: ExitRestoreModeKind, defaultRetainKinds: ManagedResourceKind[]) => invoke<DeviceRecoverySummary>("remote_bridge_save_restore_preference", { deviceId, platform, defaultMode, defaultRetainKinds }),
  restoreRetained: (request: RestoreRetainedRequest) => invoke<RestoreReport>("remote_bridge_restore_retained", { request }),
  probeCandidateEndpoints: (candidates: CandidateEndpointProbeInput[]) => invoke<CandidateEndpointProbeResult[]>("remote_bridge_probe_candidate_endpoints", { candidates }),
};
export function useRemoteBridge() {
  const summary = ref<BridgeSummary>(emptySummary());
  const ccDetection = ref<CcDetection | null>(null);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let ccTimer: ReturnType<typeof setTimeout> | undefined;
  let ccPending: Promise<void> | undefined;
  let summarySeq = 0;
  let ccSeq = 0;
  let disposed=false;
  async function refresh() {
    if (!isTauri()) return;
    const seq = ++summarySeq;
    try {
      const next = await remoteBackend.summary();
      if (!disposed && seq === summarySeq) {
        const windowsApprovedLive = next.targetPlatform === "windows"
          && next.windowsBridge?.approvalState === "approved"
          && next.windowsBridge?.transport === "connected";
        const windowsAiPrepared = windowsApprovedLive && next.windowsBridge?.ai === "prepared";
        summary.value = next.targetPlatform === "windows" && !windowsApprovedLive
          ? { ...next, status: "unavailable", proxy: null, cc: null, proxyStatus: null, ccStatus: null,
              codexConfigured: false, claudeConfigured: false, tools: [] }
          : next.targetPlatform === "windows" && !windowsAiPrepared
            ? { ...next, cc: null, ccStatus: null, codexConfigured: false, claudeConfigured: false, tools: [] }
            : next;
      }
    }
    catch { if (!disposed && seq === summarySeq) summary.value={...summary.value,status:"unavailable"}; }
  }
  async function poll() { await refresh(); if (!disposed) timer=setTimeout(poll,2000); }
  function refreshCcDetection(): Promise<void> {
    if (!isTauri() || disposed) return Promise.resolve();
    if (ccPending) return ccPending;
    const seq = ++ccSeq;
    ccPending = (async () => {
      const localPort = ccDetection.value?.localPort ?? 15721;
      try {
        const next = await remoteBackend.detectCc(localPort, true);
        const previous = ccDetection.value;
        const staleScan = previous?.scanSeq !== undefined && next.scanSeq !== undefined && next.scanSeq < previous.scanSeq;
        if (!disposed && seq === ccSeq && !staleScan && (
          next.state !== previous?.state || next.localPort !== previous?.localPort
          || next.service !== previous?.service || next.revision !== previous?.revision
          || next.version !== previous?.version || next.compatibility !== previous?.compatibility
          || next.routeMode !== previous?.routeMode || next.errorCode !== previous?.errorCode
          || next.instanceId !== previous?.instanceId
        )) ccDetection.value = next;
      } catch {
        if (!disposed && seq === ccSeq) ccDetection.value = { state: "notDetected", localPort, service: "unavailable" };
      }
    })().finally(() => { ccPending = undefined; });
    return ccPending;
  }
  // Local discovery starts with the app, independently of SSH summary polling or page navigation.
  async function pollCc() { await refreshCcDetection(); if (!disposed) ccTimer=setTimeout(pollCc,2000); }
  onMounted(() => { void poll(); void pollCc(); });
  onBeforeUnmount(() => { disposed=true; clearTimeout(timer); clearTimeout(ccTimer); });
  return { summary, refresh, ccDetection, refreshCcDetection };
}
