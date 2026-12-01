<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref } from "vue";
import type { RemoteBridgeCopy } from "../../../shared/i18n/remote-bridge";
import { useNotification } from "../../../shared/state/notifications";
import { copyText } from "../../../shared/utils/clipboard";
import {
  WINDOWS_CONNECTION_QUERY_COMMAND,
  WINDOWS_SSH_ADDRESS_EXAMPLES,
} from "../windows-connection-help";

const props = defineProps<{ copy: RemoteBridgeCopy }>();

const dialog = ref<HTMLDialogElement>();
const heading = ref<HTMLElement>();
const copied = ref(false);
const copyFailed = ref(false);
let generation = 0;
let timer: ReturnType<typeof setTimeout> | undefined;
let previousFocus: HTMLElement | null = null;

useNotification(
  () => (copyFailed.value ? props.copy.rbWinConnHelpCopyError : ""),
  "error",
  "remote-win-conn-help",
);

function open() {
  generation++;
  previousFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  copied.value = false;
  copyFailed.value = false;
  clearTimeout(timer);
  if (!dialog.value?.open) {
    dialog.value?.showModal();
  }
  void nextTick(() => heading.value?.focus({ preventScroll: true }));
}

function close() {
  generation++;
  clearTimeout(timer);
  copied.value = false;
  copyFailed.value = false;
  if (dialog.value?.open) {
    dialog.value.close();
  }
  previousFocus?.focus({ preventScroll: true });
}

async function copyQueryCommand() {
  const revision = generation;
  copyFailed.value = false;
  try {
    await copyText(WINDOWS_CONNECTION_QUERY_COMMAND);
    if (revision !== generation) return;
    copied.value = true;
    clearTimeout(timer);
    timer = setTimeout(() => {
      copied.value = false;
    }, 2000);
  } catch {
    if (revision === generation) {
      copyFailed.value = true;
    }
  }
}

onBeforeUnmount(() => {
  generation++;
  clearTimeout(timer);
});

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
  >
    <header class="win-conn-help-header">
      <h2 id="remote-win-conn-help-title" ref="heading" tabindex="-1">{{ copy.rbWinConnHelpTitle }}</h2>
      <p id="remote-win-conn-help-intro" class="win-conn-help-intro">{{ copy.rbWinConnHelpIntro }}</p>
    </header>

    <section class="win-conn-help-notice" :aria-label="copy.rbWinConnHelpWhereTitle">
      <h3>{{ copy.rbWinConnHelpWhereTitle }}</h3>
      <p>{{ copy.rbWinConnHelpWhereBody }}</p>
    </section>

    <section class="win-conn-help-section" :aria-label="copy.rbWinConnHelpCommandTitle">
      <div class="win-conn-help-command-bar">
        <h3>{{ copy.rbWinConnHelpCommandTitle }}</h3>
        <button
          class="secondary-action win-conn-help-copy"
          :class="{ 'is-copied': copied }"
          type="button"
          @click="copyQueryCommand"
        >
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path v-if="copied" d="m5 12 4 4L19 6" />
            <template v-else>
              <rect x="8" y="8" width="12" height="13" rx="2" />
              <path d="M15 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h3" />
            </template>
          </svg>
          <span>{{ copied ? copy.rbCopied : copy.rbWinConnHelpCopyCommand }}</span>
        </button>
      </div>
      <pre class="win-conn-help-code"><code>{{ WINDOWS_CONNECTION_QUERY_COMMAND }}</code></pre>
    </section>

    <section class="win-conn-help-section" :aria-label="copy.rbWinConnHelpReadTitle">
      <h3>{{ copy.rbWinConnHelpReadTitle }}</h3>
      <ul class="win-conn-help-steps">
        <li>{{ copy.rbWinConnHelpStepUser }}</li>
        <li>{{ copy.rbWinConnHelpStepIp }}</li>
        <li>{{ copy.rbWinConnHelpStepSshd }}</li>
        <li>{{ copy.rbWinConnHelpStepFill }}</li>
      </ul>
      <div class="win-conn-help-examples">
        <span>{{ copy.rbWinConnHelpExamplesLabel }}</span>
        <div class="win-conn-help-example-chips">
          <code>{{ WINDOWS_SSH_ADDRESS_EXAMPLES.localAccount }}</code>
          <code>{{ WINDOWS_SSH_ADDRESS_EXAMPLES.domainAccount }}</code>
        </div>
      </div>
    </section>

    <section class="win-conn-help-section" :aria-label="copy.rbWinConnHelpAuthTitle">
      <h3>{{ copy.rbWinConnHelpAuthTitle }}</h3>
      <ul class="win-conn-help-auth-list">
        <li>{{ copy.rbWinConnHelpAuthPassword }}</li>
        <li class="is-warning">{{ copy.rbWinConnHelpAuthPin }}</li>
        <li>{{ copy.rbWinConnHelpAuthKey }}</li>
        <li>{{ copy.rbWinConnHelpAuthMsa }}</li>
        <li>{{ copy.rbWinConnHelpAuthDomain }}</li>
        <li>{{ copy.rbWinConnHelpAuthPasswordless }}</li>
      </ul>
    </section>

    <footer class="win-conn-help-footer">
      <button class="secondary-action" type="button" @click="close">{{ copy.rbClose }}</button>
    </footer>
  </dialog>
</template>

<style scoped>
.remote-win-conn-help-dialog {
  width: min(620px, calc(100vw - 24px));
  max-width: 620px;
  max-height: calc(100dvh - 28px);
  padding: 22px 24px;
  overflow-x: hidden;
  overflow-y: auto;
  color: var(--ink);
  user-select: text;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.win-conn-help-header {
  display: grid;
  gap: 6px;
}

.win-conn-help-header h2 {
  margin: 0;
  font-family: "Newsreader", "Noto Serif SC", serif;
  font-size: 19px;
  line-height: 1.35;
  letter-spacing: -0.02em;
}

.win-conn-help-header h2:focus {
  outline: none;
}

.win-conn-help-intro {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
}

.win-conn-help-notice {
  margin-top: 14px;
  padding: 10px 12px;
  border: 1px solid color-mix(in srgb, var(--accent) 24%, var(--line));
  border-radius: 10px;
  background: color-mix(in srgb, var(--accent-soft) 55%, var(--surface));
}

.win-conn-help-notice h3,
.win-conn-help-section h3 {
  margin: 0;
  color: var(--ink);
  font-size: 12.5px;
  font-weight: 680;
  line-height: 1.4;
}

.win-conn-help-notice p {
  margin: 5px 0 0;
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.6;
  overflow-wrap: anywhere;
}

.win-conn-help-section {
  margin-top: 14px;
  padding-top: 14px;
  border-top: 1px solid var(--line);
}

.win-conn-help-command-bar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 8px;
}

.win-conn-help-copy {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  min-height: 30px;
  padding: 5px 10px;
  font-size: 11px;
}

.win-conn-help-copy svg {
  width: 14px;
  height: 14px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.8;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-conn-help-copy.is-copied {
  color: var(--success);
  border-color: color-mix(in srgb, var(--success) 42%, var(--line-strong));
}

.win-conn-help-code {
  max-height: 168px;
  margin: 0;
  padding: 10px 12px;
  overflow: auto;
  border: 1px solid var(--line);
  border-radius: 9px;
  background: var(--surface-strong);
  color: var(--text);
  font: 11px/1.55 ui-monospace, SFMono-Regular, Consolas, monospace;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.win-conn-help-steps,
.win-conn-help-auth-list {
  display: grid;
  gap: 7px;
  margin: 8px 0 0;
  padding-left: 18px;
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.6;
}

.win-conn-help-steps li,
.win-conn-help-auth-list li {
  overflow-wrap: anywhere;
}

.win-conn-help-auth-list li.is-warning {
  color: var(--warning);
}

.win-conn-help-examples {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  margin-top: 10px;
  color: var(--muted);
  font-size: 11px;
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
  color: var(--text);
  font: 11px/1.45 ui-monospace, SFMono-Regular, Consolas, monospace;
  overflow-wrap: anywhere;
}

.win-conn-help-footer {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  margin-top: 16px;
  padding-top: 12px;
  border-top: 1px solid var(--line);
}

.win-conn-help-footer button {
  min-height: 34px;
  padding: 7px 14px;
  font-size: 12px;
}

@media (max-width: 540px) {
  .remote-win-conn-help-dialog {
    width: calc(100vw - 16px);
    padding: 16px;
  }

  .win-conn-help-command-bar {
    align-items: flex-start;
    flex-direction: column;
  }

  .win-conn-help-footer {
    justify-content: stretch;
  }

  .win-conn-help-footer button {
    width: 100%;
  }
}
</style>
