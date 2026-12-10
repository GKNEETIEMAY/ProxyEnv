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
      <div class="win-conn-help-title-group">
        <h2 id="remote-win-conn-help-title" ref="heading" tabindex="-1">{{ copy.rbWinConnHelpTitle }}</h2>
        <p id="remote-win-conn-help-intro" class="win-conn-help-intro">{{ copy.rbWinConnHelpIntro }}</p>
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
      <section class="win-conn-help-section" :aria-label="copy.rbWinConnHelpWhereTitle">
        <h3 class="win-conn-help-section-title">{{ copy.rbWinConnHelpWhereTitle }}</h3>
        <p class="win-conn-help-lead">{{ copy.rbWinConnHelpWhereBody }}</p>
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

      <section class="win-conn-help-section win-conn-help-divider" :aria-label="copy.rbWinConnHelpReadTitle">
        <h3 class="win-conn-help-section-title">{{ copy.rbWinConnHelpReadTitle }}</h3>
        <ol class="win-conn-help-steps">
          <li
            v-for="(stepText, idx) in [copy.rbWinConnHelpStepUser, copy.rbWinConnHelpStepIp, copy.rbWinConnHelpStepSshd, copy.rbWinConnHelpStepFill]"
            :key="idx"
            class="win-conn-help-step"
          >
            <span class="win-conn-help-step-num" aria-hidden="true">{{ idx + 1 }}.</span>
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

      <section class="win-conn-help-section win-conn-help-divider" :aria-label="copy.rbWinConnHelpAuthTitle">
        <h3 class="win-conn-help-section-title">{{ copy.rbWinConnHelpAuthTitle }}</h3>
        <ul class="win-conn-help-auth-list">
          <li
            v-for="item in [
              { text: copy.rbWinConnHelpAuthPin, tone: 'warning' },
              { text: copy.rbWinConnHelpAuthPassword, tone: 'neutral' },
              { text: copy.rbWinConnHelpAuthKey, tone: 'recommended' },
              { text: copy.rbWinConnHelpAuthMsa, tone: 'neutral' },
              { text: copy.rbWinConnHelpAuthDomain, tone: 'neutral' },
              { text: copy.rbWinConnHelpAuthPasswordless, tone: 'neutral' },
            ]"
            :key="item.text"
            class="win-conn-help-auth-item"
            :class="`is-${item.tone}`"
          >
            <p class="win-conn-help-auth-text">
              <strong v-if="splitLead(item.text).lead">{{ splitLead(item.text).lead }}</strong>
              <span>{{ splitLead(item.text).detail }}</span>
            </p>
          </li>
        </ul>
      </section>

      <div class="win-conn-help-accordions win-conn-help-divider">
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
      </div>
    </div>

    <footer class="win-conn-help-footer">
      <button class="primary-action win-conn-help-done" type="button" @click="close">{{ copy.rbClose }}</button>
    </footer>
  </dialog>
</template>

<style scoped>
.remote-win-conn-help-dialog {
  width: min(620px, calc(100vw - 32px));
  max-width: 620px;
  max-height: min(86dvh, 740px);
  padding: 0;
  overflow: hidden;
  border: 1px solid var(--line);
  border-radius: 16px;
  background: var(--surface-strong);
  color: var(--ink);
  font-family: inherit;
  box-shadow: var(--shadow);
  user-select: text;
}

.remote-win-conn-help-dialog[open] {
  display: flex;
  flex-direction: column;
}

.win-conn-help-header {
  display: flex;
  flex: none;
  align-items: flex-start;
  justify-content: space-between;
  gap: 14px;
  padding: 20px 20px 15px 24px;
  border-bottom: 1px solid var(--line);
  background: var(--surface-strong);
}

.win-conn-help-title-group {
  display: grid;
  min-width: 0;
  gap: 4px;
}

.win-conn-help-header h2 {
  margin: 0;
  font-size: 19px;
  font-weight: 650;
  line-height: 1.3;
  letter-spacing: -0.025em;
  color: var(--ink);
}

.win-conn-help-header h2:focus {
  outline: none;
}

.win-conn-help-intro {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-conn-help-close-icon {
  display: grid;
  width: 32px;
  height: 32px;
  flex: none;
  margin: -2px -4px 0 0;
  padding: 0;
  place-items: center;
  border: 0;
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

.win-conn-help-close-icon:focus-visible {
  outline: 2px solid var(--focus-ring);
  outline-offset: 2px;
}

.win-conn-help-close-icon svg {
  width: 17px;
  height: 17px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.85;
  stroke-linecap: round;
}

.win-conn-help-body {
  display: flex;
  min-width: 0;
  min-height: 0;
  flex: 1 1 auto;
  flex-direction: column;
  gap: 16px;
  padding: 18px 24px 20px;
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

.win-conn-help-divider {
  padding-top: 16px;
  border-top: 1px solid var(--line);
}

.win-conn-help-section {
  display: flex;
  flex-direction: column;
  min-width: 0;
  gap: 9px;
}

.win-conn-help-section-title {
  margin: 0;
  color: var(--ink);
  font-size: 13px;
  font-weight: 650;
  line-height: 1.4;
}

.win-conn-help-lead {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
  overflow-wrap: anywhere;
}

.win-conn-help-steps {
  display: grid;
  gap: 8px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.win-conn-help-step {
  display: grid;
  grid-template-columns: 18px minmax(0, 1fr);
  align-items: baseline;
  gap: 6px;
}

.win-conn-help-step-num {
  color: var(--accent-strong);
  font-size: 12px;
  font-weight: 650;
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
  gap: 6px 10px;
  margin-top: 2px;
  padding: 8px 12px;
  border: 1px solid var(--line);
  border-radius: 9px;
  background: var(--surface);
}

.win-conn-help-examples-label {
  color: var(--muted);
  font-size: 11px;
  font-weight: 600;
}

.win-conn-help-example-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  min-width: 0;
}

.win-conn-help-example-chips code {
  max-width: 100%;
  padding: 2px 7px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--surface-strong);
  color: var(--ink);
  font: 11px/1.45 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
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
  min-width: 0;
}

.win-conn-help-auth-item.is-warning {
  padding: 8px 11px;
  border-left: 2px solid var(--warning);
  border-radius: 0 8px 8px 0;
  background: color-mix(in srgb, var(--warning-soft) 55%, transparent);
}

.win-conn-help-auth-item.is-warning .win-conn-help-auth-text {
  color: var(--ink);
}

.win-conn-help-auth-item.is-warning .win-conn-help-auth-text strong {
  color: var(--warning);
}

.win-conn-help-auth-item.is-recommended .win-conn-help-auth-text strong {
  color: var(--accent-strong);
}

.win-conn-help-accordions {
  display: grid;
  gap: 10px;
}

.win-conn-help-accordion {
  overflow: hidden;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
}

.win-conn-help-accordion-summary {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 11px 14px;
  background: var(--surface);
  cursor: pointer;
  list-style: none;
  transition: background-color 0.15s ease;
}

.win-conn-help-accordion-summary::-webkit-details-marker {
  display: none;
}

.win-conn-help-accordion-summary:hover {
  background: color-mix(in srgb, var(--accent-soft) 45%, var(--surface));
}

.win-conn-help-accordion-summary:focus-visible {
  outline: 2px solid var(--focus-ring);
  outline-offset: -2px;
}

.win-conn-help-accordion-copy {
  display: grid;
  min-width: 0;
  gap: 2px;
}

.win-conn-help-accordion-copy strong {
  color: var(--ink);
  font-size: 12.5px;
  font-weight: 650;
  line-height: 1.4;
}

.win-conn-help-accordion-copy span {
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-conn-help-chevron {
  width: 16px;
  height: 16px;
  flex: none;
  fill: none;
  stroke: var(--muted);
  stroke-width: 1.85;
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
  gap: 10px;
  padding: 12px 14px 14px;
  background: var(--surface-strong);
}

.win-conn-help-admin-warning {
  margin: 0;
  padding: 8px 11px;
  border-left: 2px solid var(--warning);
  border-radius: 0 8px 8px 0;
  background: color-mix(in srgb, var(--warning-soft) 60%, transparent);
  color: var(--ink);
  font-size: 11.5px;
  line-height: 1.55;
  overflow-wrap: anywhere;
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
}

@media (max-width: 540px) {
  .remote-win-conn-help-dialog {
    width: calc(100vw - 16px);
    max-height: calc(100dvh - 16px);
    border-radius: 14px;
  }

  .win-conn-help-header {
    padding: 16px 14px 13px 16px;
    gap: 10px;
  }

  .win-conn-help-header h2 {
    font-size: 17px;
  }

  .win-conn-help-body {
    gap: 14px;
    padding: 15px 16px 16px;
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
  .win-conn-help-accordion-summary,
  .win-conn-help-chevron {
    transition: none;
  }
}
</style>
