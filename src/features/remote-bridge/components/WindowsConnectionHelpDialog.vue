<script setup lang="ts">
import { computed, nextTick, ref } from "vue";
import type { RemoteBridgeCopy } from "../../../shared/i18n/remote-bridge";
import { useNotification } from "../../../shared/state/notifications";
import { useCommandCopy } from "../composables/useCommandCopy";
import {
  WINDOWS_CONNECTION_QUERY_COMMAND,
  WINDOWS_SSH_ADDRESS_EXAMPLES,
} from "../windows-connection-help";
import {
  WINDOWS_SSH_ADMIN_SETUP_SPECS,
  WINDOWS_SSH_CLIENT_VERIFY_SPEC,
  type WindowsCommandMode,
  type WindowsCommandPrivilege,
  type WindowsSetupCommandSpec,
} from "../windows-ssh-setup";
import WindowsCommandCard from "./WindowsCommandCard.vue";

const props = defineProps<{ copy: RemoteBridgeCopy }>();

const dialog = ref<HTMLDialogElement>();
const body = ref<HTMLElement>();
const heading = ref<HTMLElement>();
const adminSetupExpanded = ref(false);
const clientVerifyExpanded = ref(false);
let previousFocus: HTMLElement | null = null;

const { copy: copyCommand, isCopied, copyFailed, reset: resetCopy } = useCommandCopy();

useNotification(
  () => (copyFailed.value ? props.copy.rbWinConnHelpCopyError : ""),
  "error",
  "remote-win-conn-help",
);

function privilegeLabel(privilege: WindowsCommandPrivilege): string {
  return ({
    user: props.copy.rbWinSshSetupBadgeUser,
    admin: props.copy.rbWinSshSetupBadgeAdmin,
    client: props.copy.rbWinSshSetupBadgeClient,
  })[privilege];
}

function modeLabel(mode: WindowsCommandMode): string {
  return ({
    readonly: props.copy.rbWinSshSetupBadgeReadonly,
    change: props.copy.rbWinSshSetupBadgeChange,
    optional: props.copy.rbWinSshSetupBadgeOptional,
  })[mode];
}

const adminCards = computed(() => WINDOWS_SSH_ADMIN_SETUP_SPECS.map((spec: WindowsSetupCommandSpec) => {
  const labels: Record<WindowsSetupCommandSpec["id"], { title: string; note: string }> = {
    checkCapability: { title: props.copy.rbWinSshSetupCapTitle, note: props.copy.rbWinSshSetupCapNote },
    installServer: { title: props.copy.rbWinSshSetupInstallTitle, note: props.copy.rbWinSshSetupInstallNote },
    startService: { title: props.copy.rbWinSshSetupStartTitle, note: props.copy.rbWinSshSetupStartNote },
    enableAutoStart: { title: props.copy.rbWinSshSetupAutostartTitle, note: props.copy.rbWinSshSetupAutostartNote },
    checkFirewall: { title: props.copy.rbWinSshSetupFirewallTitle, note: props.copy.rbWinSshSetupFirewallNote },
    manualVerify: { title: props.copy.rbWinSshSetupVerifyTitle, note: props.copy.rbWinSshSetupVerifyNote },
  };
  return {
    ...spec,
    title: labels[spec.id].title,
    note: labels[spec.id].note,
  };
}));

function splitLead(text: string, stripStepPrefix = false): { lead: string; detail: string } {
  const cleaned = stripStepPrefix ? text.replace(/^\d+\.\s*/, "") : text;
  const fullColon = cleaned.indexOf("：");
  const asciiColon = cleaned.indexOf(": ");
  const splitAt = fullColon !== -1 && (asciiColon === -1 || fullColon < asciiColon)
    ? fullColon + 1
    : asciiColon !== -1
      ? asciiColon + 1
      : -1;
  if (splitAt > 0 && splitAt < 68) {
    return {
      lead: cleaned.slice(0, splitAt),
      detail: cleaned.slice(splitAt),
    };
  }
  return { lead: "", detail: cleaned };
}

function open() {
  previousFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  resetCopy();
  adminSetupExpanded.value = false;
  clientVerifyExpanded.value = false;
  if (!dialog.value?.open) {
    dialog.value?.showModal();
  }
  void nextTick(() => {
    if (body.value) body.value.scrollTop = 0;
    heading.value?.focus({ preventScroll: true });
  });
}

function close() {
  resetCopy();
  if (dialog.value?.open) {
    dialog.value.close();
  }
  previousFocus?.focus({ preventScroll: true });
}

function onBackdropClick(event: MouseEvent) {
  if (event.target === dialog.value) {
    close();
  }
}

defineExpose({ open, close });
</script>

<template>
  <dialog
    ref="dialog"
    class="confirmation-dialog remote-win-conn-help-dialog"
    aria-labelledby="remote-win-conn-help-title"
    aria-describedby="remote-win-conn-help-intro"
    @cancel.prevent="close"
    @keydown.esc.stop.prevent="close"
    @click="onBackdropClick"
  >
    <header class="win-conn-help-header">
      <div class="win-conn-help-header-main">
        <span class="win-conn-help-badge" aria-hidden="true">
          <svg viewBox="0 0 24 24">
            <rect x="3" y="4" width="18" height="16" rx="3" />
            <path d="m7 9 3 3-3 3M12 15h5" />
          </svg>
        </span>
        <div class="win-conn-help-title-group">
          <h2 id="remote-win-conn-help-title" ref="heading" tabindex="-1">{{ copy.rbWinConnHelpTitle }}</h2>
          <p id="remote-win-conn-help-intro" class="win-conn-help-intro">{{ copy.rbWinConnHelpIntro }}</p>
        </div>
      </div>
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
    </header>

    <div ref="body" class="win-conn-help-body">
      <section class="win-conn-help-callout" :aria-label="copy.rbWinConnHelpWhereTitle">
        <span class="win-conn-help-callout-icon" aria-hidden="true">
          <svg viewBox="0 0 24 24">
            <circle cx="12" cy="12" r="9" />
            <path d="M12 10v6M12 7h.01" />
          </svg>
        </span>
        <div class="win-conn-help-callout-copy">
          <h3>{{ copy.rbWinConnHelpWhereTitle }}</h3>
          <p>{{ copy.rbWinConnHelpWhereBody }}</p>
        </div>
      </section>

      <WindowsCommandCard
        command-id="queryConnection"
        :title="copy.rbWinConnHelpCommandTitle"
        :command="WINDOWS_CONNECTION_QUERY_COMMAND"
        privilege="user"
        :privilege-label="privilegeLabel('user')"
        mode="readonly"
        :mode-label="modeLabel('readonly')"
        :copy-label="copy.rbWinConnHelpCopyCommand"
        :copied-label="copy.rbCopied"
        :copied="isCopied('queryConnection')"
        primary
        @copy="copyCommand('queryConnection', WINDOWS_CONNECTION_QUERY_COMMAND)"
      />

      <section class="win-conn-help-section" :aria-label="copy.rbWinConnHelpReadTitle">
        <h3 class="win-conn-help-section-title">{{ copy.rbWinConnHelpReadTitle }}</h3>
        <ol class="win-conn-help-steps">
          <li
            v-for="(stepText, idx) in [copy.rbWinConnHelpStepUser, copy.rbWinConnHelpStepIp, copy.rbWinConnHelpStepSshd, copy.rbWinConnHelpStepFill]"
            :key="idx"
            class="win-conn-help-step"
          >
            <span class="win-conn-help-step-num" aria-hidden="true">{{ idx + 1 }}</span>
            <p class="win-conn-help-step-text">
              <strong v-if="splitLead(stepText, true).lead">{{ splitLead(stepText, true).lead }}</strong>
              <span>{{ splitLead(stepText, true).detail }}</span>
            </p>
          </li>
        </ol>
        <div class="win-conn-help-examples">
          <span class="win-conn-help-examples-label">{{ copy.rbWinConnHelpExamplesLabel }}</span>
          <div class="win-conn-help-example-chips">
            <code>{{ WINDOWS_SSH_ADDRESS_EXAMPLES.localAccount }}</code>
            <code>{{ WINDOWS_SSH_ADDRESS_EXAMPLES.domainAccount }}</code>
          </div>
        </div>
      </section>

      <details
        class="win-conn-help-accordion"
        data-accordion="admin-setup"
        :open="adminSetupExpanded"
        @toggle="adminSetupExpanded = ($event.target as HTMLDetailsElement).open"
      >
        <summary class="win-conn-help-accordion-summary">
          <div class="win-conn-help-accordion-copy">
            <strong>{{ copy.rbWinSshSetupAdminAccordionTitle }}</strong>
            <span>{{ copy.rbWinSshSetupAdminAccordionHint }}</span>
          </div>
          <svg class="win-conn-help-chevron" viewBox="0 0 24 24" aria-hidden="true">
            <path d="m6 9 6 6 6-6" />
          </svg>
        </summary>
        <div class="win-conn-help-accordion-body">
          <p class="win-conn-help-admin-warning">{{ copy.rbWinSshSetupAdminIdentityNote }}</p>
          <WindowsCommandCard
            v-for="card in adminCards"
            :key="card.id"
            :command-id="card.id"
            :title="card.title"
            :command="card.command"
            :note="card.note"
            :privilege="card.privilege"
            :privilege-label="privilegeLabel(card.privilege)"
            :mode="card.mode"
            :mode-label="modeLabel(card.mode)"
            :copy-label="copy.rbWinSshSetupCopyStep"
            :copied-label="copy.rbCopied"
            :copied="isCopied(card.id)"
            @copy="copyCommand(card.id, card.command)"
          />
        </div>
      </details>

      <details
        class="win-conn-help-accordion"
        data-accordion="client-verify"
        :open="clientVerifyExpanded"
        @toggle="clientVerifyExpanded = ($event.target as HTMLDetailsElement).open"
      >
        <summary class="win-conn-help-accordion-summary">
          <div class="win-conn-help-accordion-copy">
            <strong>{{ copy.rbWinSshSetupClientAccordionTitle }}</strong>
            <span>{{ copy.rbWinSshSetupClientAccordionHint }}</span>
          </div>
          <svg class="win-conn-help-chevron" viewBox="0 0 24 24" aria-hidden="true">
            <path d="m6 9 6 6 6-6" />
          </svg>
        </summary>
        <div class="win-conn-help-accordion-body">
          <WindowsCommandCard
            :command-id="WINDOWS_SSH_CLIENT_VERIFY_SPEC.id"
            :title="copy.rbWinSshSetupVerifyTitle"
            :command="WINDOWS_SSH_CLIENT_VERIFY_SPEC.command"
            :note="copy.rbWinSshSetupVerifyNote"
            :privilege="WINDOWS_SSH_CLIENT_VERIFY_SPEC.privilege"
            :privilege-label="privilegeLabel(WINDOWS_SSH_CLIENT_VERIFY_SPEC.privilege)"
            :mode="WINDOWS_SSH_CLIENT_VERIFY_SPEC.mode"
            :mode-label="modeLabel(WINDOWS_SSH_CLIENT_VERIFY_SPEC.mode)"
            :copy-label="copy.rbWinSshSetupCopyStep"
            :copied-label="copy.rbCopied"
            :copied="isCopied(WINDOWS_SSH_CLIENT_VERIFY_SPEC.id)"
            @copy="copyCommand(WINDOWS_SSH_CLIENT_VERIFY_SPEC.id, WINDOWS_SSH_CLIENT_VERIFY_SPEC.command)"
          />
        </div>
      </details>

      <section class="win-conn-help-section" :aria-label="copy.rbWinConnHelpAuthTitle">
        <h3 class="win-conn-help-section-title">{{ copy.rbWinConnHelpAuthTitle }}</h3>
        <ul class="win-conn-help-auth-list">
          <li
            v-for="item in [
              { text: copy.rbWinConnHelpAuthPassword, tone: 'neutral' },
              { text: copy.rbWinConnHelpAuthPin, tone: 'warning' },
              { text: copy.rbWinConnHelpAuthKey, tone: 'recommended' },
              { text: copy.rbWinConnHelpAuthMsa, tone: 'neutral' },
              { text: copy.rbWinConnHelpAuthDomain, tone: 'neutral' },
              { text: copy.rbWinConnHelpAuthPasswordless, tone: 'neutral' },
            ]"
            :key="item.text"
            class="win-conn-help-auth-item"
            :class="`is-${item.tone}`"
          >
            <span class="win-conn-help-auth-dot" aria-hidden="true">
              <svg v-if="item.tone === 'warning'" viewBox="0 0 24 24">
                <path d="M12 4 3 19h18L12 4Z" />
                <path d="M12 10v4M12 16.5h.01" />
              </svg>
              <svg v-else-if="item.tone === 'recommended'" viewBox="0 0 24 24">
                <circle cx="12" cy="12" r="9" />
                <path d="m8.5 12.5 2.4 2.4 4.8-5.2" />
              </svg>
              <svg v-else viewBox="0 0 24 24">
                <circle cx="12" cy="12" r="3.5" />
              </svg>
            </span>
            <p class="win-conn-help-auth-text">
              <strong v-if="splitLead(item.text).lead">{{ splitLead(item.text).lead }}</strong>
              <span>{{ splitLead(item.text).detail }}</span>
            </p>
          </li>
        </ul>
      </section>
    </div>

    <footer class="win-conn-help-footer">
      <button class="win-conn-help-done" type="button" @click="close">{{ copy.rbClose }}</button>
    </footer>
  </dialog>
</template>

<style scoped>
.remote-win-conn-help-dialog {
  --g-blue: #1a73e8;
  --g-blue-hover: #1765cc;
  --g-blue-surface: #e8f0fe;
  --g-blue-border: #d2e3fc;
  --g-green: #137333;
  --g-green-surface: #e6f4ea;
  --g-green-border: #ceead6;
  --g-warn: #b06000;
  --g-warn-surface: #fef7e0;
  --g-warn-border: #feefc3;
  --g-card-bg: #f8f9fa;
  --g-code-bg: #f1f3f4;
  --g-hover: rgba(60, 64, 67, 0.08);
  width: min(680px, calc(100vw - 28px));
  max-width: 680px;
  max-height: min(86dvh, 760px);
  padding: 0;
  overflow: hidden;
  border: 1px solid color-mix(in srgb, var(--line) 85%, transparent);
  border-radius: 24px;
  background: var(--surface-strong);
  color: var(--ink);
  font-family: "Google Sans Text", "Segoe UI Variable", "Segoe UI", "PingFang SC", "Microsoft YaHei UI", system-ui, sans-serif;
  box-shadow: 0 12px 32px rgba(60, 64, 67, 0.18), 0 2px 6px rgba(60, 64, 67, 0.12);
  user-select: text;
}

.remote-win-conn-help-dialog[open] {
  display: flex;
  flex-direction: column;
}

:global(:root[data-theme="dark"] .remote-win-conn-help-dialog) {
  --g-blue: #8ab4f8;
  --g-blue-hover: #aecbfa;
  --g-blue-surface: rgba(138, 180, 248, 0.14);
  --g-blue-border: rgba(138, 180, 248, 0.28);
  --g-green: #81c995;
  --g-green-surface: rgba(129, 201, 149, 0.14);
  --g-green-border: rgba(129, 201, 149, 0.28);
  --g-warn: #fdd663;
  --g-warn-surface: rgba(253, 214, 99, 0.12);
  --g-warn-border: rgba(253, 214, 99, 0.28);
  --g-card-bg: color-mix(in srgb, var(--surface) 88%, #ffffff 3%);
  --g-code-bg: #1b1a18;
  --g-hover: rgba(232, 234, 237, 0.1);
  box-shadow: 0 18px 44px rgba(0, 0, 0, 0.45), 0 2px 8px rgba(0, 0, 0, 0.3);
}

.win-conn-help-header {
  display: flex;
  flex: none;
  align-items: flex-start;
  justify-content: space-between;
  gap: 14px;
  padding: 20px 20px 16px 24px;
  border-bottom: 1px solid var(--line);
  background: var(--surface-strong);
}

.win-conn-help-header-main {
  display: flex;
  min-width: 0;
  align-items: flex-start;
  gap: 14px;
}

.win-conn-help-badge {
  display: grid;
  width: 40px;
  height: 40px;
  flex: none;
  place-items: center;
  border-radius: 12px;
  background: var(--g-blue-surface);
  color: var(--g-blue);
}

.win-conn-help-badge svg {
  width: 20px;
  height: 20px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.9;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-conn-help-title-group {
  display: grid;
  min-width: 0;
  gap: 4px;
}

.win-conn-help-header h2 {
  margin: 0;
  font-family: inherit;
  font-size: 18px;
  font-weight: 600;
  line-height: 1.35;
  letter-spacing: -0.01em;
  color: var(--ink);
}

.win-conn-help-header h2:focus {
  outline: none;
}

.win-conn-help-intro {
  margin: 0;
  color: var(--muted);
  font-size: 12.5px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-conn-help-close-icon {
  display: grid;
  width: 36px;
  height: 36px;
  flex: none;
  margin: -2px -4px 0 0;
  padding: 0;
  place-items: center;
  border: 0;
  border-radius: 50%;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
  transition: background-color 0.15s ease, color 0.15s ease;
}

.win-conn-help-close-icon:hover {
  background: var(--g-hover);
  color: var(--ink);
}

.win-conn-help-close-icon:focus-visible {
  outline: 2px solid var(--g-blue);
  outline-offset: 2px;
}

.win-conn-help-close-icon svg {
  width: 18px;
  height: 18px;
  fill: none;
  stroke: currentColor;
  stroke-width: 2;
  stroke-linecap: round;
}

.win-conn-help-body {
  display: flex;
  min-width: 0;
  min-height: 0;
  flex: 1 1 auto;
  flex-direction: column;
  gap: 18px;
  padding: 20px 24px;
  overflow-x: hidden;
  overflow-y: auto;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.win-conn-help-body > * {
  flex: none;
  min-width: 0;
  max-width: 100%;
}

.win-conn-help-callout {
  display: flex;
  align-items: flex-start;
  gap: 12px;
  padding: 13px 16px;
  border: 1px solid var(--g-blue-border);
  border-left: 4px solid var(--g-blue);
  border-radius: 12px;
  background: var(--g-blue-surface);
}

.win-conn-help-callout-icon {
  display: grid;
  width: 20px;
  height: 20px;
  flex: none;
  margin-top: 1px;
  place-items: center;
  color: var(--g-blue);
}

.win-conn-help-callout-icon svg {
  width: 18px;
  height: 18px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.9;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-conn-help-callout-copy {
  min-width: 0;
}

.win-conn-help-callout-copy h3 {
  margin: 0;
  color: var(--ink);
  font-size: 13px;
  font-weight: 600;
  line-height: 1.4;
}

.win-conn-help-callout-copy p {
  margin: 4px 0 0;
  color: color-mix(in srgb, var(--ink) 80%, var(--muted));
  font-size: 12px;
  line-height: 1.6;
  overflow-wrap: anywhere;
}

.win-conn-help-accordion {
  overflow: hidden;
  border: 1px solid var(--line);
  border-radius: 14px;
  background: var(--g-card-bg);
}

.win-conn-help-accordion-summary {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 14px;
  background: var(--surface);
  cursor: pointer;
  list-style: none;
}

.win-conn-help-accordion-summary::-webkit-details-marker {
  display: none;
}

.win-conn-help-accordion-summary:hover {
  background: color-mix(in srgb, var(--surface) 88%, var(--g-blue-surface));
}

.win-conn-help-accordion-summary:focus-visible {
  outline: 2px solid var(--g-blue);
  outline-offset: -2px;
}

.win-conn-help-accordion-copy {
  display: grid;
  min-width: 0;
  gap: 3px;
}

.win-conn-help-accordion-copy strong {
  color: var(--ink);
  font-size: 13px;
  font-weight: 600;
  line-height: 1.4;
}

.win-conn-help-accordion-copy span {
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-conn-help-chevron {
  width: 18px;
  height: 18px;
  flex: none;
  fill: none;
  stroke: var(--muted);
  stroke-width: 2;
  stroke-linecap: round;
  stroke-linejoin: round;
  transition: transform 0.16s ease;
}

.win-conn-help-accordion[open] > .win-conn-help-accordion-summary {
  border-bottom: 1px solid var(--line);
}

.win-conn-help-accordion[open] > .win-conn-help-accordion-summary .win-conn-help-chevron {
  transform: rotate(180deg);
}

.win-conn-help-accordion-body {
  display: flex;
  flex-direction: column;
  min-width: 0;
  gap: 12px;
  padding: 12px 14px 14px;
}

.win-conn-help-admin-warning {
  margin: 0;
  padding: 10px 12px;
  border: 1px solid var(--g-warn-border);
  border-left: 3px solid var(--g-warn);
  border-radius: 10px;
  background: var(--g-warn-surface);
  color: color-mix(in srgb, var(--ink) 85%, var(--g-warn));
  font-size: 11.5px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}

.win-conn-help-section {
  display: flex;
  flex-direction: column;
  min-width: 0;
  gap: 10px;
}

.win-conn-help-section-title {
  margin: 0;
  color: var(--ink);
  font-size: 13.5px;
  font-weight: 600;
  line-height: 1.4;
}

.win-conn-help-steps {
  display: grid;
  gap: 10px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.win-conn-help-step {
  display: flex;
  align-items: flex-start;
  gap: 12px;
  padding: 10px 12px;
  border: 1px solid color-mix(in srgb, var(--line) 85%, transparent);
  border-radius: 12px;
  background: var(--g-card-bg);
}

.win-conn-help-step-num {
  display: grid;
  width: 22px;
  height: 22px;
  flex: none;
  margin-top: 1px;
  place-items: center;
  border-radius: 50%;
  background: var(--g-blue-surface);
  color: var(--g-blue);
  font-size: 11.5px;
  font-weight: 700;
  font-variant-numeric: tabular-nums;
}

.win-conn-help-step-text,
.win-conn-help-auth-text {
  min-width: 0;
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
  overflow-wrap: anywhere;
}

.win-conn-help-step-text strong,
.win-conn-help-auth-text strong {
  color: var(--ink);
  font-weight: 600;
}

.win-conn-help-examples {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px 10px;
  padding: 10px 12px;
  border-radius: 12px;
  background: var(--g-code-bg);
}

.win-conn-help-examples-label {
  color: var(--muted);
  font-size: 11.5px;
  font-weight: 500;
}

.win-conn-help-example-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  min-width: 0;
}

.win-conn-help-example-chips code {
  max-width: 100%;
  padding: 3px 9px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--surface-strong);
  color: var(--ink);
  font: 11.5px/1.45 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  overflow-wrap: anywhere;
}

.win-conn-help-auth-list {
  display: grid;
  gap: 8px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.win-conn-help-auth-item {
  display: flex;
  align-items: flex-start;
  gap: 10px;
  padding: 10px 12px;
  border: 1px solid color-mix(in srgb, var(--line) 85%, transparent);
  border-radius: 12px;
  background: var(--surface);
}

.win-conn-help-auth-item.is-warning {
  border-color: var(--g-warn-border);
  background: var(--g-warn-surface);
}

.win-conn-help-auth-item.is-warning .win-conn-help-auth-dot,
.win-conn-help-auth-item.is-warning .win-conn-help-auth-text strong {
  color: var(--g-warn);
}

.win-conn-help-auth-item.is-recommended {
  border-color: var(--g-green-border);
  background: var(--g-green-surface);
}

.win-conn-help-auth-item.is-recommended .win-conn-help-auth-dot,
.win-conn-help-auth-item.is-recommended .win-conn-help-auth-text strong {
  color: var(--g-green);
}

.win-conn-help-auth-dot {
  display: grid;
  width: 18px;
  height: 18px;
  flex: none;
  margin-top: 2px;
  place-items: center;
  color: var(--muted);
}

.win-conn-help-auth-dot svg {
  width: 16px;
  height: 16px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.9;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-conn-help-auth-item.is-neutral .win-conn-help-auth-dot svg {
  fill: currentColor;
  stroke: none;
}

.win-conn-help-footer {
  display: flex;
  flex: none;
  align-items: center;
  justify-content: flex-end;
  gap: 8px;
  padding: 12px 24px 16px;
  border-top: 1px solid var(--line);
  background: var(--surface-strong);
}

.win-conn-help-done {
  min-width: 84px;
  min-height: 36px;
  padding: 0 20px;
  border: 0;
  border-radius: 999px;
  background: var(--g-blue);
  color: #ffffff;
  font-family: inherit;
  font-size: 13px;
  font-weight: 500;
  line-height: 1;
  cursor: pointer;
  transition: background-color 0.15s ease, box-shadow 0.15s ease;
}

:global(:root[data-theme="dark"] .win-conn-help-done) {
  color: #131314;
}

.win-conn-help-done:hover {
  background: var(--g-blue-hover);
  box-shadow: 0 1px 3px rgba(26, 115, 232, 0.35);
}

.win-conn-help-done:focus-visible {
  outline: 2px solid var(--g-blue);
  outline-offset: 2px;
}

@media (max-width: 540px) {
  .remote-win-conn-help-dialog {
    width: calc(100vw - 16px);
    max-height: calc(100dvh - 16px);
    border-radius: 20px;
  }

  .win-conn-help-header {
    padding: 16px 14px 14px 16px;
    gap: 10px;
  }

  .win-conn-help-badge {
    width: 34px;
    height: 34px;
    border-radius: 10px;
  }

  .win-conn-help-header h2 {
    font-size: 16.5px;
  }

  .win-conn-help-body {
    gap: 14px;
    padding: 16px;
  }

  .win-conn-help-footer {
    padding: 12px 16px 14px;
  }

  .win-conn-help-done {
    width: 100%;
  }
}

@media (prefers-reduced-motion: reduce) {
  .win-conn-help-close-icon,
  .win-conn-help-chevron,
  .win-conn-help-done {
    transition: none;
  }
}
</style>
