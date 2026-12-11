import { bridgeError, bridgeErrorCode, type RemoteBridgeCopy } from "../../shared/i18n/remote-bridge";

export type BridgeDiagnosticStage =
  | "targetResolve"
  | "tcpConnect"
  | "hostTrust"
  | "authentication"
  | "platformDetect"
  | "ownerAuthorization"
  | "sourcePolicy"
  | "forwardVerify"
  | "capabilityReady";

export interface BridgeErrorDiagnosis {
  code: string;
  stage: BridgeDiagnosticStage;
  stageLabel: string;
  message: string;
  suggestion: string;
  sshLoginSucceeded: boolean;
  cancelled: boolean;
  redactedDetail: string;
}

const TARGET_RESOLVE_CODES = new Set([
  "invalidTarget",
  "invalidConnectionName",
  "invalidConnectionDestination",
  "invalidConnectionPort",
  "sshMissing",
  "sshConfigMissing",
  "sshConfigUnsafe",
  "sshConfigChanged",
  "mobaSessionUnsupported",
  "targetUnsupported",
  "mobaConfigInvalid",
]);

const TCP_CONNECT_CODES = new Set([
  "sshTimeout",
  "sshConnectionRefused",
  "sshHostUnreachable",
  "networkFailed",
  "windowsTransportLost",
]);

const HOST_TRUST_CODES = new Set([
  "hostKey",
  "hostKeyStrict",
  "hostKeyChanged",
  "windowsHostTrustUnsupported",
  "windowsHostKeyMismatch",
]);

const AUTH_CODES = new Set([
  "sshAuth",
  "sshAuthRejected",
  "sshAuthNotReusable",
  "sshAuthCompletionTimeout",
  "sshAuthPromptUnavailable",
  "ptyUnavailable",
  "sshAuthSessionMissing",
  "sshAuthSessionClosed",
  "sshAuthInputInvalid",
  "sshAuthPromptChanged",
  "sshAuthPending",
  "identityFileInvalid",
  "identityFileUnsupported",
  "windowsIdentityFileUnsafe",
  "windowsHandshakeFailed",
  "operationCancelled",
]);

const PLATFORM_DETECT_CODES = new Set([
  "remoteUnsupported",
  "windowsBridgeUnavailable",
  "windowsBridgeContextChanged",
  "rootForbidden",
]);

const OWNER_AUTH_CODES = new Set([
  "windowsBridgeAwaitingAuthorization",
  "windowsForwardPolicyUnreviewed",
  "windowsForwardPolicyExpired",
  "windowsAuthExpired",
  "windowsForwardPolicyRevoked",
  "windowsAuthRevoked",
  "windowsAuthUnsupported",
  "windowsAuthorityUnavailable",
  "windowsAuthorityUnauthorized",
  "windowsAuthorityReplay",
  "windowsAuthorityBusy",
  "windowsAuthorityProtocolMismatch",
  "windowsAuthorizationRefreshBusy",
  "windowsHistoryUnavailable",
]);

const SOURCE_POLICY_CODES = new Set([
  "windowsForwardPolicyDenied",
  "windowsForwardPolicySourceUnverified",
  "windowsForwardPolicyDrift",
  "windowsPolicyDrift",
  "windowsFrozenResourceFailed",
]);

const FORWARD_VERIFY_CODES = new Set([
  "forwardDenied",
  "relayUnavailable",
  "relayCleanupPending",
  "relayCleanupFailed",
  "unsafeBinding",
  "portInUse",
  "invalidPort",
  "portAllocationFailed",
  "portRace",
  "windowsListenerAuditFailed",
  "windowsForwardReceiptFailed",
  "windowsForwardReceiptInvalid",
  "windowsForwardVerificationClosed",
]);

/**
 * Error codes where plain SSH authentication already succeeded and the block
 * occurs in a later platform, authorization, policy, or capability stage.
 */
const POST_SSH_LOGIN_CODES = new Set([
  "windowsBridgeAwaitingAuthorization",
  "windowsForwardPolicyUnreviewed",
  "windowsForwardPolicyDenied",
  "windowsForwardPolicyExpired",
  "windowsAuthExpired",
  "windowsForwardPolicyRevoked",
  "windowsAuthRevoked",
  "windowsForwardPolicySourceUnverified",
  "windowsForwardPolicyDrift",
  "windowsPolicyDrift",
  "windowsAuthUnsupported",
  "windowsAuthorityUnavailable",
  "windowsAuthorityUnauthorized",
  "windowsAuthorityReplay",
  "windowsAuthorityBusy",
  "windowsAuthorityProtocolMismatch",
  "windowsSupervisionOwnershipRequired",
  "windowsAiUnsupported",
  "windowsAiUnavailable",
  "windowsListenerAuditFailed",
  "windowsForwardReceiptFailed",
  "windowsForwardReceiptInvalid",
  "windowsForwardVerificationClosed",
  "windowsBridgeUnavailable",
]);

function extractSafePhase(error: unknown): string {
  if (error && typeof error === "object" && "phase" in error && typeof error.phase === "string") {
    return /^[a-zA-Z0-9_-]{1,40}$/.test(error.phase) ? error.phase : "";
  }
  return "";
}

export function classifyDiagnosticStage(code: string): BridgeDiagnosticStage {
  if (TARGET_RESOLVE_CODES.has(code)) return "targetResolve";
  if (TCP_CONNECT_CODES.has(code)) return "tcpConnect";
  if (HOST_TRUST_CODES.has(code)) return "hostTrust";
  if (AUTH_CODES.has(code)) return "authentication";
  if (PLATFORM_DETECT_CODES.has(code)) return "platformDetect";
  if (OWNER_AUTH_CODES.has(code)) return "ownerAuthorization";
  if (SOURCE_POLICY_CODES.has(code)) return "sourcePolicy";
  if (FORWARD_VERIFY_CODES.has(code)) return "forwardVerify";
  return "capabilityReady";
}

function stageLabelFor(stage: BridgeDiagnosticStage, copy: RemoteBridgeCopy): string {
  return ({
    targetResolve: copy.rbDiagStageTarget,
    tcpConnect: copy.rbDiagStageTcp,
    hostTrust: copy.rbDiagStageHostTrust,
    authentication: copy.rbDiagStageAuth,
    platformDetect: copy.rbDiagStagePlatform,
    ownerAuthorization: copy.rbDiagStageOwnerAuth,
    sourcePolicy: copy.rbDiagStageSourcePolicy,
    forwardVerify: copy.rbDiagStageForwardVerify,
    capabilityReady: copy.rbDiagStageCapability,
  })[stage];
}

function suggestionFor(stage: BridgeDiagnosticStage, copy: RemoteBridgeCopy): string {
  return ({
    targetResolve: copy.rbDiagNextTarget,
    tcpConnect: copy.rbDiagNextTcp,
    hostTrust: copy.rbDiagNextHostKey,
    authentication: copy.rbDiagNextAuth,
    platformDetect: copy.rbDiagNextPlatform,
    ownerAuthorization: copy.rbDiagNextOwnerAuth,
    sourcePolicy: copy.rbDiagNextSourcePolicy,
    forwardVerify: copy.rbDiagNextForward,
    capabilityReady: copy.rbDiagNextCapability,
  })[stage];
}

/**
 * Produces a redacted, stage-aware diagnosis for any Remote Bridge error.
 * Never embeds raw stderr, passwords, tokens, private keys, or host IPs.
 */
export function diagnoseBridgeError(error: unknown, copy: RemoteBridgeCopy): BridgeErrorDiagnosis {
  const rawCode = bridgeErrorCode(error);
  const code = /^[a-zA-Z0-9_-]{1,64}$/.test(rawCode) ? rawCode : "unknown";
  const stage = classifyDiagnosticStage(code);
  const phase = extractSafePhase(error);
  const parts = [`stage=${stage}`, `code=${code}`];
  if (phase) parts.push(`phase=${phase}`);
  return {
    code,
    stage,
    stageLabel: stageLabelFor(stage, copy),
    message: bridgeError(error, copy),
    suggestion: code === "operationCancelled" ? "" : suggestionFor(stage, copy),
    sshLoginSucceeded: POST_SSH_LOGIN_CODES.has(code),
    cancelled: code === "operationCancelled",
    redactedDetail: parts.join(" · "),
  };
}
