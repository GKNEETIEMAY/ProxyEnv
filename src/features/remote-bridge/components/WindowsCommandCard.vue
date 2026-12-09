<script setup lang="ts">
import type { WindowsCommandMode, WindowsCommandPrivilege } from "../windows-ssh-setup";

defineProps<{
  commandId: string;
  title: string;
  command: string;
  note?: string;
  privilege: WindowsCommandPrivilege;
  privilegeLabel: string;
  mode: WindowsCommandMode;
  modeLabel: string;
  copyLabel: string;
  copiedLabel: string;
  copied: boolean;
  primary?: boolean;
}>();

defineEmits<{ copy: [] }>();
</script>

<template>
  <section class="win-cmd-card" :data-command-card="commandId" :aria-label="title">
    <div class="win-cmd-toolbar">
      <div class="win-cmd-heading-group">
        <div class="win-cmd-heading">
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="m6 8 5 4-5 4M12 16h6" />
          </svg>
          <h4>{{ title }}</h4>
        </div>
        <div class="win-cmd-badges">
          <span class="win-cmd-pill" :class="`is-priv-${privilege}`">{{ privilegeLabel }}</span>
          <span class="win-cmd-pill" :class="`is-mode-${mode}`">{{ modeLabel }}</span>
        </div>
      </div>
      <button
        class="win-cmd-copy"
        :class="{ 'win-conn-help-copy': primary, 'is-copied': copied }"
        :data-command-id="commandId"
        type="button"
        @click="$emit('copy')"
      >
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <path v-if="copied" d="m5 12 4 4L19 6" />
          <template v-else>
            <rect x="8" y="8" width="12" height="13" rx="2" />
            <path d="M15 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h3" />
          </template>
        </svg>
        <span>{{ copied ? copiedLabel : copyLabel }}</span>
      </button>
    </div>
    <pre class="win-cmd-code"><code>{{ command }}</code></pre>
    <p v-if="note" class="win-cmd-note">{{ note }}</p>
  </section>
</template>

<style scoped>
.win-cmd-card {
  min-width: 0;
  max-width: 100%;
  overflow: hidden;
  border: 1px solid var(--line);
  border-radius: 14px;
  background: var(--g-card-bg);
}

.win-cmd-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 10px;
  padding: 10px 12px 10px 14px;
  border-bottom: 1px solid var(--line);
  background: var(--surface);
}

.win-cmd-heading-group {
  display: flex;
  min-width: 0;
  flex: 1 1 220px;
  flex-direction: column;
  gap: 5px;
}

.win-cmd-heading {
  display: inline-flex;
  min-width: 0;
  align-items: center;
  gap: 7px;
  color: var(--ink);
}

.win-cmd-heading svg {
  width: 15px;
  height: 15px;
  flex: none;
  fill: none;
  stroke: var(--g-blue);
  stroke-width: 2;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-cmd-heading h4 {
  margin: 0;
  font-size: 12.5px;
  font-weight: 600;
  line-height: 1.35;
  overflow-wrap: anywhere;
}

.win-cmd-badges {
  display: flex;
  flex-wrap: wrap;
  gap: 5px;
}

.win-cmd-pill {
  display: inline-flex;
  align-items: center;
  padding: 1px 8px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--surface-strong);
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 500;
  line-height: 1.5;
}

.win-cmd-pill.is-priv-admin {
  border-color: var(--g-warn-border);
  background: var(--g-warn-surface);
  color: var(--g-warn);
}

.win-cmd-pill.is-priv-user,
.win-cmd-pill.is-mode-readonly {
  border-color: var(--g-blue-border);
  background: var(--g-blue-surface);
  color: var(--g-blue);
}

.win-cmd-pill.is-mode-change {
  border-color: var(--g-warn-border);
  background: var(--g-warn-surface);
  color: var(--g-warn);
}

.win-cmd-copy {
  display: inline-flex;
  flex: none;
  align-items: center;
  gap: 6px;
  min-height: 30px;
  padding: 4px 13px;
  border: 1px solid var(--g-blue-border);
  border-radius: 999px;
  background: var(--g-blue-surface);
  color: var(--g-blue);
  font-family: inherit;
  font-size: 11.5px;
  font-weight: 500;
  line-height: 1.2;
  cursor: pointer;
  transition: background-color 0.15s ease, border-color 0.15s ease, color 0.15s ease;
}

.win-cmd-copy:hover {
  border-color: var(--g-blue);
  background: color-mix(in srgb, var(--g-blue-surface) 75%, var(--g-blue) 12%);
}

.win-cmd-copy:focus-visible {
  outline: 2px solid var(--g-blue);
  outline-offset: 2px;
}

.win-cmd-copy svg {
  width: 13.5px;
  height: 13.5px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 2;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-cmd-copy.is-copied,
.win-cmd-copy.is-copied:hover {
  border-color: var(--g-green-border);
  background: var(--g-green-surface);
  color: var(--g-green);
}

.win-cmd-code {
  max-width: 100%;
  max-height: 164px;
  margin: 0;
  padding: 11px 14px;
  overflow: auto;
  background: var(--g-code-bg);
  color: var(--ink);
  font: 11.5px/1.6 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  word-break: break-word;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.win-cmd-note {
  margin: 0;
  padding: 9px 14px 10px;
  border-top: 1px solid var(--line);
  background: var(--surface);
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.55;
  overflow-wrap: anywhere;
}

@media (max-width: 540px) {
  .win-cmd-toolbar {
    align-items: flex-start;
    flex-direction: column;
  }

  .win-cmd-heading-group {
    flex: none;
    width: 100%;
  }
}

@media (prefers-reduced-motion: reduce) {
  .win-cmd-copy {
    transition: none;
  }
}
</style>
