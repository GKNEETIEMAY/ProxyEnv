<script setup lang="ts">
import { computed, ref } from "vue";
import { bridgeError, type RemoteBridgeCopy } from "../../../shared/i18n/remote-bridge";
import {
  remoteBackend,
  type DependencyConflict,
  type DiffValue,
  type ExecutionOutcome,
  type ExitRestoreMode,
  type ExitRestoreModeKind,
  type ManagedResourceKind,
  type PreviewExecutableStatus,
  type ResourceState,
  type RestorePreview,
  type RestorePreviewItem,
  type RestoreReport,
  type TargetPlatformKind,
} from "../state";

const props = defineProps<{
  copy: RemoteBridgeCopy;
  busy?: boolean;
}>();

const emit = defineEmits<{
  disconnected: [];
  refresh: [];
}>();

const dialog = ref<HTMLDialogElement>();
const heading = ref<HTMLHeadingElement>();
const flow = ref<"disconnect" | "retained">("disconnect");
const retainedDeviceId = ref<string>("");
const retainedPlatform = ref<TargetPlatformKind | undefined>(undefined);
const selectedMode = ref<ExitRestoreModeKind>("partialRestore");
const retainIds = ref<string[]>([]);
const expandedConflicts = ref<string[]>([]);
const loading = ref(false);
const executing = ref(false);
const preview = ref<RestorePreview | null>(null);
const previewError = ref("");
const report = ref<RestoreReport | null>(null);
const actionError = ref("");
let loadRevision = 0;

function currentModePayload(): ExitRestoreMode {
  if (selectedMode.value === "fullRestore") return { mode: "fullRestore" };
  if (selectedMode.value === "retainConfiguration") return { mode: "retainConfiguration" };
  return { mode: "partialRestore", retainResourceIds: [...retainIds.value] };
}

function platformLabel(platform?: TargetPlatformKind | null): string {
  switch (platform) {
    case "windows":
      return props.copy.rbRestorePlatformWindows;
    case "linux":
      return props.copy.rbRestorePlatformLinux;
    case "macOsReserved":
      return props.copy.rbRestorePlatformMacOsReserved;
    default:
      return props.copy.rbRestorePlatformUnknown;
  }
}

function resourceKindLabel(kind: ManagedResourceKind, scope?: string): string {
  if (kind === "aiToolConfig" && scope) {
    const lower = scope.toLowerCase();
    if (lower.startsWith("claude")) return props.copy.rbRestoreKindClaudeConfig;
    if (lower.startsWith("codex")) return props.copy.rbRestoreKindCodexConfig;
  }
  return ({
    openSshServerInstall: props.copy.rbRestoreKindOpenSsh,
    sshdServiceState: props.copy.rbRestoreKindSshdState,
    sshdStartupType: props.copy.rbRestoreKindSshdStartup,
    firewallRule: props.copy.rbRestoreKindFirewall,
    networkProfileCategory: props.copy.rbRestoreKindNetworkProfile,
    knownHostsEntry: props.copy.rbRestoreKindKnownHosts,
    dedicatedAuthorizedKey: props.copy.rbRestoreKindAuthorizedKey,
    helperStaticFiles: props.copy.rbRestoreKindHelperFiles,
    aiToolConfig: props.copy.rbRestoreKindAiConfig,
    aiToolTemplate: props.copy.rbRestoreKindAiTemplate,
    projectedSkill: props.copy.rbRestoreKindSkill,
  })[kind];
}

function resolveExecutableStatus(item: RestorePreviewItem): PreviewExecutableStatus {
  if (item.executableStatus) return item.executableStatus;
  if (
    item.nonRestorableReason === "resourcePlatformMismatch"
    || item.nonRestorableReason === "platformReserved"
    || item.nonRestorableReason === "targetPlatformUnknown"
  ) {
    return "platformBlocked";
  }
  if (item.compareState === "externalConflict" || item.state === "conflict") {
    return "conflictSkipped";
  }
  if (item.compareState === "alreadyRestored") {
    return "alreadyRestored";
  }
  if (!item.autoRestorable || item.selectedAction === "manualOnly") {
    return "manualOnly";
  }
  if (item.selectedAction === "retain") {
    return "willRetain";
  }
  // Requirement 5: Never claim "Will restore" when actual observed current value is unknown!
  if (item.compareState === "unverified" || item.current?.kind === "unknown") {
    return "needsReadVerification";
  }
  return "willRestore";
}

function formatDiffValue(
  val?: DiffValue | null,
  context?: { kind?: ManagedResourceKind; asDesiredRestore?: boolean },
): string {
  if (!val) return props.copy.rbRestoreDiffUnknown;
  switch (val.kind) {
    case "absent":
      return context?.asDesiredRestore ? props.copy.rbRestoreDiffRemove : props.copy.rbRestoreDiffAbsent;
    case "unknown":
      if (val.reason === "offline") return props.copy.rbRestoreDiffOffline;
      if (val.reason === "permissionDenied") return props.copy.rbRestoreDiffPermissionDenied;
      if (val.reason === "readFailed" || val.reason === "corruptState") return props.copy.rbRestoreDiffReadFailed;
      return props.copy.rbRestoreDiffUnknown;
    case "serviceState":
      if (val.state === "running") return props.copy.rbRestoreDiffRunning;
      if (val.state === "stopped") return props.copy.rbRestoreDiffStopped;
      return props.copy.rbRestoreDiffUnknown;
    case "startupType":
      if (val.state === "automatic") return "Automatic";
      if (val.state === "manual") return "Manual";
      if (val.state === "disabled") return "Disabled";
      return props.copy.rbRestoreDiffUnknown;
    case "networkCategory":
      if (val.category === "public") return "Public";
      if (val.category === "private") return "Private";
      if (val.category === "domainAuthenticated") return "Domain";
      return props.copy.rbRestoreDiffUnknown;
    case "packageState":
      if (val.state === "installed") return props.copy.rbRestoreDiffInstalled;
      if (val.state === "notInstalled") return props.copy.rbRestoreDiffNotInstalled;
      return props.copy.rbRestoreDiffUnknown;
    case "managedRule":
      return val.present
        ? props.copy.rbRestoreDiffRulePresent.replace("{port}", String(val.port))
        : context?.asDesiredRestore
          ? props.copy.rbRestoreDiffRemove
          : props.copy.rbRestoreDiffAbsent;
    case "managedKey":
      return val.present
        ? val.fingerprintHint
          ? props.copy.rbRestoreDiffKeyPresent.replace("{id}", val.fingerprintHint)
          : props.copy.rbRestoreDiffAdded
        : context?.asDesiredRestore
          ? props.copy.rbRestoreDiffRemove
          : props.copy.rbRestoreDiffAbsent;
    case "configState":
      if (val.state === "original") return props.copy.rbRestoreDiffOriginal;
      if (val.state === "managedRoute") return props.copy.rbRestoreDiffManaged;
      if (val.state === "externalModified") return props.copy.rbRestoreDiffExternal;
      if (val.state === "absent") return context?.asDesiredRestore ? props.copy.rbRestoreDiffRemove : props.copy.rbRestoreDiffAbsent;
      return props.copy.rbRestoreDiffUnknown;
    case "managedFiles":
      if (val.state === "original") return props.copy.rbRestoreDiffOriginal;
      if (val.state === "managedRoute") return props.copy.rbRestoreDiffDeployed;
      if (val.state === "externalModified") return props.copy.rbRestoreDiffExternal;
      if (val.state === "absent") return context?.asDesiredRestore ? props.copy.rbRestoreDiffRemove : props.copy.rbRestoreDiffAbsent;
      return props.copy.rbRestoreDiffUnknown;
    case "redacted":
      return props.copy.rbRestoreDiffRedacted;
  }
}

function executableStatusLabel(status: PreviewExecutableStatus): string {
  switch (status) {
    case "willRestore":
      return props.copy.rbRestorePlanRestore;
    case "willRetain":
      return props.copy.rbRestorePlanRetain;
    case "alreadyRestored":
      return props.copy.rbRestorePlanAlreadyRestored;
    case "needsReadVerification":
      return props.copy.rbRestorePlanNeedsVerify;
    case "conflictSkipped":
      return props.copy.rbRestoreStateConflict;
    case "platformBlocked":
      return props.copy.rbRestorePlanPlatformBlocked;
    case "manualOnly":
      return props.copy.rbRestoreStateManualOnly;
  }
}

function outcomeLabel(outcome?: ExecutionOutcome, fallbackState?: ResourceState): string {
  switch (outcome) {
    case "verifiedRestored":
      return props.copy.rbRestoreOutcomeVerified;
    case "alreadyRestored":
      return props.copy.rbRestoreOutcomeAlready;
    case "dispatchedUnverified":
      return props.copy.rbRestoreOutcomeDispatched;
    case "deliveryUnknown":
      return props.copy.rbRestoreOutcomeUnknown;
    case "retained":
      return props.copy.rbRestoreStateRetained;
    case "conflictSkipped":
      return props.copy.rbRestoreStateConflict;
    case "manualRequired":
      return props.copy.rbRestoreStateManualOnly;
    case "failed":
      return props.copy.rbRestoreStateFailed;
    case "pending":
      return props.copy.rbRestoreStatePending;
    default:
      return stateLabel(fallbackState ?? "pending");
  }
}

function stateLabel(state: ResourceState): string {
  return ({
    prepared: props.copy.rbRestoreStatePending,
    applied: props.copy.rbRestoreStatePending,
    retained: props.copy.rbRestoreStateRetained,
    restoring: props.copy.rbRestoreStatePending,
    restored: props.copy.rbRestoreStateRestored,
    conflict: props.copy.rbRestoreStateConflict,
    pending: props.copy.rbRestoreStatePending,
    failed: props.copy.rbRestoreStateFailed,
    manualOnly: props.copy.rbRestoreStateManualOnly,
  })[state];
}

function nonRestorableLabel(reason?: string | null): string {
  if (reason === "externalManualChange" || reason === "externalModification") return props.copy.rbRestoreReasonExternal;
  if (reason === "unknownOriginalSnapshot") return props.copy.rbRestoreReasonUnknown;
  if (reason === "inUseByOtherSession") return props.copy.rbRestoreReasonInUse;
  if (reason === "privilegeRequired") return props.copy.rbRestoreReasonPrivilege;
  if (reason === "targetUnreachable") return props.copy.rbRestoreDiffOffline;
  if (reason === "readVerificationFailed") return props.copy.rbRestoreReasonReadVerifyFailed;
  if (reason === "resourcePlatformMismatch") return props.copy.rbRestoreReasonPlatformMismatch;
  if (reason === "targetPlatformUnknown") return props.copy.rbRestoreReasonTargetPlatformUnknown;
  if (reason === "platformReserved") return props.copy.rbRestorePlatformReservedError;
  if (reason === "cleanupIncomplete") return props.copy.rbRestoreCleanupIncomplete;
  return props.copy.rbRestoreStateManualOnly;
}

function conflictLabel(conflict: DependencyConflict): string {
  if (conflict.code === "requiresOpenSshInstall") return props.copy.rbRestoreConflictRequiresOpenSsh;
  if (conflict.code === "firewallWithoutActiveSshd") return props.copy.rbRestoreConflictFirewallWithoutSshd;
  return props.copy.rbRestoreConflictDependency;
}

function isConflictItem(item: RestorePreviewItem): boolean {
  return resolveExecutableStatus(item) === "conflictSkipped";
}

function isUnverifiedItem(item: RestorePreviewItem): boolean {
  return resolveExecutableStatus(item) === "needsReadVerification";
}

function toggleConflictDetails(resourceId: string) {
  if (expandedConflicts.value.includes(resourceId)) {
    expandedConflicts.value = expandedConflicts.value.filter((id) => id !== resourceId);
  } else {
    expandedConflicts.value = [...expandedConflicts.value, resourceId];
  }
}

const deviceIdentitySubtitle = computed(() => {
  if (!preview.value) return "";
  const parts: string[] = [];
  const name = preview.value.targetDisplayName?.trim();
  const address = preview.value.targetAddress?.trim();
  if (name) {
    parts.push(name);
  } else if (preview.value.deviceId) {
    const fallback = preview.value.deviceId.split("|").pop()?.trim();
    if (fallback) parts.push(fallback);
  }
  parts.push(platformLabel(preview.value.platform));
  if (address && address !== name) {
    parts.push(address);
  }
  return parts.join(" · ");
});

const observedAtLabel = computed(() => {
  const ts = preview.value?.observedAt;
  if (!ts) return "";
  const dt = new Date(ts * 1000);
  if (Number.isNaN(dt.getTime())) return "";
  return dt.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
});

const activeModeDescription = computed(() => {
  if (selectedMode.value === "fullRestore") return props.copy.rbRestoreModeFullDesc;
  if (selectedMode.value === "retainConfiguration") return props.copy.rbRestoreModeRetainDesc;
  return props.copy.rbRestoreModePartialDesc;
});

const activeItems = computed(() =>
  (preview.value?.items ?? []).filter((item) => !item.unmodifiedPreexisting),
);

const unmodifiedItems = computed(() =>
  (preview.value?.items ?? []).filter((item) => !!item.unmodifiedPreexisting),
);

const footerActionSummary = computed(() => {
  if (!preview.value || activeItems.value.length === 0) return "";
  let restoreCount = 0;
  let verifyCount = 0;
  let retainCount = 0;
  let skippedCount = 0;
  for (const item of activeItems.value) {
    const status = resolveExecutableStatus(item);
    if (status === "willRestore") restoreCount += 1;
    else if (status === "needsReadVerification") verifyCount += 1;
    else if (status === "willRetain") retainCount += 1;
    else skippedCount += 1;
  }
  const segments: string[] = [];
  if (restoreCount > 0) segments.push(props.copy.rbRestoreSummaryRestore.replace("{count}", String(restoreCount)));
  if (verifyCount > 0) segments.push(props.copy.rbRestoreSummaryVerify.replace("{count}", String(verifyCount)));
  if (retainCount > 0) segments.push(props.copy.rbRestoreSummaryRetain.replace("{count}", String(retainCount)));
  if (skippedCount > 0) segments.push(props.copy.rbRestoreSummarySkipped.replace("{count}", String(skippedCount)));
  return segments.join(" · ");
});

const hasRemoteAccessRisk = computed(() =>
  !!preview.value?.risks?.some(
    (risk) => risk === "mayInterruptSsh" || risk === "mayInterruptRemoteDesktop",
  ),
);

const showOfflineNotice = computed(() =>
  !!preview.value && !preview.value.isLiveSession && preview.value.targetReachable === false,
);

const primaryActionLabel = computed(() => {
  if (flow.value === "retained") return props.copy.rbRestoreActionRunRetained;
  return selectedMode.value === "retainConfiguration"
    ? props.copy.rbRestoreActionDisconnectRetain
    : props.copy.rbRestoreActionDisconnectRestore;
});

const hasRetryableItems = computed(() =>
  !!report.value?.items.some(
    (item) =>
      item.finalState === "pending"
      || item.finalState === "failed"
      || item.outcome === "dispatchedUnverified"
      || item.outcome === "deliveryUnknown",
  ),
);

// F11: Strict authoritative preview gate — NEVER silently fall back to plain disconnect!
const canConfirm = computed(() => {
  if (loading.value || executing.value || props.busy) return false;
  if (!preview.value || !!previewError.value) return false;
  if (!preview.value.canExecute) return false;
  if (flow.value === "retained" && !preview.value.items.some((item) => item.autoRestorable)) {
    return false;
  }
  return true;
});

async function fetchAuthoritativePreview(
  modePayload: ExitRestoreMode,
  useDefaultRetain = false,
): Promise<RestorePreview> {
  if (flow.value === "disconnect") {
    return remoteBackend.disconnectPreview(modePayload, useDefaultRetain);
  }
  return remoteBackend.restoreRetainedPreview(
    retainedDeviceId.value,
    retainedPlatform.value,
    modePayload,
    useDefaultRetain,
  );
}

async function refreshPreview(initializeDefaults = false) {
  const rev = ++loadRevision;
  loading.value = true;
  previewError.value = "";
  actionError.value = "";
  try {
    // DF-CLOSE-04 (R-08): Resolve default partial-retain selections in ONE single
    // backend round-trip instead of double-fetching on dialog open, and keep any
    // existing cached preview mounted while toggling modes/checkboxes.
    const next = await fetchAuthoritativePreview(
      currentModePayload(),
      initializeDefaults && selectedMode.value === "partialRestore",
    );
    if (rev !== loadRevision) return;
    if (initializeDefaults) {
      retainIds.value = next.items
        .filter((item) =>
          item.retainable
          && (item.selectedAction === "retain" || (item.defaultRetain && item.selectedAction !== "restore")),
        )
        .map((item) => item.resourceId);
    }
    preview.value = next;
  } catch (cause) {
    if (rev !== loadRevision) return;
    // F11: Never silently drop to plain disconnect — surface failure & explicit choices.
    preview.value = null;
    previewError.value = bridgeError(cause, props.copy) || props.copy.rbRestorePreviewFailed;
  } finally {
    if (rev === loadRevision) loading.value = false;
  }
}

async function openForDisconnect() {
  flow.value = "disconnect";
  retainedDeviceId.value = "";
  retainedPlatform.value = undefined;
  selectedMode.value = "partialRestore";
  retainIds.value = [];
  expandedConflicts.value = [];
  preview.value = null;
  previewError.value = "";
  report.value = null;
  actionError.value = "";
  if (dialog.value && !dialog.value.open) {
    dialog.value.showModal();
  }
  heading.value?.focus({ preventScroll: true });
  await refreshPreview(true);
}

async function openForRetained(deviceId: string, platform?: TargetPlatformKind) {
  flow.value = "retained";
  retainedDeviceId.value = deviceId;
  retainedPlatform.value = platform;
  selectedMode.value = "partialRestore";
  retainIds.value = [];
  expandedConflicts.value = [];
  preview.value = null;
  previewError.value = "";
  report.value = null;
  actionError.value = "";
  if (dialog.value && !dialog.value.open) {
    dialog.value.showModal();
  }
  heading.value?.focus({ preventScroll: true });
  await refreshPreview(true);
}

async function onModeChange(nextMode: ExitRestoreModeKind) {
  selectedMode.value = nextMode;
  await refreshPreview(false);
}

async function toggleRetainItem(resourceId: string, checked: boolean) {
  const next = new Set(retainIds.value);
  if (checked) next.add(resourceId);
  else next.delete(resourceId);
  retainIds.value = [...next];
  if (selectedMode.value === "partialRestore") {
    await refreshPreview(false);
  }
}

async function confirmAction() {
  if (!canConfirm.value || !preview.value) return;
  const currentPreview = preview.value;
  executing.value = true;
  actionError.value = "";
  try {
    if (flow.value === "disconnect") {
      const result = await remoteBackend.disconnectWithMode({
        confirmed: true,
        planId: currentPreview.planId,
        generation: currentPreview.generation,
        changeSetDigest: currentPreview.changeSetDigest,
        mode: currentModePayload(),
      });
      emit("disconnected");
      emit("refresh");
      if (result.report.items.length > 0 || result.report.cleanupIncomplete) {
        report.value = result.report;
      } else {
        close();
      }
    } else {
      const nextReport = await remoteBackend.restoreRetained({
        deviceId: currentPreview.deviceId,
        planId: currentPreview.planId,
        expectedRevision: currentPreview.journalRevision ?? currentPreview.generation,
        changeSetDigest: currentPreview.changeSetDigest,
        mode: currentModePayload(),
      });
      report.value = nextReport;
      emit("refresh");
    }
  } catch (cause) {
    actionError.value = bridgeError(cause, props.copy);
  } finally {
    executing.value = false;
  }
}

// Explicit emergency disconnect when preview fails (F11: never silent, never disguised as restore).
async function emergencySafeDisconnect() {
  if (executing.value) return;
  executing.value = true;
  actionError.value = "";
  try {
    await remoteBackend.disconnect();
    emit("disconnected");
    emit("refresh");
    close();
  } catch (cause) {
    actionError.value = bridgeError(cause, props.copy);
  } finally {
    executing.value = false;
  }
}

async function retryPending() {
  if (!report.value) return;
  await openForRetained(report.value.deviceId, retainedPlatform.value);
}

function close() {
  loadRevision++;
  if (dialog.value?.open) {
    dialog.value.close();
  }
}

defineExpose({ openForDisconnect, openForRetained, close });
</script>

<template>
  <dialog
    ref="dialog"
    class="confirmation-dialog remote-disconnect-dialog remote-restore-dialog"
    aria-labelledby="remote-confirm-title"
    @cancel.prevent="!executing && close()"
  >
    <div class="restore-shell">
      <header class="restore-header">
        <div class="restore-title-row">
          <svg class="restore-title-icon" aria-hidden="true" viewBox="0 0 24 24">
            <path d="m19 5-3 3m-5-1 6 6-2 2a4.24 4.24 0 0 1-6 0l-1-1a4.24 4.24 0 0 1 0-6l2-2Zm-5 9-3 3m10-7 2-2m-8 4-2 2" />
          </svg>
          <div class="restore-title-copy">
            <h2 id="remote-confirm-title" ref="heading" tabindex="-1">
              {{ report ? copy.rbRestoreResultTitle : flow === "retained" ? copy.rbRestoreRetainedTitle : copy.rbRestoreDialogTitle }}
            </h2>
            <p v-if="!report && deviceIdentitySubtitle" class="restore-device-meta">
              {{ deviceIdentitySubtitle }}
            </p>
          </div>
        </div>
      </header>

      <div class="restore-body">
        <p v-if="actionError" class="notice notice-error" role="alert">{{ actionError }}</p>

        <!-- Result report screen -->
        <template v-if="report">
          <p v-if="report.cleanupIncomplete" class="notice notice-error" role="alert">
            {{ copy.rbRestoreCleanupIncomplete }}
          </p>
          <p v-if="report.haltedByRevocation" class="notice notice-warning" role="alert">
            {{ copy.rbRestoreResultRevoked }}
          </p>
          <ul class="restore-result-list">
            <li v-for="item in report.items" :key="item.resourceId" class="restore-result-item">
              <div class="restore-result-row">
                <div class="restore-item-copy">
                  <strong>{{ resourceKindLabel(item.kind, item.scope) }}</strong>
                  <code>{{ item.scope }}</code>
                </div>
                <span class="restore-state-pill" :class="`state-${item.finalState}`">
                  {{ outcomeLabel(item.outcome, item.finalState) }}
                </span>
              </div>
              <p v-if="item.original && item.current" class="restore-result-diff">
                {{ formatDiffValue(item.original) }} → {{ formatDiffValue(item.current) }}
              </p>
              <p v-if="item.reason" class="restore-item-note">{{ nonRestorableLabel(item.reason) }}</p>
              <p v-if="item.manualGuidance" class="restore-manual-guidance">
                <code>{{ item.manualGuidance }}</code>
              </p>
            </li>
          </ul>
        </template>

        <!-- Compact Selection & Authoritative Config Diff preview screen -->
        <template v-else>
          <!-- Preview failed state: explicit Retry + explicit Emergency Safe Disconnect (no silent fallback) -->
          <section v-if="previewError" class="notice notice-error restore-preview-error" role="alert">
            <p class="restore-error-title">{{ copy.rbRestorePreviewFailed }}</p>
            <p class="restore-error-detail">{{ previewError }}</p>
            <div class="restore-error-actions">
              <button
                class="secondary-action restore-retry-preview"
                type="button"
                :disabled="loading || executing"
                @click="refreshPreview(false)"
              >
                {{ copy.rbRestoreActionRetryPreview }}
              </button>
              <button
                v-if="flow === 'disconnect'"
                class="secondary-action remote-danger restore-emergency-disconnect"
                type="button"
                :disabled="executing"
                @click="emergencySafeDisconnect"
              >
                {{ copy.rbRestoreActionEmergencyDisconnect }}
              </button>
            </div>
          </section>

          <!-- Compact native segmented mode control (replaces bulky 3-card stack) -->
          <div class="restore-mode-bar">
            <fieldset class="restore-mode-tabs" :disabled="executing || loading">
              <label class="restore-mode-pill" :class="{ active: selectedMode === 'partialRestore' }">
                <input
                  type="radio"
                  name="restore-exit-mode"
                  value="partialRestore"
                  :checked="selectedMode === 'partialRestore'"
                  @change="onModeChange('partialRestore')"
                />
                <span>{{ copy.rbRestoreModePartialTitle }}</span>
              </label>

              <label class="restore-mode-pill" :class="{ active: selectedMode === 'fullRestore' }">
                <input
                  type="radio"
                  name="restore-exit-mode"
                  value="fullRestore"
                  :checked="selectedMode === 'fullRestore'"
                  @change="onModeChange('fullRestore')"
                />
                <span>{{ copy.rbRestoreModeFullTitle }}</span>
              </label>

              <label
                v-if="flow === 'disconnect'"
                class="restore-mode-pill"
                :class="{ active: selectedMode === 'retainConfiguration' }"
              >
                <input
                  type="radio"
                  name="restore-exit-mode"
                  value="retainConfiguration"
                  :checked="selectedMode === 'retainConfiguration'"
                  @change="onModeChange('retainConfiguration')"
                />
                <span>{{ copy.rbRestoreModeRetainTitle }}</span>
              </label>
            </fieldset>
            <p class="restore-mode-summary">{{ activeModeDescription }}</p>
          </div>

          <section v-if="preview && preview.conflicts.length" class="notice notice-warning restore-conflicts" role="alert">
            <ul>
              <li v-for="conflict in preview.conflicts" :key="`${conflict.resourceId}-${conflict.dependsOnId}`">
                {{ conflictLabel(conflict) }}
              </li>
            </ul>
          </section>

          <!-- Config Diff table as the primary visual body -->
          <section v-if="!previewError" class="restore-items-section">
            <div class="restore-items-head">
              <h3>{{ copy.rbRestoreItemsHeading }}</h3>
              <div v-if="preview" class="restore-items-meta">
                <span v-if="observedAtLabel" class="restore-observed-at">{{ observedAtLabel }}</span>
                <span v-if="observedAtLabel" class="restore-meta-sep" aria-hidden="true">·</span>
                <span class="restore-items-count">
                  {{ copy.rbRestoreCountItems.replace("{count}", String(activeItems.length)) }}
                </span>
              </div>
            </div>

            <div v-if="loading && !preview" class="restore-loading-state" role="status" aria-live="polite">
              <svg class="restore-spinner" aria-hidden="true" viewBox="0 0 20 20">
                <circle cx="10" cy="10" r="7" />
                <path d="M10 3a7 7 0 0 1 7 7" />
              </svg>
              <span>{{ copy.rbRestoreLoadingPreview }}</span>
            </div>

            <div
              v-else-if="preview && activeItems.length"
              class="restore-diff-table"
              :class="{ 'is-refreshing': loading }"
              :aria-busy="loading"
            >
              <div class="restore-diff-cols" :class="{ 'has-keep': selectedMode === 'partialRestore' }" aria-hidden="true">
                <span>{{ copy.rbRestoreColItem }}</span>
                <span>{{ copy.rbRestoreColDiff }}</span>
                <span>{{ copy.rbRestoreColTarget }}</span>
                <span v-if="selectedMode === 'partialRestore'" class="col-keep">{{ copy.rbRestoreColKeep }}</span>
              </div>

              <ul class="restore-item-list">
                <li
                  v-for="item in activeItems"
                  :key="item.resourceId"
                  class="restore-item-row"
                  :class="{
                    'is-manual-only': !item.autoRestorable,
                    'is-conflict': isConflictItem(item),
                    'is-unverified': isUnverifiedItem(item),
                  }"
                >
                  <div class="restore-row-main" :class="{ 'has-keep': selectedMode === 'partialRestore' }">
                    <div class="restore-item-copy">
                      <div class="restore-item-title-line">
                        <strong>{{ resourceKindLabel(item.kind, item.scope) }}</strong>
                        <span v-if="item.privilege === 'elevatedAdmin'" class="restore-meta-pill">
                          {{ copy.rbRestoreAdminBadge }}
                        </span>
                      </div>
                      <code>{{ item.scope }}</code>
                    </div>

                    <div class="restore-diff-cell">
                      <span class="diff-orig">{{ formatDiffValue(item.original) }} →</span>
                      <span
                        class="diff-curr"
                        :class="{
                          'is-unknown': item.current?.kind === 'unknown',
                          'is-conflict': isConflictItem(item),
                        }"
                      >
                        {{ formatDiffValue(item.current) }}
                      </span>
                      <span v-if="item.sessionBefore" class="restore-session-before">
                        {{ copy.rbRestoreSessionBeforeNote }}: {{ formatDiffValue(item.sessionBefore) }}
                      </span>
                    </div>

                    <div class="restore-target-cell">
                      <template v-if="resolveExecutableStatus(item) === 'willRestore'">
                        <span class="restore-diff-desired is-restore">
                          {{ formatDiffValue(item.desired, { kind: item.kind, asDesiredRestore: true }) }}
                        </span>
                      </template>
                      <template v-else-if="resolveExecutableStatus(item) === 'willRetain'">
                        <span class="restore-diff-desired is-retain">
                          {{ formatDiffValue(item.desired, { kind: item.kind }) }}
                        </span>
                      </template>
                      <template v-else-if="resolveExecutableStatus(item) === 'needsReadVerification'">
                        <span class="restore-action-tag status-needsReadVerification">
                          {{ executableStatusLabel('needsReadVerification') }}
                        </span>
                      </template>
                      <template v-else>
                        <span class="restore-action-tag" :class="`status-${resolveExecutableStatus(item)}`">
                          {{ executableStatusLabel(resolveExecutableStatus(item)) }}
                        </span>
                      </template>
                    </div>

                    <label v-if="selectedMode === 'partialRestore'" class="restore-item-check">
                      <input
                        type="checkbox"
                        :checked="retainIds.includes(item.resourceId)"
                        :disabled="!item.retainable || executing || loading"
                        :aria-label="`${copy.rbRestoreColKeep} ${resourceKindLabel(item.kind, item.scope)}`"
                        @change="toggleRetainItem(item.resourceId, ($event.target as HTMLInputElement).checked)"
                      />
                    </label>
                  </div>

                  <p
                    v-if="(isUnverifiedItem(item) || !item.autoRestorable) && item.nonRestorableReason"
                    class="restore-item-note"
                  >
                    {{ nonRestorableLabel(item.nonRestorableReason) }}
                  </p>

                  <!-- 3-way conflict comparison expander (NO force-overwrite button!) -->
                  <div v-if="isConflictItem(item)" class="restore-conflict-box">
                    <button
                      type="button"
                      class="restore-conflict-toggle"
                      :aria-expanded="expandedConflicts.includes(item.resourceId)"
                      @click="toggleConflictDetails(item.resourceId)"
                    >
                      {{ expandedConflicts.includes(item.resourceId) ? copy.rbRestoreConflictHide : copy.rbRestoreConflictToggle }}
                    </button>
                    <dl v-if="expandedConflicts.includes(item.resourceId)" class="restore-three-way">
                      <div>
                        <dt>{{ copy.rbRestoreConflictOriginalLabel }}</dt>
                        <dd>{{ formatDiffValue(item.original) }}</dd>
                      </div>
                      <div>
                        <dt>{{ copy.rbRestoreConflictWrittenLabel }}</dt>
                        <dd>{{ formatDiffValue(item.written) }}</dd>
                      </div>
                      <div>
                        <dt>{{ copy.rbRestoreConflictCurrentLabel }}</dt>
                        <dd>{{ formatDiffValue(item.current) }}</dd>
                      </div>
                    </dl>
                  </div>
                </li>
              </ul>
            </div>
            <p v-else-if="preview" class="restore-empty-note">{{ copy.rbRestoreNoManagedChanges }}</p>

            <details v-if="unmodifiedItems.length" class="restore-unmodified-group">
              <summary>{{ copy.rbRestoreUnmodifiedGroup.replace("{count}", String(unmodifiedItems.length)) }}</summary>
              <ul>
                <li v-for="u in unmodifiedItems" :key="u.resourceId">
                  <strong>{{ resourceKindLabel(u.kind, u.scope) }}</strong>
                  <span>{{ formatDiffValue(u.current) }}</span>
                </li>
              </ul>
            </details>
          </section>

          <!-- Compact bottom security & conditional remote-access notices -->
          <div class="restore-bottom-notes">
            <p class="restore-cutoff-note">
              <svg class="restore-note-icon" aria-hidden="true" viewBox="0 0 24 24">
                <path d="M12 3 5 6v6c0 4.5 3 7.9 7 9 4-1.1 7-4.5 7-9V6l-7-3Zm-1.2 11.4-2.5-2.5 1.1-1.1 1.4 1.4 3.6-3.6 1.1 1.1-4.7 4.7Z" />
              </svg>
              <span>{{ copy.rbRestoreCutoffNotice }}</span>
            </p>

            <p v-if="hasRemoteAccessRisk" class="restore-risk-note" role="alert">
              <svg class="restore-note-icon is-warning" aria-hidden="true" viewBox="0 0 24 24">
                <path d="M12 3 2.5 19.5h19L12 3Zm0 5.5v5m0 3h.01" />
              </svg>
              <span>{{ copy.rbRestoreRiskRemoteAccess }}</span>
            </p>

            <p v-if="showOfflineNotice" class="restore-offline-note" role="status">
              <span>{{ copy.rbRestoreOfflineNotice }}</span>
            </p>
          </div>
        </template>
      </div>

      <footer class="restore-footer">
        <template v-if="report">
          <div class="restore-footer-actions">
            <button
              v-if="hasRetryableItems"
              class="secondary-action"
              type="button"
              :disabled="executing"
              @click="retryPending"
            >
              {{ copy.rbRestoreActionRetry }}
            </button>
            <button class="primary-action" type="button" @click="close">
              {{ copy.rbClose }}
            </button>
          </div>
        </template>
        <template v-else>
          <span class="restore-footer-summary">{{ footerActionSummary }}</span>
          <div class="restore-footer-actions">
            <button class="secondary-action" type="button" :disabled="executing" @click="close">
              {{ copy.rbCancel }}
            </button>
            <button
              class="primary-action restore-confirm-action"
              :class="{ 'is-loading': executing }"
              type="button"
              :aria-busy="executing"
              :disabled="!canConfirm"
              @click="confirmAction"
            >
              <svg v-if="executing" class="restore-spinner" aria-hidden="true" viewBox="0 0 20 20">
                <circle cx="10" cy="10" r="7" />
                <path d="M10 3a7 7 0 0 1 7 7" />
              </svg>
              <span>{{ executing ? copy.rbRestoreExecuting : primaryActionLabel }}</span>
            </button>
          </div>
        </template>
      </footer>
    </div>
  </dialog>
</template>

<style scoped>
.remote-restore-dialog {
  width: min(650px, calc(100vw - 28px));
  max-height: min(88dvh, 760px);
  overflow: hidden;
  user-select: text;
}

.remote-restore-dialog[open] {
  display: flex;
  flex-direction: column;
}

.restore-shell {
  display: flex;
  min-height: 0;
  max-height: inherit;
  flex: 1 1 auto;
  flex-direction: column;
}

.restore-header {
  flex: none;
  padding: 18px 24px 14px;
  border-bottom: 1px solid var(--line);
}

.restore-title-row {
  display: flex;
  align-items: flex-start;
  gap: 10px;
}

.restore-title-icon {
  flex: none;
  width: 20px;
  height: 20px;
  margin-top: 2px;
  fill: none;
  stroke: var(--ink);
  stroke-width: 1.8;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.restore-title-copy {
  display: grid;
  gap: 3px;
  min-width: 0;
}

.restore-header h2 {
  margin: 0;
  color: var(--ink);
  font-size: 1.05rem;
  line-height: 1.3;
}

.restore-header h2:focus {
  outline: none;
}

.restore-device-meta {
  margin: 0;
  color: var(--muted);
  font-size: 0.8125rem;
  line-height: 1.35;
}

.restore-body {
  display: flex;
  min-width: 0;
  min-height: 0;
  flex: 1 1 auto;
  flex-direction: column;
  gap: 14px;
  padding: 14px 24px 16px;
  overflow-x: hidden;
  overflow-y: auto;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.restore-preview-error {
  display: grid;
  gap: 6px;
}

.restore-error-title,
.restore-error-detail {
  margin: 0;
}

.restore-error-title {
  font-weight: 600;
}

.restore-error-detail {
  font-size: 0.8125rem;
}

.restore-error-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 4px;
}

.restore-mode-bar {
  display: grid;
  gap: 8px;
}

.restore-mode-tabs {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin: 0;
  padding: 0;
  border: 0;
}

.restore-mode-pill {
  position: relative;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-height: 32px;
  padding: 5px 14px;
  border: 1px solid transparent;
  border-radius: 999px;
  background: transparent;
  color: var(--muted);
  font-size: 0.84rem;
  font-weight: 500;
  cursor: pointer;
  transition: background-color 140ms ease, border-color 140ms ease, color 140ms ease;
}

.restore-mode-pill:hover {
  background: var(--surface);
  color: var(--ink);
}

.restore-mode-pill:has(:focus-visible) {
  outline: 2px solid var(--focus, var(--accent-strong));
  outline-offset: 2px;
}

.restore-mode-pill.active {
  border-color: var(--line);
  background: var(--surface);
  color: var(--ink);
  font-weight: 600;
}

.restore-mode-pill input[type="radio"] {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  margin: 0;
  opacity: 0;
  cursor: pointer;
}

.restore-mode-summary {
  margin: 0;
  color: var(--muted);
  font-size: 0.8125rem;
  line-height: 1.45;
}

.restore-conflicts ul {
  margin: 0;
  padding-left: 18px;
  display: grid;
  gap: 4px;
}

.restore-items-section {
  display: grid;
  gap: 8px;
}

.restore-items-head {
  display: flex;
  justify-content: space-between;
  align-items: baseline;
  gap: 8px;
}

.restore-items-head h3 {
  margin: 0;
  color: var(--ink);
  font-size: 0.9rem;
  font-weight: 600;
}

.restore-items-count {
  color: var(--faint);
  font-size: 0.78rem;
}

.restore-items-meta {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  color: var(--muted);
  font-size: 0.78rem;
  font-variant-numeric: tabular-nums;
}

.restore-observed-at {
  color: var(--faint);
}

.restore-meta-sep {
  color: var(--faint);
}

.restore-loading-state {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 14px 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  color: var(--muted);
  font-size: 0.84rem;
}

.restore-diff-table.is-refreshing {
  opacity: 0.72;
  transition: opacity 120ms ease;
}

.restore-confirm-action {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 7px;
}

.restore-spinner {
  width: 15px;
  height: 15px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.7;
  animation: restore-spin 0.85s linear infinite;
}

.restore-spinner circle {
  opacity: 0.25;
}

.restore-spinner path {
  stroke-linecap: round;
}

@keyframes restore-spin {
  to {
    transform: rotate(360deg);
  }
}

@media (prefers-reduced-motion: reduce) {
  .restore-spinner {
    animation: none;
  }
}

.restore-diff-table {
  display: grid;
  gap: 0;
}

.restore-diff-cols {
  display: grid;
  grid-template-columns: minmax(0, 1.35fr) minmax(0, 1.15fr) minmax(0, 0.95fr);
  gap: 12px;
  padding: 6px 2px 8px;
  border-bottom: 1px solid var(--line);
  color: var(--faint);
  font-size: 0.74rem;
  font-weight: 500;
}

.restore-diff-cols.has-keep {
  grid-template-columns: minmax(0, 1.35fr) minmax(0, 1.15fr) minmax(0, 0.9fr) 44px;
}

.restore-diff-cols .col-keep {
  text-align: center;
}

.restore-item-list {
  display: grid;
  gap: 0;
  margin: 0;
  padding: 0;
  list-style: none;
}

.restore-item-row {
  display: grid;
  gap: 6px;
  padding: 10px 2px;
  border-bottom: 1px solid var(--line);
}

.restore-item-row.is-conflict {
  margin: 4px -6px;
  padding: 10px 8px;
  border: 1px solid var(--warning);
  border-radius: 8px;
  background: var(--surface);
}

.restore-row-main {
  display: grid;
  grid-template-columns: minmax(0, 1.35fr) minmax(0, 1.15fr) minmax(0, 0.95fr);
  gap: 12px;
  align-items: center;
}

.restore-row-main.has-keep {
  grid-template-columns: minmax(0, 1.35fr) minmax(0, 1.15fr) minmax(0, 0.9fr) 44px;
}

.restore-item-check {
  display: flex;
  justify-content: center;
  align-items: center;
  min-width: 36px;
  cursor: pointer;
}

.restore-item-check input[type="checkbox"] {
  width: 18px;
  height: 18px;
  margin: 0;
  accent-color: var(--accent-strong);
  cursor: pointer;
}

.restore-item-check input[type="checkbox"]:disabled {
  cursor: not-allowed;
  opacity: 0.45;
}

.restore-item-copy {
  display: grid;
  gap: 2px;
  min-width: 0;
}

.restore-item-title-line {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.restore-item-copy strong {
  color: var(--ink);
  font-size: 0.84rem;
  font-weight: 500;
}

.restore-item-copy code {
  color: var(--faint);
  font-family: ui-monospace, "Cascadia Mono", Consolas, monospace;
  font-size: 0.7rem;
  overflow-wrap: anywhere;
}

.restore-diff-cell {
  display: grid;
  gap: 1px;
  min-width: 0;
  font-size: 0.78rem;
  line-height: 1.35;
}

.diff-orig {
  color: var(--faint);
}

.diff-curr {
  color: var(--ink);
  font-weight: 500;
}

.diff-curr.is-unknown {
  color: var(--warning);
  font-weight: 500;
}

.diff-curr.is-conflict {
  color: var(--warning);
  font-weight: 600;
}

.restore-session-before {
  color: var(--faint);
  font-size: 0.7rem;
}

.restore-target-cell {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 4px;
  min-width: 0;
}

.restore-diff-desired {
  font-size: 0.82rem;
  font-weight: 500;
}

.restore-diff-desired.is-restore {
  color: var(--success, var(--accent-strong));
}

.restore-diff-desired.is-retain {
  color: var(--muted);
}

.restore-meta-pill {
  padding: 1px 6px;
  border: 1px solid var(--line-strong);
  border-radius: 999px;
  color: var(--muted);
  font-size: 0.67rem;
}

.restore-item-note {
  margin: 0;
  color: var(--muted);
  font-size: 0.74rem;
  line-height: 1.4;
}

.restore-conflict-box {
  display: grid;
  gap: 6px;
  padding-top: 4px;
  border-top: 1px dashed var(--line);
}

.restore-conflict-toggle {
  justify-self: start;
  padding: 0;
  border: 0;
  background: transparent;
  color: var(--accent-strong);
  font-size: 0.75rem;
  font-weight: 600;
  cursor: pointer;
}

.restore-conflict-toggle:hover {
  text-decoration: underline;
}

.restore-three-way {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 8px;
  margin: 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: var(--surface-strong);
  border: 1px solid var(--line);
}

.restore-three-way dt {
  color: var(--faint);
  font-size: 0.7rem;
}

.restore-three-way dd {
  margin: 2px 0 0;
  color: var(--ink);
  font-size: 0.76rem;
  font-weight: 600;
}

.restore-action-tag,
.restore-state-pill {
  display: inline-flex;
  align-items: center;
  padding: 2px 8px;
  border: 1px solid var(--line-strong);
  border-radius: 999px;
  color: var(--muted);
  font-size: 0.71rem;
  font-weight: 600;
  white-space: nowrap;
}

.restore-action-tag.status-needsReadVerification,
.restore-action-tag.status-conflictSkipped,
.restore-action-tag.status-manualOnly,
.restore-action-tag.status-platformBlocked,
.restore-state-pill.state-conflict,
.restore-state-pill.state-pending,
.restore-state-pill.state-manualOnly {
  border-color: var(--warning);
  color: var(--warning);
}

.restore-action-tag.status-alreadyRestored,
.restore-state-pill.state-restored {
  border-color: var(--accent-strong);
  color: var(--accent-strong);
}

.restore-state-pill.state-retained {
  border-color: var(--line-strong);
  color: var(--muted);
}

.restore-state-pill.state-failed {
  border-color: var(--danger);
  color: var(--danger);
}

.restore-bottom-notes {
  display: grid;
  gap: 6px;
  padding-top: 2px;
}

.restore-cutoff-note,
.restore-risk-note,
.restore-offline-note {
  display: flex;
  align-items: flex-start;
  gap: 7px;
  margin: 0;
  font-size: 0.79rem;
  line-height: 1.45;
  color: var(--muted);
}

.restore-risk-note {
  color: var(--ink);
}

.restore-note-icon {
  flex: none;
  width: 15px;
  height: 15px;
  margin-top: 2px;
  fill: none;
  stroke: var(--muted);
  stroke-width: 1.8;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.restore-note-icon.is-warning {
  stroke: var(--warning);
}

.restore-unmodified-group {
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  font-size: 0.78rem;
  color: var(--muted);
}

.restore-unmodified-group summary {
  cursor: pointer;
  font-weight: 500;
}

.restore-unmodified-group ul {
  margin: 8px 0 0;
  padding: 0;
  list-style: none;
  display: grid;
  gap: 4px;
}

.restore-unmodified-group li {
  display: flex;
  justify-content: space-between;
  gap: 8px;
}

.restore-result-list {
  display: grid;
  gap: 8px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.restore-result-item {
  display: grid;
  gap: 6px;
  padding: 10px 12px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
}

.restore-result-row {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: 10px;
}

.restore-result-diff {
  margin: 0;
  color: var(--muted);
  font-size: 0.75rem;
}

.restore-manual-guidance {
  margin: 0;
  padding: 6px 8px;
  border-radius: 6px;
  background: var(--surface-strong);
}

.restore-manual-guidance code {
  font-family: ui-monospace, "Cascadia Mono", Consolas, monospace;
  font-size: 0.73rem;
  color: var(--ink);
  overflow-wrap: anywhere;
}

.restore-empty-note {
  margin: 0;
  padding: 12px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--muted);
  font-size: 0.8125rem;
  line-height: 1.5;
}

.restore-footer {
  display: flex;
  flex: none;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: center;
  gap: 10px;
  padding: 12px 24px 16px;
  border-top: 1px solid var(--line);
}

.restore-footer-summary {
  color: var(--muted);
  font-size: 0.8125rem;
}

.restore-footer-actions {
  display: flex;
  flex-wrap: wrap;
  justify-content: flex-end;
  gap: 8px;
  margin-left: auto;
}

@media (max-width: 600px) {
  .restore-header {
    padding: 16px 16px 12px;
  }

  .restore-body {
    padding: 12px 16px;
  }

  .restore-footer {
    padding: 12px 16px 16px;
  }

  .restore-diff-cols {
    display: none;
  }

  .restore-row-main,
  .restore-row-main.has-keep {
    grid-template-columns: minmax(0, 1fr) auto;
    row-gap: 6px;
  }

  .restore-diff-cell {
    grid-column: 1 / -1;
  }

  .restore-target-cell {
    grid-column: 1 / 2;
  }

  .restore-item-check {
    grid-column: 2 / 3;
    grid-row: 1 / 2;
    justify-content: flex-end;
  }

  .restore-three-way {
    grid-template-columns: 1fr;
  }
}
</style>
