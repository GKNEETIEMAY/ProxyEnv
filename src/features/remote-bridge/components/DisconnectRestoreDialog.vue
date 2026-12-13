<script setup lang="ts">
import { computed, ref } from "vue";
import { bridgeError, type RemoteBridgeCopy } from "../../../shared/i18n/remote-bridge";
import {
  remoteBackend,
  type DependencyConflict,
  type DeviceRecoveryProfile,
  type ExitRestoreMode,
  type ExitRestoreModeKind,
  type ManagedResourceKind,
  type ResourceState,
  type RestorePreview,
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
const selectedMode = ref<ExitRestoreModeKind>("partialRestore");
const retainIds = ref<string[]>([]);
const loading = ref(false);
const executing = ref(false);
const preview = ref<RestorePreview | null>(null);
const profile = ref<DeviceRecoveryProfile | null>(null);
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
  if (reason === "externalManualChange") return props.copy.rbRestoreReasonExternal;
  if (reason === "unknownOriginalSnapshot") return props.copy.rbRestoreReasonUnknown;
  if (reason === "inUseByOtherSession") return props.copy.rbRestoreReasonInUse;
  if (reason === "privilegeRequired") return props.copy.rbRestoreReasonPrivilege;
  return props.copy.rbRestoreStateManualOnly;
}

function conflictLabel(conflict: DependencyConflict): string {
  if (conflict.code === "requiresOpenSshInstall") return props.copy.rbRestoreConflictRequiresOpenSsh;
  if (conflict.code === "firewallWithoutActiveSshd") return props.copy.rbRestoreConflictFirewallWithoutSshd;
  return props.copy.rbRestoreConflictDependency;
}

const primaryActionLabel = computed(() => {
  if (flow.value === "retained") return props.copy.rbRestoreActionRunRetained;
  return selectedMode.value === "retainConfiguration"
    ? props.copy.rbRestoreActionDisconnectRetain
    : props.copy.rbRestoreActionDisconnectRestore;
});

const hasRetryableItems = computed(() =>
  !!report.value?.items.some((item) => item.finalState === "pending" || item.finalState === "failed"),
);

const canConfirm = computed(() => {
  if (loading.value || executing.value || props.busy) return false;
  if (preview.value && !preview.value.canExecute) return false;
  return true;
});

async function refreshDisconnectPreview(initializeDefaults = false) {
  const rev = ++loadRevision;
  loading.value = true;
  actionError.value = "";
  try {
    const next = await remoteBackend.disconnectPreview(currentModePayload());
    if (rev !== loadRevision) return;
    if (initializeDefaults) {
      retainIds.value = next.items
        .filter((item) => item.defaultRetain && item.retainable)
        .map((item) => item.resourceId);
      if (selectedMode.value === "partialRestore") {
        const synced = await remoteBackend.disconnectPreview(currentModePayload());
        if (rev !== loadRevision) return;
        preview.value = synced;
      } else {
        preview.value = next;
      }
    } else {
      preview.value = next;
    }
  } catch {
    if (rev !== loadRevision) return;
    // Fallback cleanly when running against minimal fixtures without recovery IPC.
    preview.value = null;
  } finally {
    if (rev === loadRevision) loading.value = false;
  }
}

async function openForDisconnect() {
  flow.value = "disconnect";
  selectedMode.value = "partialRestore";
  retainIds.value = [];
  preview.value = null;
  profile.value = null;
  report.value = null;
  actionError.value = "";
  if (dialog.value && !dialog.value.open) {
    dialog.value.showModal();
  }
  heading.value?.focus({ preventScroll: true });
  await refreshDisconnectPreview(true);
}

async function openForRetained(deviceId: string, platform?: TargetPlatformKind) {
  flow.value = "retained";
  selectedMode.value = "fullRestore";
  retainIds.value = [];
  preview.value = null;
  report.value = null;
  actionError.value = "";
  if (dialog.value && !dialog.value.open) {
    dialog.value.showModal();
  }
  heading.value?.focus({ preventScroll: true });
  const rev = ++loadRevision;
  loading.value = true;
  try {
    const loaded = await remoteBackend.deviceRecoveryProfile(deviceId, platform);
    if (rev !== loadRevision) return;
    profile.value = loaded;
    const activeItems = loaded.records
      .filter((r) => r.state !== "restored")
      .map((r) => ({
        resourceId: r.resourceId,
        kind: r.kind,
        scope: r.scope,
        ownership: r.ownership,
        privilege: r.privilege,
        state: r.state,
        autoRestorable: r.ownership !== "externalManual" && r.state !== "manualOnly",
        retainable: r.retainable && r.ownership !== "externalManual",
        defaultRetain: false,
        selectedAction: (r.ownership === "externalManual" ? "manualOnly" : "restore") as "restore" | "retain" | "manualOnly",
        nonRestorableReason: r.ownership === "externalManual" ? "externalManualChange" : null,
        dependencies: [],
        manualGuidance: r.manualGuidance,
      }));
    preview.value = {
      deviceId: loaded.deviceId,
      platform: loaded.platform,
      generation: loaded.revision,
      changeSetDigest: "",
      mode: selectedMode.value,
      dataPlaneCutoffAlways: true,
      items: activeItems,
      conflicts: [],
      canExecute: activeItems.some((item) => item.autoRestorable),
    };
  } catch (cause) {
    if (rev === loadRevision) actionError.value = bridgeError(cause, props.copy);
  } finally {
    if (rev === loadRevision) loading.value = false;
  }
}

async function onModeChange(nextMode: ExitRestoreModeKind) {
  selectedMode.value = nextMode;
  if (flow.value === "disconnect") {
    await refreshDisconnectPreview(false);
  }
}

async function toggleRetainItem(resourceId: string, checked: boolean) {
  const next = new Set(retainIds.value);
  if (checked) next.add(resourceId);
  else next.delete(resourceId);
  retainIds.value = [...next];
  if (flow.value === "disconnect" && selectedMode.value === "partialRestore") {
    await refreshDisconnectPreview(false);
  }
}

async function confirmAction() {
  if (!canConfirm.value) return;
  executing.value = true;
  actionError.value = "";
  try {
    if (flow.value === "disconnect") {
      if (preview.value) {
        const result = await remoteBackend.disconnectWithMode({
          confirmed: true,
          generation: preview.value.generation,
          changeSetDigest: preview.value.changeSetDigest,
          mode: currentModePayload(),
        });
        emit("disconnected");
        emit("refresh");
        if (result.report.items.length > 0) {
          report.value = result.report;
        } else {
          close();
        }
      } else {
        await remoteBackend.disconnect();
        emit("disconnected");
        emit("refresh");
        close();
      }
    } else if (profile.value) {
      const nextReport = await remoteBackend.restoreRetained({
        deviceId: profile.value.deviceId,
        expectedRevision: profile.value.revision,
        changeSetDigest: preview.value?.changeSetDigest ?? "",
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

async function retryPending() {
  if (!report.value) return;
  const deviceId = report.value.deviceId;
  await openForRetained(deviceId);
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
                  {{ stateLabel(item.finalState) }}
                </span>
              </div>
              <p v-if="item.reason" class="restore-item-note">{{ nonRestorableLabel(item.reason) }}</p>
              <p v-if="item.manualGuidance" class="restore-manual-guidance">
                <code>{{ item.manualGuidance }}</code>
              </p>
            </li>
          </ul>
        </template>

        <!-- Selection & preview screen -->
        <template v-else>
          <p class="restore-cutoff-note">{{ copy.rbRestoreCutoffNotice }}</p>

          <fieldset v-if="flow === 'disconnect'" class="restore-mode-group" :disabled="executing">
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

            <label class="restore-mode-card" :class="{ active: selectedMode === 'retainConfiguration' }">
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

          <section v-if="preview && preview.conflicts.length" class="notice notice-warning restore-conflicts" role="alert">
            <ul>
              <li v-for="conflict in preview.conflicts" :key="`${conflict.resourceId}-${conflict.dependsOnId}`">
                {{ conflictLabel(conflict) }}
              </li>
            </ul>
          </section>

          <section class="restore-items-section">
            <div class="restore-items-head">
              <h3>{{ copy.rbRestoreItemsHeading }}</h3>
              <span v-if="selectedMode === 'partialRestore' && preview?.items.length">
                {{ copy.rbRestoreKeepColumn }}
              </span>
            </div>

            <ul v-if="preview && preview.items.length" class="restore-item-list">
              <li
                v-for="item in preview.items"
                :key="item.resourceId"
                class="restore-item-row"
                :class="{ 'is-manual-only': !item.autoRestorable }"
              >
                <label v-if="selectedMode === 'partialRestore'" class="restore-item-check">
                  <input
                    type="checkbox"
                    :checked="retainIds.includes(item.resourceId)"
                    :disabled="!item.retainable || executing"
                    @change="toggleRetainItem(item.resourceId, ($event.target as HTMLInputElement).checked)"
                  />
                </label>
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
                  <p v-if="!item.autoRestorable" class="restore-item-note">
                    {{ nonRestorableLabel(item.nonRestorableReason) }}
                  </p>
                </div>
                <span class="restore-action-tag" :class="`action-${item.selectedAction}`">
                  {{
                    item.selectedAction === "retain"
                      ? copy.rbRestorePlanRetain
                      : item.selectedAction === "manualOnly"
                        ? copy.rbRestoreStateManualOnly
                        : copy.rbRestorePlanRestore
                  }}
                </span>
              </li>
            </ul>
            <p v-else class="restore-empty-note">{{ copy.rbRestoreNoManagedChanges }}</p>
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
  width: min(560px, calc(100vw - 32px));
  max-height: min(86dvh, 720px);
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
  padding: 22px 25px 14px;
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
  padding: 16px 25px;
  overflow-x: hidden;
  overflow-y: auto;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.restore-cutoff-note {
  margin: 0;
  padding: 9px 12px;
  border-left: 2px solid var(--accent-strong);
  border-radius: 0 8px 8px 0;
  background: var(--surface);
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.5;
  overflow-wrap: anywhere;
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
  grid-template-columns: 16px minmax(0, 1fr);
  align-items: start;
  gap: 10px;
  padding: 11px 13px;
  border: 1px solid var(--line);
  border-radius: 12px;
  background: var(--surface);
  cursor: pointer;
  transition: border-color 0.15s ease, background-color 0.15s ease;
}

.restore-mode-card:hover {
  border-color: var(--line-strong);
}

.restore-mode-card.active {
  border-color: var(--button-selected-border);
  background: var(--accent-soft);
}

.restore-mode-card input[type="radio"] {
  margin: 2px 0 0;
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
  color: var(--ink);
  font-size: 12.5px;
  font-weight: 650;
}

.restore-recommend-pill {
  padding: 1px 7px;
  border-radius: 999px;
  background: var(--surface-strong);
  border: 1px solid var(--line);
  color: var(--accent-strong);
  font-size: 10px;
  font-weight: 680;
}

.restore-mode-copy small {
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.restore-conflicts ul {
  margin: 0;
  padding-left: 16px;
  font-size: 11px;
  line-height: 1.5;
}

.restore-items-section {
  display: grid;
  gap: 8px;
}

.restore-items-head {
  display: grid;
  gap: 2px;
}

.restore-items-head h3 {
  margin: 0;
  color: var(--ink);
  font-size: 12px;
  font-weight: 650;
}

.restore-items-head span,
.restore-empty-note {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
  overflow-wrap: anywhere;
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
  border-radius: 10px;
  background: var(--surface);
}

.restore-item-row {
  grid-template-columns: auto minmax(0, 1fr) auto;
  align-items: start;
  gap: 10px;
}

.restore-item-row.is-manual-only {
  opacity: 0.85;
}

.restore-item-check input[type="checkbox"] {
  margin: 2px 0 0;
  accent-color: var(--accent-strong);
}

.restore-item-copy {
  display: grid;
  gap: 3px;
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
  font-size: 11.5px;
  font-weight: 620;
}

.restore-item-copy code {
  color: var(--muted);
  font: 10.5px/1.45 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  overflow-wrap: anywhere;
}

.restore-item-note {
  margin: 0;
  color: var(--muted);
  font-size: 10.5px;
  line-height: 1.45;
  overflow-wrap: anywhere;
}

.restore-manual-guidance {
  margin: 0;
  padding: 6px 8px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: var(--canvas);
}

.restore-manual-guidance code {
  color: var(--ink);
  font: 10.5px/1.5 "Cascadia Mono", Consolas, monospace;
  overflow-wrap: anywhere;
}

.restore-meta-pill,
.restore-action-tag,
.restore-state-pill {
  display: inline-flex;
  align-items: center;
  padding: 2px 7px;
  border-radius: 999px;
  font-size: 10px;
  font-weight: 650;
  white-space: nowrap;
}

.restore-meta-pill {
  background: var(--warning-soft);
  color: var(--warning);
}

.restore-meta-pill.is-manual {
  background: var(--surface-strong);
  border: 1px solid var(--line);
  color: var(--muted);
}

.restore-action-tag.action-restore,
.restore-state-pill.state-restored {
  background: var(--success-soft);
  color: var(--success);
}

.restore-action-tag.action-retain,
.restore-state-pill.state-retained {
  background: var(--accent-soft);
  color: var(--accent-strong);
}

.restore-action-tag.action-manualOnly,
.restore-state-pill.state-manualOnly {
  background: var(--surface-strong);
  border: 1px solid var(--line);
  color: var(--muted);
}

.restore-state-pill.state-conflict,
.restore-state-pill.state-pending {
  background: var(--warning-soft);
  color: var(--warning);
}

.restore-state-pill.state-failed {
  background: var(--danger-soft);
  color: var(--danger);
}

.restore-result-row {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 10px;
}

.restore-footer {
  display: flex;
  flex: none;
  flex-wrap: wrap;
  align-items: center;
  justify-content: flex-end;
  gap: 9px;
  padding: 13px 25px 18px;
  border-top: 1px solid var(--line);
}

@media (max-width: 540px) {
  .remote-restore-dialog {
    width: calc(100vw - 16px);
    max-height: calc(100dvh - 16px);
    border-radius: 14px;
  }

  .restore-header {
    padding: 16px 16px 12px;
  }

  .restore-body {
    padding: 14px 16px;
  }

  .restore-item-row {
    grid-template-columns: auto minmax(0, 1fr);
  }

  .restore-action-tag {
    grid-column: 2;
    justify-self: start;
  }

  .restore-footer {
    padding: 12px 16px 15px;
  }
}
</style>
