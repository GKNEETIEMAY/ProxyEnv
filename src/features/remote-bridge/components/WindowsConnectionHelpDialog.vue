<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref } from "vue";
import type { RemoteBridgeCopy } from "../../../shared/i18n/remote-bridge";
import { useNotification } from "../../../shared/state/notifications";
import { useCommandCopy } from "../composables/useCommandCopy";
import { remoteBackend, type CandidateEndpointProbeResult } from "../state";
import {
  parseWindowsConnectionReport,
  WINDOWS_CONNECTION_QUERY_COMMAND,
  WINDOWS_SSH_ADDRESS_EXAMPLES,
  type ParsedWindowsConnectionReport,
  type WindowsReportCandidate,
} from "../windows-connection-help";
import {
  buildScopedFirewallRulePlan,
  validateOfflineOpenSshBundle,
  WINDOWS_SSH_AUTOSTART_SERVICE_COMMAND,
  WINDOWS_SSH_CHECK_CAPABILITY_COMMAND,
  WINDOWS_SSH_CHECK_FIREWALL_COMMAND,
  WINDOWS_SSH_CLIENT_VERIFY_SPEC,
  WINDOWS_SSH_INSTALL_SERVER_COMMAND,
  WINDOWS_SSH_OPTIONAL_PRIVATE_PROFILE_NOTE_COMMAND,
  WINDOWS_SSH_START_SERVICE_COMMAND,
  type OfflineOpenSshTargetArch,
} from "../windows-ssh-setup";
import WindowsCommandCard from "./WindowsCommandCard.vue";

const props = defineProps<{ copy: RemoteBridgeCopy }>();
const emit = defineEmits<{
  applyCandidate: [payload: { displayName: string; destination: string; port: number }];
}>();

const dialog = ref<HTMLDialogElement>();
const body = ref<HTMLElement>();
const heading = ref<HTMLElement>();
const fileInput = ref<HTMLInputElement>();
const queryExpanded = ref(false);
const importExpanded = ref(false);
const step2Expanded = ref(false);
const offlineExpanded = ref(false);
const step3Expanded = ref(false);
const advancedExpanded = ref(false);
const faqExpanded = ref(false);
const resetSignal = ref(0);
const docked = ref(false);
const dragX = ref(0);
const dragY = ref(0);
const reportRawText = ref("");
const reportError = ref("");
const parsedReport = ref<ParsedWindowsConnectionReport | null>(null);
const probingCandidates = ref(false);
const probeResults = ref<Record<string, CandidateEndpointProbeResult>>({});
const scopedClientIp = ref("");
const scopedSshPort = ref(22);
const scopedProfile = ref<"Public" | "Private" | "Domain">("Public");
const offlinePackagePath = ref("");
const offlineTargetArch = ref<OfflineOpenSshTargetArch>("amd64");
const offlineObservedSha = ref("");
const offlineExpectedSha = ref("");
let previousFocus: HTMLElement | null = null;
let dragOrigin: { pointerX: number; pointerY: number; startX: number; startY: number } | null = null;

const { copy: copyCommand, isCopied, copyFailed, reset: resetCopy } = useCommandCopy();

useNotification(
  () => (copyFailed.value ? props.copy.rbWinConnHelpCopyError : ""),
  "error",
  "remote-win-conn-help",
);

const scopedFirewallPlan = computed(() => buildScopedFirewallRulePlan({
  clientIp: scopedClientIp.value,
  sshPort: Number(scopedSshPort.value),
  networkProfile: scopedProfile.value,
}));

const offlineValidation = computed(() => validateOfflineOpenSshBundle({
  packagePath: offlinePackagePath.value,
  targetArch: offlineTargetArch.value,
  targetOsBuild: parsedReport.value?.osBuild ?? null,
  observedSha256: offlineObservedSha.value,
  expectedSha256: offlineExpectedSha.value,
  existingSshdInstalled: parsedReport.value?.sshdStatus === "Running" || parsedReport.value?.sshdStatus === "Stopped",
}));

const panelStyle = computed(() => (
  docked.value
    ? undefined
    : { transform: `translate(${dragX.value}px, ${dragY.value}px)` }
));

const faqItems = computed(() => [
  { id: "pin", title: props.copy.rbWinGuideFaqPinTitle, body: props.copy.rbWinGuideFaqPinBody, warning: true },
  { id: "key", title: props.copy.rbWinGuideFaqKeyTitle, body: props.copy.rbWinGuideFaqKeyBody, warning: false },
  { id: "accounts", title: props.copy.rbWinGuideFaqAccountsTitle, body: props.copy.rbWinGuideFaqAccountsBody, warning: false },
  { id: "network", title: props.copy.rbWinGuideFaqNetworkTitle, body: props.copy.rbWinGuideFaqNetworkBody, warning: false },
]);

function onWindowKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && dialog.value?.open) {
    event.stopPropagation();
    event.preventDefault();
    close();
  }
}

function onPointerMove(event: PointerEvent) {
  if (!dragOrigin) return;
  const dx = event.clientX - dragOrigin.pointerX;
  const dy = event.clientY - dragOrigin.pointerY;
  dragX.value = Math.max(-360, Math.min(240, dragOrigin.startX + dx));
  dragY.value = Math.max(-320, Math.min(240, dragOrigin.startY + dy));
}

function onPointerUp() {
  dragOrigin = null;
  window.removeEventListener("pointermove", onPointerMove);
  window.removeEventListener("pointerup", onPointerUp);
}

function startDrag(event: PointerEvent) {
  if (docked.value) return;
  if ((event.target as HTMLElement | null)?.closest("button")) return;
  dragOrigin = {
    pointerX: event.clientX,
    pointerY: event.clientY,
    startX: dragX.value,
    startY: dragY.value,
  };
  window.addEventListener("pointermove", onPointerMove);
  window.addEventListener("pointerup", onPointerUp);
}

function toggleDock() {
  docked.value = !docked.value;
  if (docked.value) {
    dragX.value = 0;
    dragY.value = 0;
  }
}

function parseImportedText() {
  reportError.value = "";
  probeResults.value = {};
  const result = parseWindowsConnectionReport(reportRawText.value);
  if (!result.ok) {
    parsedReport.value = null;
    reportError.value = props.copy.rbWinGuideImportError;
    return;
  }
  parsedReport.value = result.report;
  const firstPort = result.report.sshdPorts[0];
  if (firstPort) scopedSshPort.value = firstPort;
  const firstProfile = result.report.candidates[0]?.networkProfile;
  if (firstProfile === "Public" || firstProfile === "Private") {
    scopedProfile.value = firstProfile;
  } else if (firstProfile === "DomainAuthenticated") {
    scopedProfile.value = "Domain";
  }
  if (result.report.cpuArch !== "unknown") {
    offlineTargetArch.value = result.report.cpuArch;
  }
}

function triggerFileImport() {
  fileInput.value?.click();
}

async function onReportFileSelected(event: Event) {
  const input = event.target as HTMLInputElement;
  const file = input.files?.[0];
  input.value = "";
  if (!file) return;
  if (file.size > 32 * 1024) {
    parsedReport.value = null;
    reportError.value = props.copy.rbWinGuideImportError;
    return;
  }
  reportRawText.value = await file.text();
  parseImportedText();
}

async function probeImportedCandidates() {
  if (!parsedReport.value || probingCandidates.value) return;
  probingCandidates.value = true;
  try {
    const req = parsedReport.value.candidates.map((c) => ({ host: c.ip, port: c.port }));
    const results = await remoteBackend.probeCandidateEndpoints(req);
    const map: Record<string, CandidateEndpointProbeResult> = {};
    for (const item of results) {
      map[`${item.host}:${item.port}`] = item;
    }
    probeResults.value = map;
  } catch {
    // Keep candidate list usable even if probe IPC is unavailable in preview/fixture mode.
  } finally {
    probingCandidates.value = false;
  }
}

function applyCandidateToForm(candidate: WindowsReportCandidate) {
  emit("applyCandidate", {
    displayName: parsedReport.value?.computerName || "",
    destination: candidate.destination,
    port: candidate.port,
  });
}

function open() {
  previousFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  if (!dialog.value?.open) {
    resetCopy();
    queryExpanded.value = false;
    importExpanded.value = false;
    step2Expanded.value = false;
    offlineExpanded.value = false;
    step3Expanded.value = false;
    advancedExpanded.value = false;
    faqExpanded.value = false;
    reportRawText.value = "";
    reportError.value = "";
    parsedReport.value = null;
    probeResults.value = {};
    scopedClientIp.value = "";
    scopedSshPort.value = 22;
    scopedProfile.value = "Public";
    offlinePackagePath.value = "";
    offlineObservedSha.value = "";
    offlineExpectedSha.value = "";
    dragX.value = 0;
    dragY.value = 0;
    resetSignal.value += 1;
    // DF-CLOSE-05 (R-10): Non-modal floating/dockable assistant so user can edit
    // the connection form simultaneously and preserve state across window switches.
    dialog.value?.show();
    window.addEventListener("keydown", onWindowKeydown, true);
  }
  void nextTick(() => {
    if (body.value) body.value.scrollTop = 0;
    heading.value?.focus({ preventScroll: true });
  });
}

function close() {
  resetCopy();
  onPointerUp();
  window.removeEventListener("keydown", onWindowKeydown, true);
  if (dialog.value?.open) {
    dialog.value.close();
  }
  previousFocus?.focus({ preventScroll: true });
}

onBeforeUnmount(() => {
  onPointerUp();
  window.removeEventListener("keydown", onWindowKeydown, true);
});

defineExpose({ open, close });
</script>

<template>
  <dialog
    ref="dialog"
    class="confirmation-dialog remote-win-conn-help-dialog"
    :class="{ 'is-docked': docked }"
    :style="panelStyle"
    data-non-modal="true"
    aria-labelledby="remote-win-conn-help-title"
    aria-describedby="remote-win-conn-help-intro"
    @cancel.prevent="close"
    @keydown.esc.stop.prevent="close"
  >
    <div class="win-guide-shell">
      <header class="win-guide-header" @pointerdown="startDrag">
        <div class="win-guide-title-group">
          <h2 id="remote-win-conn-help-title" ref="heading" tabindex="-1">{{ copy.rbWinConnHelpTitle }}</h2>
          <p id="remote-win-conn-help-intro" class="win-guide-intro">{{ copy.rbWinConnHelpIntro }}</p>
        </div>
        <div class="win-guide-header-actions">
          <button
            class="win-conn-help-dock-btn"
            type="button"
            :title="docked ? copy.rbWinGuideFloatPanel : copy.rbWinGuideDockRight"
            :aria-label="docked ? copy.rbWinGuideFloatPanel : copy.rbWinGuideDockRight"
            @click="toggleDock"
          >
            {{ docked ? copy.rbWinGuideFloatPanel : copy.rbWinGuideDockRight }}
          </button>
          <button
            class="win-conn-help-close-icon"
            type="button"
            :title="copy.rbClose"
            :aria-label="`${copy.rbClose} ${copy.rbWinConnHelpTitle}`"
            @click="close"
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M6 6 18 18M18 6 6 18" />
            </svg>
          </button>
        </div>
      </header>

      <div ref="body" class="win-guide-body">
        <!-- Step 01: Get connection details (always concise & immediately actionable) -->
        <section class="win-guide-step" data-step="1" :aria-label="copy.rbWinGuideStep1Title">
          <div class="win-guide-step-head">
            <span class="win-guide-step-num" aria-hidden="true">01</span>
            <div class="win-guide-step-copy">
              <h3>{{ copy.rbWinGuideStep1Title }}</h3>
              <span class="win-guide-step-meta">{{ copy.rbWinGuideStep1Meta }}</span>
            </div>
            <div class="win-guide-step-primary-actions">
              <button
                class="primary-action win-conn-help-copy"
                :class="{ 'is-copied': isCopied('queryConnection') }"
                data-command-id="queryConnection"
                type="button"
                @click="copyCommand('queryConnection', WINDOWS_CONNECTION_QUERY_COMMAND)"
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <path v-if="isCopied('queryConnection')" d="m5 12 4 4L19 6" />
                  <template v-else>
                    <rect x="8" y="8" width="12" height="13" rx="2" />
                    <path d="M15 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h3" />
                  </template>
                </svg>
                <span>{{ isCopied('queryConnection') ? copy.rbCopied : copy.rbWinConnHelpCopyCommand }}</span>
              </button>
            </div>
          </div>

          <p class="win-guide-step-hint">{{ copy.rbWinGuideStep1Hint }}</p>

          <div class="win-guide-step1-footer">
            <div class="win-guide-examples">
              <span>{{ copy.rbWinConnHelpExamplesLabel }}</span>
              <code>{{ WINDOWS_SSH_ADDRESS_EXAMPLES.localAccount }}</code>
              <code>{{ WINDOWS_SSH_ADDRESS_EXAMPLES.domainAccount }}</code>
            </div>
            <button
              class="text-action win-guide-inline-toggle"
              type="button"
              :aria-expanded="queryExpanded"
              aria-controls="win-guide-query-code"
              @click="queryExpanded = !queryExpanded"
            >
              <span>{{ queryExpanded ? copy.rbWinGuideHideCommand : copy.rbWinGuideViewCommand }}</span>
              <svg class="win-guide-chevron" :class="{ open: queryExpanded }" viewBox="0 0 24 24" aria-hidden="true">
                <path d="m6 9 6 6 6-6" />
              </svg>
            </button>
          </div>

          <pre v-if="queryExpanded" id="win-guide-query-code" class="win-guide-code"><code>{{ WINDOWS_CONNECTION_QUERY_COMMAND }}</code></pre>

          <!-- Structured report import (clipboard paste or saved report file) -->
          <details
            class="win-guide-sub-disclosure win-guide-import-box"
            data-accordion="report-import"
            :open="importExpanded"
            @toggle="importExpanded = ($event.target as HTMLDetailsElement).open"
          >
            <summary class="win-guide-sub-summary">
              <strong>{{ copy.rbWinGuideImportTitle }}</strong>
              <svg class="win-guide-chevron" viewBox="0 0 24 24" aria-hidden="true">
                <path d="m6 9 6 6 6-6" />
              </svg>
            </summary>
            <div class="win-guide-sub-body">
              <textarea
                v-model="reportRawText"
                class="win-guide-import-textarea"
                rows="3"
                :placeholder="copy.rbWinGuideImportPlaceholder"
              />
              <div class="win-guide-import-actions">
                <button class="secondary-action win-guide-parse-btn" type="button" @click="parseImportedText">
                  {{ copy.rbWinGuideImportAction }}
                </button>
                <button class="secondary-action" type="button" @click="triggerFileImport">
                  {{ copy.rbWinGuideImportFile }}
                </button>
                <input
                  ref="fileInput"
                  type="file"
                  accept=".txt,.json,text/plain,application/json"
                  class="win-guide-hidden-file"
                  @change="onReportFileSelected"
                />
                <button
                  v-if="parsedReport"
                  class="secondary-action win-guide-probe-btn"
                  type="button"
                  :disabled="probingCandidates"
                  @click="probeImportedCandidates"
                >
                  {{ probingCandidates ? copy.rbWinGuideProbingCandidates : copy.rbWinGuideProbeCandidates }}
                </button>
              </div>
              <p v-if="reportError" class="win-guide-import-error" role="alert">{{ reportError }}</p>
              <div v-if="parsedReport" class="win-guide-import-results">
                <p class="win-guide-unverified-note">{{ copy.rbWinGuideUnverifiedNotice }}</p>
                <div class="win-guide-report-meta">
                  <span>{{ parsedReport.computerName }}</span>
                  <span v-if="parsedReport.osBuild">Build {{ parsedReport.osBuild }} · {{ parsedReport.cpuArch }}</span>
                  <span>sshd: {{ parsedReport.sshdStatus }} ({{ parsedReport.sshdPorts.join(", ") }})</span>
                </div>
                <ul class="win-guide-candidate-list">
                  <li v-for="cand in parsedReport.candidates" :key="`${cand.ip}:${cand.port}`" class="win-guide-candidate-row">
                    <div class="win-guide-candidate-info">
                      <code>{{ cand.destination }}:{{ cand.port }}</code>
                      <span class="win-guide-candidate-meta">
                        {{ cand.interfaceAlias }} · {{ cand.networkProfile }} · {{ cand.addressFamily }}
                        <template v-if="probeResults[`${cand.ip}:${cand.port}`]">
                          ·
                          <strong :class="probeResults[`${cand.ip}:${cand.port}`].reachable ? 'probe-ok' : 'probe-fail'">
                            {{ probeResults[`${cand.ip}:${cand.port}`].reachable ? copy.rbWinGuideCandidateReachable : copy.rbWinGuideCandidateUnreachable }}
                          </strong>
                        </template>
                      </span>
                    </div>
                    <button
                      class="secondary-action win-guide-apply-btn"
                      type="button"
                      @click="applyCandidateToForm(cand)"
                    >
                      {{ copy.rbWinGuideApplyCandidate }}
                    </button>
                  </li>
                </ul>
              </div>
            </div>
          </details>
        </section>

        <!-- Step 02: Prepare SSH service (collapsed by default) -->
        <details
          class="win-guide-step win-guide-disclosure"
          data-step="2"
          data-accordion="admin-setup"
          :open="step2Expanded"
          @toggle="step2Expanded = ($event.target as HTMLDetailsElement).open"
        >
          <summary class="win-guide-disclosure-summary">
            <span class="win-guide-step-num" aria-hidden="true">02</span>
            <div class="win-guide-step-copy">
              <strong>{{ copy.rbWinGuideStep2Title }}</strong>
              <span class="win-guide-step-meta">{{ copy.rbWinGuideStep2Meta }}</span>
            </div>
            <span class="win-guide-expand-label">
              <svg class="win-guide-chevron" viewBox="0 0 24 24" aria-hidden="true">
                <path d="m6 9 6 6 6-6" />
              </svg>
            </span>
          </summary>

          <div class="win-guide-disclosure-body">
            <p class="win-guide-caution">{{ copy.rbWinGuideStep2AdminNote }}</p>

            <div class="win-guide-cmd-list">
              <WindowsCommandCard
                command-id="checkFirewall"
                :title="copy.rbWinGuideStep2DiagTitle"
                :note="copy.rbWinGuideStep2DiagNote"
                :command="WINDOWS_SSH_CHECK_FIREWALL_COMMAND"
                :copy-label="copy.rbWinSshSetupCopyStep"
                :copied-label="copy.rbCopied"
                :view-label="copy.rbWinGuideViewCommand"
                :hide-label="copy.rbWinGuideHideCommand"
                :copied="isCopied('checkFirewall')"
                :reset-signal="resetSignal"
                @copy="copyCommand('checkFirewall', WINDOWS_SSH_CHECK_FIREWALL_COMMAND)"
              />
              <WindowsCommandCard
                command-id="checkCapability"
                :title="copy.rbWinSshSetupCapTitle"
                :note="copy.rbWinSshSetupCapNote"
                :command="WINDOWS_SSH_CHECK_CAPABILITY_COMMAND"
                :copy-label="copy.rbWinSshSetupCopyStep"
                :copied-label="copy.rbCopied"
                :view-label="copy.rbWinGuideViewCommand"
                :hide-label="copy.rbWinGuideHideCommand"
                :copied="isCopied('checkCapability')"
                :reset-signal="resetSignal"
                @copy="copyCommand('checkCapability', WINDOWS_SSH_CHECK_CAPABILITY_COMMAND)"
              />
              <WindowsCommandCard
                command-id="installServer"
                :title="copy.rbWinSshSetupInstallTitle"
                :note="copy.rbWinSshSetupInstallNote"
                :command="WINDOWS_SSH_INSTALL_SERVER_COMMAND"
                caution
                :copy-label="copy.rbWinSshSetupCopyStep"
                :copied-label="copy.rbCopied"
                :view-label="copy.rbWinGuideViewCommand"
                :hide-label="copy.rbWinGuideHideCommand"
                :copied="isCopied('installServer')"
                :reset-signal="resetSignal"
                @copy="copyCommand('installServer', WINDOWS_SSH_INSTALL_SERVER_COMMAND)"
              />
              <WindowsCommandCard
                command-id="startService"
                :title="copy.rbWinSshSetupStartTitle"
                :note="copy.rbWinSshSetupStartNote"
                :command="WINDOWS_SSH_START_SERVICE_COMMAND"
                caution
                :copy-label="copy.rbWinSshSetupCopyStep"
                :copied-label="copy.rbCopied"
                :view-label="copy.rbWinGuideViewCommand"
                :hide-label="copy.rbWinGuideHideCommand"
                :copied="isCopied('startService')"
                :reset-signal="resetSignal"
                @copy="copyCommand('startService', WINDOWS_SSH_START_SERVICE_COMMAND)"
              />
            </div>

            <div class="win-guide-scoped-fw">
              <div class="win-guide-scoped-fw-head">
                <h4>{{ copy.rbWinGuideStep2FirewallTitle }}</h4>
                <p>{{ copy.rbWinGuideStep2FirewallHint }}</p>
              </div>
              <div class="win-guide-scoped-fw-fields">
                <label>
                  <span>{{ copy.rbWinGuideClientIpLabel }}</span>
                  <input
                    v-model="scopedClientIp"
                    type="text"
                    autocomplete="off"
                    maxlength="64"
                    :placeholder="copy.rbWinGuideClientIpPlaceholder"
                  />
                </label>
                <label class="win-guide-port-field">
                  <span>{{ copy.rbWinGuideSshPortLabel }}</span>
                  <input v-model.number="scopedSshPort" type="number" min="1" max="65535" step="1" />
                </label>
                <label class="win-guide-profile-field">
                  <span>{{ copy.rbWinGuideProfileLabel }}</span>
                  <select v-model="scopedProfile">
                    <option value="Public">Public</option>
                    <option value="Private">Private</option>
                    <option value="Domain">Domain</option>
                  </select>
                </label>
              </div>
              <p v-if="!scopedFirewallPlan" class="win-guide-scoped-empty">{{ copy.rbWinGuideClientIpRequired }}</p>
              <div v-else class="win-guide-cmd-list">
                <WindowsCommandCard
                  command-id="scopedFirewallAdd"
                  :title="copy.rbWinGuideScopedAddTitle"
                  :note="copy.rbWinGuideScopedAddNote"
                  :command="scopedFirewallPlan.addCommand"
                  caution
                  :copy-label="copy.rbWinSshSetupCopyStep"
                  :copied-label="copy.rbCopied"
                  :view-label="copy.rbWinGuideViewCommand"
                  :hide-label="copy.rbWinGuideHideCommand"
                  :copied="isCopied('scopedFirewallAdd')"
                  :reset-signal="resetSignal"
                  @copy="copyCommand('scopedFirewallAdd', scopedFirewallPlan.addCommand)"
                />
                <WindowsCommandCard
                  command-id="scopedFirewallRemove"
                  :title="copy.rbWinGuideScopedRemoveTitle"
                  :command="scopedFirewallPlan.removeCommand"
                  :copy-label="copy.rbWinSshSetupCopyStep"
                  :copied-label="copy.rbCopied"
                  :view-label="copy.rbWinGuideViewCommand"
                  :hide-label="copy.rbWinGuideHideCommand"
                  :copied="isCopied('scopedFirewallRemove')"
                  :reset-signal="resetSignal"
                  @copy="copyCommand('scopedFirewallRemove', scopedFirewallPlan.removeCommand)"
                />
              </div>
            </div>

            <details
              class="win-guide-sub-disclosure"
              data-accordion="offline-openssh"
              :open="offlineExpanded"
              @toggle="offlineExpanded = ($event.target as HTMLDetailsElement).open"
            >
              <summary class="win-guide-sub-summary">
                <div>
                  <strong>{{ copy.rbWinGuideOfflineTitle }}</strong>
                  <span>{{ copy.rbWinGuideOfflineHint }}</span>
                </div>
                <svg class="win-guide-chevron" viewBox="0 0 24 24" aria-hidden="true">
                  <path d="m6 9 6 6 6-6" />
                </svg>
              </summary>
              <div class="win-guide-sub-body">
                <div class="win-guide-offline-fields">
                  <label>
                    <span>{{ copy.rbWinGuideOfflinePathLabel }}</span>
                    <input v-model="offlinePackagePath" type="text" autocomplete="off" :placeholder="copy.rbWinGuideOfflinePathPlaceholder" />
                  </label>
                  <label>
                    <span>{{ copy.rbWinGuideOfflineArchLabel }}</span>
                    <select v-model="offlineTargetArch">
                      <option value="amd64">amd64 / x64</option>
                      <option value="arm64">arm64</option>
                      <option value="x86">x86</option>
                    </select>
                  </label>
                  <label>
                    <span>{{ copy.rbWinGuideOfflineObservedShaLabel }}</span>
                    <input v-model="offlineObservedSha" type="text" autocomplete="off" maxlength="64" placeholder="64-hex SHA-256" />
                  </label>
                  <label>
                    <span>{{ copy.rbWinGuideOfflineExpectedShaLabel }}</span>
                    <input v-model="offlineExpectedSha" type="text" autocomplete="off" maxlength="64" placeholder="64-hex SHA-256" />
                  </label>
                </div>
                <p v-if="!offlineValidation.ok" class="win-guide-scoped-empty">
                  {{ offlineValidation.reason === "alreadyInstalled" ? copy.rbWinGuideOfflineAlreadyInstalled : copy.rbWinGuideOfflineInvalid }}
                </p>
                <WindowsCommandCard
                  v-else
                  command-id="offlineInstallServer"
                  :title="copy.rbWinGuideOfflineCmdTitle"
                  :command="offlineValidation.installCommand"
                  caution
                  :copy-label="copy.rbWinSshSetupCopyStep"
                  :copied-label="copy.rbCopied"
                  :view-label="copy.rbWinGuideViewCommand"
                  :hide-label="copy.rbWinGuideHideCommand"
                  :copied="isCopied('offlineInstallServer')"
                  :reset-signal="resetSignal"
                  @copy="copyCommand('offlineInstallServer', offlineValidation.installCommand)"
                />
              </div>
            </details>

            <details
              class="win-guide-sub-disclosure"
              data-accordion="advanced-setup"
              :open="advancedExpanded"
              @toggle="advancedExpanded = ($event.target as HTMLDetailsElement).open"
            >
              <summary class="win-guide-sub-summary">
                <div>
                  <strong>{{ copy.rbWinGuideAdvancedTitle }}</strong>
                  <span>{{ copy.rbWinGuideAdvancedHint }}</span>
                </div>
                <svg class="win-guide-chevron" viewBox="0 0 24 24" aria-hidden="true">
                  <path d="m6 9 6 6 6-6" />
                </svg>
              </summary>
              <div class="win-guide-sub-body">
                <WindowsCommandCard
                  command-id="enableAutoStart"
                  :title="copy.rbWinSshSetupAutostartTitle"
                  :note="copy.rbWinSshSetupAutostartNote"
                  :command="WINDOWS_SSH_AUTOSTART_SERVICE_COMMAND"
                  :copy-label="copy.rbWinSshSetupCopyStep"
                  :copied-label="copy.rbCopied"
                  :view-label="copy.rbWinGuideViewCommand"
                  :hide-label="copy.rbWinGuideHideCommand"
                  :copied="isCopied('enableAutoStart')"
                  :reset-signal="resetSignal"
                  @copy="copyCommand('enableAutoStart', WINDOWS_SSH_AUTOSTART_SERVICE_COMMAND)"
                />
                <WindowsCommandCard
                  command-id="optionalPrivateProfile"
                  :title="copy.rbWinGuidePrivateProfileTitle"
                  :note="copy.rbWinGuidePrivateProfileNote"
                  :command="WINDOWS_SSH_OPTIONAL_PRIVATE_PROFILE_NOTE_COMMAND"
                  :copy-label="copy.rbWinSshSetupCopyStep"
                  :copied-label="copy.rbCopied"
                  :view-label="copy.rbWinGuideViewCommand"
                  :hide-label="copy.rbWinGuideHideCommand"
                  :copied="isCopied('optionalPrivateProfile')"
                  :reset-signal="resetSignal"
                  @copy="copyCommand('optionalPrivateProfile', WINDOWS_SSH_OPTIONAL_PRIVATE_PROFILE_NOTE_COMMAND)"
                />
              </div>
            </details>
          </div>
        </details>

        <!-- Step 03: Verify and connect (collapsed by default) -->
        <details
          class="win-guide-step win-guide-disclosure"
          data-step="3"
          data-accordion="client-verify"
          :open="step3Expanded"
          @toggle="step3Expanded = ($event.target as HTMLDetailsElement).open"
        >
          <summary class="win-guide-disclosure-summary">
            <span class="win-guide-step-num" aria-hidden="true">03</span>
            <div class="win-guide-step-copy">
              <strong>{{ copy.rbWinGuideStep3Title }}</strong>
              <span class="win-guide-step-meta">{{ copy.rbWinGuideStep3Meta }}</span>
            </div>
            <span class="win-guide-expand-label">
              <svg class="win-guide-chevron" viewBox="0 0 24 24" aria-hidden="true">
                <path d="m6 9 6 6 6-6" />
              </svg>
            </span>
          </summary>

          <div class="win-guide-disclosure-body">
            <p class="win-guide-step-hint">{{ copy.rbWinGuideStep3Hint }}</p>
            <div class="win-guide-cmd-list">
              <WindowsCommandCard
                :command-id="WINDOWS_SSH_CLIENT_VERIFY_SPEC.id"
                :title="copy.rbWinSshSetupVerifyTitle"
                :note="copy.rbWinSshSetupVerifyNote"
                :command="WINDOWS_SSH_CLIENT_VERIFY_SPEC.command"
                :copy-label="copy.rbWinSshSetupCopyStep"
                :copied-label="copy.rbCopied"
                :view-label="copy.rbWinGuideViewCommand"
                :hide-label="copy.rbWinGuideHideCommand"
                :copied="isCopied(WINDOWS_SSH_CLIENT_VERIFY_SPEC.id)"
                :reset-signal="resetSignal"
                @copy="copyCommand(WINDOWS_SSH_CLIENT_VERIFY_SPEC.id, WINDOWS_SSH_CLIENT_VERIFY_SPEC.command)"
              />
            </div>
          </div>
        </details>

        <!-- FAQ (collapsed by default) -->
        <details
          class="win-guide-faq"
          data-accordion="faq"
          :open="faqExpanded"
          @toggle="faqExpanded = ($event.target as HTMLDetailsElement).open"
        >
          <summary class="win-guide-faq-summary">
            <strong>{{ copy.rbWinGuideFaqTitle }}</strong>
            <svg class="win-guide-chevron" viewBox="0 0 24 24" aria-hidden="true">
              <path d="m6 9 6 6 6-6" />
            </svg>
          </summary>
          <ul class="win-guide-faq-list">
            <li
              v-for="item in faqItems"
              :key="item.id"
              class="win-guide-faq-item"
              :class="{ 'is-warning': item.warning }"
            >
              <strong>{{ item.title }}</strong>
              <p>{{ item.body }}</p>
            </li>
          </ul>
        </details>
      </div>

      <footer class="win-guide-footer">
        <button class="primary-action win-conn-help-done" type="button" @click="close">
          {{ copy.rbWinGuideReturn }}
        </button>
      </footer>
    </div>
  </dialog>
</template>

<style scoped>
.remote-win-conn-help-dialog {
  position: fixed;
  inset: auto 16px 16px auto;
  margin: 0;
  z-index: 40;
  width: min(560px, calc(100vw - 32px));
  max-height: min(86dvh, 720px);
  overflow: hidden;
  user-select: text;
  box-shadow: 0 18px 42px color-mix(in srgb, #000 22%, transparent);
}

.remote-win-conn-help-dialog.is-docked {
  inset: 16px 16px 16px auto;
  width: min(460px, calc(100vw - 32px));
  max-height: calc(100dvh - 32px);
}

.remote-win-conn-help-dialog[open] {
  display: flex;
  flex-direction: column;
}

.win-guide-header {
  cursor: grab;
}

.win-guide-header:active {
  cursor: grabbing;
}

.win-guide-header-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex: none;
}

.win-conn-help-dock-btn {
  padding: 4px 8px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: transparent;
  color: var(--muted);
  font-size: 11px;
  cursor: pointer;
}

.win-conn-help-dock-btn:hover {
  background: color-mix(in srgb, var(--line) 52%, transparent);
  color: var(--ink);
}

.win-guide-import-textarea {
  width: 100%;
  box-sizing: border-box;
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--bg);
  color: var(--ink);
  font-family: "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  font-size: 11px;
  resize: vertical;
}

.win-guide-import-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  align-items: center;
}

.win-guide-hidden-file {
  display: none;
}

.win-guide-import-error {
  margin: 0;
  color: var(--danger, #c62828);
  font-size: 12px;
}

.win-guide-import-results {
  display: grid;
  gap: 8px;
}

.win-guide-unverified-note {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
}

.win-guide-report-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  font-size: 11px;
  color: var(--muted);
}

.win-guide-candidate-list {
  display: grid;
  gap: 6px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.win-guide-candidate-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--bg);
}

.win-guide-candidate-info {
  display: grid;
  gap: 2px;
  min-width: 0;
}

.win-guide-candidate-info code {
  font-size: 12px;
  overflow-wrap: anywhere;
}

.win-guide-candidate-meta {
  font-size: 11px;
  color: var(--muted);
}

.probe-ok {
  color: var(--ok, #1b7f46);
}

.probe-fail {
  color: var(--danger, #c62828);
}

.win-guide-offline-fields {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: 8px;
}

.win-guide-offline-fields label {
  display: grid;
  gap: 4px;
  font-size: 11px;
  color: var(--muted);
}

.win-guide-offline-fields input,
.win-guide-offline-fields select,
.win-guide-profile-field select {
  width: 100%;
  box-sizing: border-box;
  padding: 6px 8px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: var(--bg);
  color: var(--ink);
  font-size: 12px;
}

@media (max-width: 640px) {
  .remote-win-conn-help-dialog,
  .remote-win-conn-help-dialog.is-docked {
    inset: auto 12px 12px 12px;
    width: auto;
    max-width: calc(100vw - 24px);
    transform: none !important;
  }
}

.win-guide-shell {
  display: flex;
  min-height: 0;
  max-height: inherit;
  flex: 1 1 auto;
  flex-direction: column;
}

.win-guide-header {
  display: flex;
  flex: none;
  align-items: flex-start;
  justify-content: space-between;
  gap: 14px;
  padding: 22px 22px 14px 25px;
  border-bottom: 1px solid var(--line);
}

.win-guide-title-group {
  display: grid;
  min-width: 0;
  gap: 4px;
}

.win-guide-header h2:focus {
  outline: none;
}

.win-guide-intro {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-conn-help-close-icon {
  display: grid;
  width: 30px;
  height: 30px;
  flex: none;
  margin: -2px -4px 0 0;
  padding: 0;
  place-items: center;
  border-radius: 8px;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
  transition: background-color 0.15s ease, color 0.15s ease;
}

.win-conn-help-close-icon:hover {
  background: color-mix(in srgb, var(--line) 52%, transparent);
  color: var(--ink);
}

.win-conn-help-close-icon svg {
  width: 16px;
  height: 16px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.8;
  stroke-linecap: round;
}

.win-guide-body {
  display: flex;
  min-width: 0;
  min-height: 0;
  flex: 1 1 auto;
  flex-direction: column;
  gap: 10px;
  padding: 16px 25px 18px;
  overflow-x: hidden;
  overflow-y: auto;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.win-guide-body > * {
  flex: none;
  min-width: 0;
}

.win-guide-step {
  padding: 14px 16px;
  border: 1px solid var(--line);
  border-radius: 12px;
  background: var(--surface);
}

.win-guide-step[data-step="1"] {
  display: grid;
  gap: 10px;
}

.win-guide-step-head {
  display: grid;
  grid-template-columns: 26px minmax(0, 1fr) auto;
  align-items: center;
  gap: 10px;
}

.win-guide-step-num {
  color: var(--accent-strong);
  font-family: "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  font-size: 12px;
  font-weight: 700;
  font-variant-numeric: tabular-nums;
}

.win-guide-step-copy {
  display: grid;
  min-width: 0;
  gap: 2px;
}

.win-guide-step-copy h3,
.win-guide-step-copy strong {
  margin: 0;
  color: var(--ink);
  font-size: 13px;
  font-weight: 650;
  line-height: 1.35;
}

.win-guide-step-meta {
  color: var(--muted);
  font-size: 11px;
  line-height: 1.45;
  overflow-wrap: anywhere;
}

.win-guide-step-primary-actions {
  display: flex;
  flex: none;
  align-items: center;
}

.win-conn-help-copy {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  min-height: 32px;
  padding: 6px 12px;
}

.win-conn-help-copy svg {
  width: 13px;
  height: 13px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.9;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-conn-help-copy.is-copied,
.win-conn-help-copy.is-copied:hover {
  border-color: color-mix(in srgb, var(--success) 40%, var(--line));
  background: var(--success-soft);
  color: var(--success);
}

.win-guide-step-hint {
  margin: 0;
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}

.win-guide-step1-footer {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 12px;
  padding-top: 8px;
  border-top: 1px solid var(--line);
}

.win-guide-examples {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.win-guide-examples > span {
  color: var(--muted);
  font-size: 11px;
  font-weight: 600;
}

.win-guide-examples code {
  max-width: 100%;
  padding: 2px 7px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--surface-strong);
  color: var(--ink);
  font: 11px/1.4 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  overflow-wrap: anywhere;
}

.win-guide-inline-toggle {
  display: inline-flex;
  min-height: 28px;
  padding: 4px 7px;
  align-items: center;
  gap: 3px;
  border: 0;
  border-radius: 7px;
  background: transparent;
  color: var(--accent-strong);
  cursor: pointer;
  font-size: 11px;
  font-weight: 650;
  transition: background-color 0.15s ease, color 0.15s ease;
}

.win-guide-inline-toggle:hover {
  background: var(--accent-soft);
}

.win-guide-inline-toggle:focus-visible {
  outline: 2px solid var(--focus-ring);
  outline-offset: 2px;
}

.win-guide-inline-toggle .win-guide-chevron {
  stroke: currentColor;
}

.win-guide-code {
  max-width: 100%;
  margin: 0;
  padding: 10px 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--canvas);
  color: var(--ink);
  font: 11px/1.6 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  word-break: break-word;
  user-select: text;
}

.win-guide-disclosure {
  padding: 0;
  overflow: hidden;
}

.win-guide-disclosure-summary {
  display: grid;
  grid-template-columns: 26px minmax(0, 1fr) auto;
  align-items: center;
  gap: 10px;
  padding: 13px 16px;
  cursor: pointer;
  list-style: none;
  transition: background-color 0.15s ease;
}

.win-guide-disclosure-summary::-webkit-details-marker,
.win-guide-sub-summary::-webkit-details-marker,
.win-guide-faq-summary::-webkit-details-marker {
  display: none;
}

.win-guide-disclosure-summary:hover,
.win-guide-sub-summary:hover,
.win-guide-faq-summary:hover {
  background: color-mix(in srgb, var(--accent-soft) 45%, var(--surface));
}

.win-guide-disclosure-summary:focus-visible,
.win-guide-sub-summary:focus-visible,
.win-guide-faq-summary:focus-visible {
  outline: 2px solid var(--focus-ring);
  outline-offset: -2px;
}

.win-guide-chevron {
  width: 15px;
  height: 15px;
  flex: none;
  fill: none;
  stroke: var(--muted);
  stroke-width: 1.8;
  stroke-linecap: round;
  stroke-linejoin: round;
  transition: transform 0.15s ease;
}

.win-guide-chevron.open,
.win-guide-disclosure[open] > .win-guide-disclosure-summary .win-guide-chevron,
.win-guide-sub-disclosure[open] > .win-guide-sub-summary .win-guide-chevron,
.win-guide-faq[open] > .win-guide-faq-summary .win-guide-chevron {
  transform: rotate(180deg);
}

.win-guide-disclosure[open] > .win-guide-disclosure-summary {
  border-bottom: 1px solid var(--line);
}

.win-guide-disclosure-body {
  display: grid;
  gap: 12px;
  padding: 14px 16px;
  background: var(--surface-strong);
}

.win-guide-caution {
  margin: 0;
  padding: 8px 11px;
  border-left: 2px solid var(--warning);
  border-radius: 0 8px 8px 0;
  background: color-mix(in srgb, var(--warning-soft) 55%, transparent);
  color: var(--ink);
  font-size: 11.5px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}

.win-guide-cmd-list {
  display: grid;
  min-width: 0;
}

.win-guide-scoped-fw {
  display: grid;
  gap: 10px;
  padding: 12px 14px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
}

.win-guide-scoped-fw-head {
  display: grid;
  gap: 4px;
}

.win-guide-scoped-fw-head h4 {
  margin: 0;
  color: var(--ink);
  font-size: 12px;
  font-weight: 650;
}

.win-guide-scoped-fw-head p,
.win-guide-scoped-empty {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-guide-scoped-fw-fields {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 96px;
  gap: 8px;
}

.win-guide-scoped-fw-fields label {
  display: grid;
  gap: 4px;
  min-width: 0;
}

.win-guide-scoped-fw-fields label > span {
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 600;
}

.win-guide-scoped-fw-fields input {
  width: 100%;
  height: 34px;
  padding: 6px 10px;
  border: 1px solid var(--control-border);
  border-radius: 8px;
  background: var(--surface-strong);
  color: var(--ink);
  font: 11px/1.4 "Cascadia Mono", Consolas, monospace;
}

.win-guide-sub-disclosure {
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  overflow: hidden;
}

.win-guide-sub-summary {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 10px 12px;
  cursor: pointer;
  list-style: none;
}

.win-guide-sub-summary > div {
  display: grid;
  min-width: 0;
  gap: 2px;
}

.win-guide-sub-summary strong {
  color: var(--ink);
  font-size: 11.5px;
  font-weight: 620;
}

.win-guide-sub-summary span {
  color: var(--muted);
  font-size: 11px;
  overflow-wrap: anywhere;
}

.win-guide-sub-body {
  padding: 10px 12px 12px;
  border-top: 1px solid var(--line);
  background: var(--surface-strong);
}

.win-guide-faq {
  border-top: 1px solid var(--line);
  padding-top: 4px;
}

.win-guide-faq-summary {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 9px 4px;
  border-radius: 8px;
  cursor: pointer;
  list-style: none;
}

.win-guide-faq-summary strong {
  color: var(--muted);
  font-size: 12px;
  font-weight: 650;
}

.win-guide-faq-list {
  display: grid;
  gap: 10px;
  margin: 6px 0 0;
  padding: 0;
  list-style: none;
}

.win-guide-faq-item {
  display: grid;
  gap: 2px;
}

.win-guide-faq-item strong {
  color: var(--ink);
  font-size: 11.5px;
  font-weight: 620;
}

.win-guide-faq-item p {
  margin: 0;
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}

.win-guide-faq-item.is-warning {
  padding: 8px 11px;
  border-left: 2px solid var(--warning);
  border-radius: 0 8px 8px 0;
  background: color-mix(in srgb, var(--warning-soft) 55%, transparent);
}

.win-guide-faq-item.is-warning strong {
  color: var(--warning);
}

.win-guide-faq-item.is-warning p {
  color: var(--ink);
}

.win-guide-footer {
  display: flex;
  flex: none;
  align-items: center;
  justify-content: flex-end;
  gap: 9px;
  padding: 13px 25px 18px;
  border-top: 1px solid var(--line);
}

@media (max-width: 540px) {
  .remote-win-conn-help-dialog {
    width: calc(100vw - 16px);
    max-height: calc(100dvh - 16px);
    border-radius: 14px;
  }

  .win-guide-header {
    padding: 16px 14px 12px 16px;
  }

  .win-guide-body {
    padding: 14px 16px;
  }

  .win-guide-step-head {
    grid-template-columns: 24px minmax(0, 1fr);
  }

  .win-guide-step-primary-actions {
    grid-column: 1 / -1;
    justify-content: flex-end;
  }

  .win-guide-scoped-fw-fields {
    grid-template-columns: minmax(0, 1fr);
  }

  .win-guide-footer {
    padding: 12px 16px 15px;
  }

  .win-conn-help-done {
    width: 100%;
  }
}

@media (prefers-reduced-motion: reduce) {
  .win-conn-help-close-icon,
  .win-guide-disclosure-summary,
  .win-guide-chevron {
    transition: none;
  }
}
</style>
