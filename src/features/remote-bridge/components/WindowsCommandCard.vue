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
  <section class="win-cmd-card" :class="{ 'is-primary': primary }" :data-command-card="commandId" :aria-label="title">
    <div class="win-cmd-toolbar">
      <div class="win-cmd-heading-group">
        <h4>{{ title }}</h4>
        <div class="win-cmd-meta">
          <span :class="{ 'is-caution': privilege === 'admin' }">{{ privilegeLabel }}</span>
          <span class="win-cmd-meta-sep" aria-hidden="true">·</span>
          <span :class="{ 'is-caution': mode === 'change' }">{{ modeLabel }}</span>
        </div>
      </div>
      <button
        class="secondary-action win-cmd-copy"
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
  border-radius: 10px;
  background: var(--surface);
}

.win-cmd-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 12px;
  padding: 9px 12px;
  border-bottom: 1px solid var(--line);
  background: var(--surface);
}

.win-cmd-heading-group {
  display: grid;
  min-width: 0;
  flex: 1 1 220px;
  gap: 2px;
}

.win-cmd-heading-group h4 {
  margin: 0;
  color: var(--ink);
  font-size: 12px;
  font-weight: 650;
  line-height: 1.4;
  overflow-wrap: anywhere;
}

.win-cmd-meta {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 5px;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.4;
}

.win-cmd-meta-sep {
  color: var(--line-strong);
}

.win-cmd-meta .is-caution {
  color: var(--warning);
  font-weight: 560;
}

.win-cmd-copy {
  display: inline-flex;
  flex: none;
  align-items: center;
  gap: 6px;
  min-height: 28px;
  padding: 4px 10px;
  border-radius: 8px;
  font-size: 11px;
  font-weight: 600;
  line-height: 1.2;
}

.win-cmd-copy svg {
  width: 13px;
  height: 13px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.85;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.win-cmd-copy.is-copied,
.win-cmd-copy.is-copied:hover {
  border-color: color-mix(in srgb, var(--success) 38%, var(--line));
  background: var(--success-soft);
  color: var(--success);
}

.win-cmd-code {
  max-width: 100%;
  max-height: 148px;
  margin: 0;
  padding: 10px 12px;
  overflow: auto;
  background: var(--canvas);
  color: var(--ink);
  font: 11px/1.6 "Cascadia Mono", ui-monospace, SFMono-Regular, Consolas, monospace;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  word-break: break-word;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.win-cmd-card.is-primary .win-cmd-code {
  max-height: 82px;
}

.win-cmd-note {
  margin: 0;
  padding: 8px 12px 9px;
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
</style>
