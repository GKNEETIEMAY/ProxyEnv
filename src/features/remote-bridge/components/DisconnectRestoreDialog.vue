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

function resourceKindLabel(kind: ManagedResourceKind): string {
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

function formatDiffValue(val?: DiffValue | null): string {
  if (!val) return props.copy.rbRestoreDiffUnknown;
  switch (val.kind) {
    case "absent":
      return props.copy.rbRestoreDiffAbsent;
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
        : props.copy.rbRestoreDiffAbsent;
    case "managedKey":
      return val.present
        ? props.copy.rbRestoreDiffKeyPresent.replace("{id}", val.fingerprintHint)
        : props.copy.rbRestoreDiffAbsent;
    case "configState":
    case "managedFiles":
      if (val.state === "original") return props.copy.rbRestoreDiffOriginal;
      if (val.state === "managedRoute") return props.copy.rbRestoreDiffManaged;
      if (val.state === "externalModified") return props.copy.rbRestoreDiffExternal;
      if (val.state === "absent") return props.copy.rbRestoreDiffAbsent;
      return props.copy.rbRestoreDiffUnknown;
    case "redacted":
      return props.copy.rbRestoreDiffRedacted;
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
  if (reason === "cleanupIncomplete") return props.copy.rbRestoreCleanupIncomplete;
  return props.copy.rbRestoreStateManualOnly;
}

function conflictLabel(conflict: DependencyConflict): string {
  if (conflict.code === "requiresOpenSshInstall") return props.copy.rbRestoreConflictRequiresOpenSsh;
  if (conflict.code === "firewallWithoutActiveSshd") return props.copy.rbRestoreConflictFirewallWithoutSshd;
  return props.copy.rbRestoreConflictDependency;
}

function isConflictItem(item: RestorePreviewItem): boolean {
  return item.compareState === "externalConflict" || item.state === "conflict";
}

function isUnverifiedItem(item: RestorePreviewItem): boolean {
  return item.compareState === "unverified" || item.current?.kind === "unknown";
}

function toggleConflictDetails(resourceId: string) {
  if (expandedConflicts.value.includes(resourceId)) {
    expandedConflicts.value = expandedConflicts.value.filter((id) => id !== resourceId);
  } else {
    expandedConflicts.value = [...expandedConflicts.value, resourceId];
  }
}

const activeItems = computed(() =>
  (preview.value?.items ?? []).filter((item) => !item.unmodifiedPreexisting),
);

const unmodifiedItems = computed(() =>
  (preview.value?.items ?? []).filter((item) => !!item.unmodifiedPreexisting),
);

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

async function fetchAuthoritativePreview(modePayload: ExitRestoreMode): Promise<RestorePreview> {
  if (flow.value === "disconnect") {
    return remoteBackend.disconnectPreview(modePayload);
  }
  return remoteBackend.restoreRetainedPreview(
    retainedDeviceId.value,
    retainedPlatform.value,
    modePayload,
  );
}

async function refreshPreview(initializeDefaults = false) {
  const rev = ++loadRevision;
  loading.value = true;
  previewError.value = "";
  actionError.value = "";
  try {
    const next = await fetchAuthoritativePreview(currentModePayload());
    if (rev !== loadRevision) return;
    if (initializeDefaults) {
      retainIds.value = next.items
        .filter((item) => item.defaultRetain && item.retainable)
        .map((item) => item.resourceId);
      if (selectedMode.value === "partialRestore") {
        const synced = await fetchAuthoritativePreview(currentModePayload());
        if (rev !== loadRevision) return;
        preview.value = synced;
      } else {
        preview.value = next;
      }
    } else {
      preview.value = next;
    }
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
        <h2 id="remote-confirm-title" ref="heading" tabindex="-1">
          {{ report ? copy.rbRestoreResultTitle : flow === "retained" ? copy.rbRestoreRetainedTitle : copy.rbRestoreDialogTitle }}
        </h2>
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
                  <strong>{{ resourceKindLabel(item.kind) }}</strong>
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

        <!-- Selection & Authoritative Config Diff preview screen -->
        <template v-else>
          <p class="restore-cutoff-note">{{ copy.rbRestoreCutoffNotice }}</p>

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

          <fieldset class="restore-mode-group" :disabled="executing || loading">
            <label class="restore-mode-card" :class="{ active: selectedMode === 'partialRestore' }">
              <input
                type="radio"
                name="restore-exit-mode"
                value="partialRestore"
                :checked="selectedMode === 'partialRestore'"
                @change="onModeChange('partialRestore')"
              />
              <span class="restore-mode-copy">
                <span class="restore-mode-title">
                  <strong>{{ copy.rbRestoreModePartialTitle }}</strong>
                  <span class="restore-recommend-pill">{{ copy.rbRestoreRecommended }}</span>
                </span>
                <small>{{ copy.rbRestoreModePartialDesc }}</small>
              </span>
            </label>

            <label class="restore-mode-card" :class="{ active: selectedMode === 'fullRestore' }">
              <input
                type="radio"
                name="restore-exit-mode"
                value="fullRestore"
                :checked="selectedMode === 'fullRestore'"
                @change="onModeChange('fullRestore')"
              />
              <span class="restore-mode-copy">
                <span class="restore-mode-title">
                  <strong>{{ copy.rbRestoreModeFullTitle }}</strong>
                </span>
                <small>{{ copy.rbRestoreModeFullDesc }}</small>
              </span>
            </label>

            <label
              v-if="flow === 'disconnect'"
              class="restore-mode-card"
              :class="{ active: selectedMode === 'retainConfiguration' }"
            >
              <input
                type="radio"
                name="restore-exit-mode"
                value="retainConfiguration"
                :checked="selectedMode === 'retainConfiguration'"
                @change="onModeChange('retainConfiguration')"
              />
              <span class="restore-mode-copy">
                <span class="restore-mode-title">
                  <strong>{{ copy.rbRestoreModeRetainTitle }}</strong>
                </span>
                <small>{{ copy.rbRestoreModeRetainDesc }}</small>
              </span>
            </label>
          </fieldset>

          <p v-if="showOfflineNotice" class="notice notice-warning restore-offline-note" role="status">
            {{ copy.rbRestoreOfflineNotice }}
          </p>

          <p v-if="hasRemoteAccessRisk" class="notice notice-warning restore-risk-note" role="alert">
            {{ copy.rbRestoreRiskRemoteAccess }}
          </p>

          <section v-if="preview && preview.conflicts.length" class="notice notice-warning restore-conflicts" role="alert">
            <ul>
              <li v-for="conflict in preview.conflicts" :key="`${conflict.resourceId}-${conflict.dependsOnId}`">
                {{ conflictLabel(conflict) }}
              </li>
            </ul>
          </section>

          <section v-if="!previewError" class="restore-items-section">
            <div class="restore-items-head">
              <h3>{{ copy.rbRestoreItemsHeading }}</h3>
              <span v-if="selectedMode === 'partialRestore' && activeItems.length">
                {{ copy.rbRestoreKeepColumn }}
              </span>
            </div>

            <div v-if="preview && activeItems.length" class="restore-diff-table">
              <div class="restore-diff-cols" aria-hidden="true">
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
                  <div class="restore-row-main">
                    <div class="restore-item-copy">
                      <div class="restore-item-title-line">
                        <strong>{{ resourceKindLabel(item.kind) }}</strong>
                        <span v-if="item.privilege === 'elevatedAdmin'" class="restore-meta-pill">
                          {{ copy.rbRestoreAdminBadge }}
                        </span>
                        <span v-if="!item.autoRestorable" class="restore-meta-pill is-manual">
                          {{ copy.rbRestoreManualOnlyBadge }}
                        </span>
                      </div>
                      <code>{{ item.scope }}</code>
                    </div>

                    <div class="restore-diff-cell">
                      <span class="restore-diff-pair">
                        <span class="diff-orig">{{ formatDiffValue(item.original) }}</span>
                        <span class="diff-arrow" aria-hidden="true">→</span>
                        <span class="diff-curr" :class="{ 'is-unknown': item.current?.kind === 'unknown', 'is-conflict': isConflictItem(item) }">
                          {{ formatDiffValue(item.current) }}
                        </span>
                      </span>
                      <span v-if="item.sessionBefore" class="restore-session-before">
                        {{ copy.rbRestoreSessionBeforeNote }}: {{ formatDiffValue(item.sessionBefore) }}
                      </span>
                    </div>

                    <div class="restore-target-cell">
                      <span class="restore-diff-desired">{{ formatDiffValue(item.desired) }}</span>
                      <span class="restore-action-tag" :class="`action-${item.selectedAction}`">
                        {{
                          item.selectedAction === "retain"
                            ? copy.rbRestorePlanRetain
                            : item.selectedAction === "manualOnly"
                              ? copy.rbRestoreStateManualOnly
                              : copy.rbRestorePlanRestore
                        }}
                      </span>
                    </div>

                    <label v-if="selectedMode === 'partialRestore'" class="restore-item-check">
                      <input
                        type="checkbox"
                        :checked="retainIds.includes(item.resourceId)"
                        :disabled="!item.retainable || executing || loading"
                        :aria-label="`${copy.rbRestoreColKeep} ${resourceKindLabel(item.kind)}`"
                        @change="toggleRetainItem(item.resourceId, ($event.target as HTMLInputElement).checked)"
                      />
                    </label>
                  </div>

                  <p v-if="!item.autoRestorable && item.nonRestorableReason" class="restore-item-note">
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
                  <strong>{{ resourceKindLabel(u.kind) }}</strong>
                  <span>{{ formatDiffValue(u.current) }}</span>
                </li>
              </ul>
            </details>
          </section>
        </template>
      </div>

      <footer class="restore-footer">
        <template v-if="report">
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
        </template>
        <template v-else>
          <button class="secondary-action" type="button" :disabled="executing" @click="close">
            {{ copy.rbCancel }}
          </button>
          <button
            class="primary-action restore-confirm-action"
            type="button"
            :disabled="!canConfirm"
            @click="confirmAction"
          >
            {{ primaryActionLabel }}
          </button>
        </template>
      </footer>
    </div>
  </dialog>
</template>

<style scoped>
.remote-restore-dialog {
  width: min(640px, calc(100vw - 28px));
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
  padding: 20px 24px 12px;
  border-bottom: 1px solid var(--line);
}

.restore-header h2:focus {
  outline: none;
}

.restore-body {
  display: flex;
  min-width: 0;
  min-height: 0;
  flex: 1 1 auto;
  flex-direction: column;
  gap: 12px;
  padding: 14px 24px;
  overflow-x: hidden;
  overflow-y: auto;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.restore-cutoff-note {
  margin: 0;
  padding: 8px 12px;
  border-left: 2px solid var(--accent-strong);
  border-radius: 0 8px 8px 0;
  background: var(--surface-subtle);
  color: var(--text-secondary);
  font-size: 0.8125rem;
  line-height: 1.5;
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

.restore-mode-group {
  display: grid;
  gap: 8px;
  margin: 0;
  padding: 0;
  border: 0;
}

.restore-mode-card {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr);
  gap: 10px;
  align-items: start;
  padding: 10px 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  cursor: pointer;
  transition: border-color 140ms ease, background-color 140ms ease;
}

.restore-mode-card:hover {
  border-color: var(--line-strong);
}

.restore-mode-card.active {
  border-color: var(--accent-strong);
  background: var(--surface-subtle);
}

.restore-mode-card input[type="radio"] {
  margin-top: 3px;
  accent-color: var(--accent-strong);
}

.restore-mode-copy {
  display: grid;
  gap: 3px;
  min-width: 0;
}

.restore-mode-title {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.restore-mode-title strong {
  color: var(--text);
  font-size: 0.875rem;
  font-weight: 600;
}

.restore-mode-copy small {
  color: var(--text-secondary);
  font-size: 0.78rem;
  line-height: 1.45;
}

.restore-recommend-pill {
  padding: 1px 7px;
  border: 1px solid var(--accent-strong);
  border-radius: 999px;
  color: var(--accent-strong);
  font-size: 0.7rem;
  font-weight: 600;
}

.restore-conflicts ul {
  margin: 0;
  padding-left: 18px;
  display: grid;
  gap: 4px;
}

.restore-offline-note,
.restore-risk-note {
  margin: 0;
  font-size: 0.8125rem;
  line-height: 1.45;
}

.restore-items-section {
  display: grid;
  gap: 8px;
}

.restore-items-head {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: baseline;
  gap: 6px;
}

.restore-items-head h3 {
  margin: 0;
  color: var(--text);
  font-size: 0.875rem;
  font-weight: 600;
}

.restore-items-head span {
  color: var(--text-muted);
  font-size: 0.75rem;
}

.restore-diff-table {
  display: grid;
  gap: 6px;
}

.restore-diff-cols {
  display: grid;
  grid-template-columns: minmax(0, 1.35fr) minmax(0, 1.25fr) minmax(0, 0.9fr) auto;
  gap: 10px;
  padding: 0 11px;
  color: var(--text-muted);
  font-size: 0.72rem;
  font-weight: 600;
}

.restore-diff-cols .col-keep {
  text-align: center;
  min-width: 34px;
}

.restore-item-list,
.restore-result-list {
  display: grid;
  gap: 6px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.restore-item-row,
.restore-result-item {
  display: grid;
  gap: 6px;
  padding: 9px 11px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
}

.restore-item-row.is-manual-only {
  background: var(--surface-subtle);
}

.restore-item-row.is-conflict {
  border-color: var(--warning);
}

.restore-row-main {
  display: grid;
  grid-template-columns: minmax(0, 1.35fr) minmax(0, 1.25fr) minmax(0, 0.9fr) auto;
  gap: 10px;
  align-items: center;
}

.restore-item-check {
  display: flex;
  justify-content: center;
  align-items: center;
  min-width: 34px;
}

.restore-item-check input[type="checkbox"] {
  accent-color: var(--accent-strong);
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
  gap: 5px;
}

.restore-item-copy strong {
  color: var(--text);
  font-size: 0.8125rem;
  font-weight: 600;
}

.restore-item-copy code {
  color: var(--text-muted);
  font-family: ui-monospace, "Cascadia Mono", Consolas, monospace;
  font-size: 0.72rem;
  overflow-wrap: anywhere;
}

.restore-diff-cell {
  display: grid;
  gap: 2px;
  min-width: 0;
  font-size: 0.76rem;
}

.restore-diff-pair {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 4px;
  color: var(--text-secondary);
}

.diff-arrow {
  color: var(--text-muted);
}

.diff-curr {
  color: var(--text);
  font-weight: 500;
}

.diff-curr.is-unknown {
  color: var(--text-muted);
  font-style: italic;
}

.diff-curr.is-conflict {
  color: var(--warning);
  font-weight: 600;
}

.restore-session-before {
  color: var(--text-muted);
  font-size: 0.7rem;
}

.restore-target-cell {
  display: grid;
  gap: 3px;
  justify-items: start;
  min-width: 0;
}

.restore-diff-desired {
  color: var(--text);
  font-size: 0.75rem;
  font-weight: 500;
}

.restore-meta-pill {
  padding: 1px 6px;
  border: 1px solid var(--line-strong);
  border-radius: 999px;
  color: var(--text-secondary);
  font-size: 0.68rem;
}

.restore-meta-pill.is-manual {
  border-color: var(--warning);
  color: var(--warning);
}

.restore-item-note {
  margin: 0;
  color: var(--text-secondary);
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
  background: var(--surface-subtle);
}

.restore-three-way dt {
  color: var(--text-muted);
  font-size: 0.7rem;
}

.restore-three-way dd {
  margin: 2px 0 0;
  color: var(--text);
  font-size: 0.76rem;
  font-weight: 600;
}

.restore-action-tag,
.restore-state-pill {
  padding: 2px 8px;
  border: 1px solid var(--line-strong);
  border-radius: 999px;
  color: var(--text-secondary);
  font-size: 0.7rem;
  font-weight: 600;
  white-space: nowrap;
}

.restore-action-tag.action-restore,
.restore-state-pill.state-restored {
  border-color: var(--accent-strong);
  color: var(--accent-strong);
}

.restore-action-tag.action-retain,
.restore-state-pill.state-retained {
  border-color: var(--line-strong);
  color: var(--text-secondary);
}

.restore-action-tag.action-manualOnly,
.restore-state-pill.state-conflict,
.restore-state-pill.state-pending,
.restore-state-pill.state-manualOnly {
  border-color: var(--warning);
  color: var(--warning);
}

.restore-state-pill.state-failed {
  border-color: var(--danger);
  color: var(--danger);
}

.restore-unmodified-group {
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface-subtle);
  font-size: 0.78rem;
  color: var(--text-secondary);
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

.restore-result-row {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: 10px;
}

.restore-result-diff {
  margin: 0;
  color: var(--text-secondary);
  font-size: 0.75rem;
}

.restore-manual-guidance {
  margin: 0;
  padding: 6px 8px;
  border-radius: 6px;
  background: var(--surface-subtle);
}

.restore-manual-guidance code {
  font-family: ui-monospace, "Cascadia Mono", Consolas, monospace;
  font-size: 0.73rem;
  color: var(--text);
  overflow-wrap: anywhere;
}

.restore-empty-note {
  margin: 0;
  color: var(--text-secondary);
  font-size: 0.8125rem;
  line-height: 1.5;
}

.restore-footer {
  display: flex;
  flex: none;
  flex-wrap: wrap;
  justify-content: flex-end;
  gap: 8px;
  padding: 12px 24px 18px;
  border-top: 1px solid var(--line);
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

  .restore-row-main {
    grid-template-columns: minmax(0, 1fr) auto;
    row-gap: 6px;
  }

  .restore-diff-cell {
    grid-column: 1 / -1;
  }

  .restore-target-cell {
    grid-column: 1 / 2;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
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
