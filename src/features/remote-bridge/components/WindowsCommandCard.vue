<script setup lang="ts">
import { ref, watch } from "vue";

const props = withDefaults(defineProps<{
  commandId: string;
  title: string;
  command: string;
  note?: string;
  caution?: boolean;
  copyLabel: string;
  copiedLabel: string;
  viewLabel: string;
  hideLabel: string;
  copied: boolean;
  primary?: boolean;
  defaultExpanded?: boolean;
  resetSignal?: number;
}>(), {
  caution: false,
  primary: false,
  defaultExpanded: false,
  resetSignal: 0,
});

defineEmits<{ copy: [] }>();

const expanded = ref(props.defaultExpanded);
watch(() => props.resetSignal, () => {
  expanded.value = props.defaultExpanded;
});
</script>

<template>
  <div class="win-cmd-row" :class="{ 'is-expanded': expanded }" :data-command-card="commandId">
    <div class="win-cmd-line">
      <div class="win-cmd-info">
        <span class="win-cmd-title" :class="{ 'is-caution': caution }">{{ title }}</span>
        <p v-if="note" class="win-cmd-note">{{ note }}</p>
      </div>
      <div class="win-cmd-actions">
        <button
          class="text-action win-cmd-toggle"
          type="button"
          :aria-expanded="expanded"
          :aria-controls="`win-cmd-preview-${commandId}`"
          @click="expanded = !expanded"
        >
          <span>{{ expanded ? hideLabel : viewLabel }}</span>
          <svg class="win-cmd-chevron" :class="{ open: expanded }" viewBox="0 0 24 24" aria-hidden="true">
            <path d="m6 9 6 6 6-6" />
          </svg>
        </button>
        <button
          class="win-cmd-copy"
          :class="[primary ? 'primary-action win-conn-help-copy' : 'secondary-action', { 'is-copied': copied }]"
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
    </div>
    <pre v-if="expanded" :id="`win-cmd-preview-${commandId}`" class="win-cmd-code"><code>{{ command }}</code></pre>
  </div>
</template>

<style scoped>
.win-cmd-row {
  display: grid;
  min-width: 0;
  gap: 8px;
  padding: 10px 0;
  border-top: 1px solid var(--line);
}

.win-cmd-row:first-child {
  padding-top: 0;
  border-top: 0;
}

.win-cmd-line {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 12px;
  min-width: 0;
}

.win-cmd-info {
  display: grid;
  min-width: 0;
  flex: 1 1 200px;
  gap: 2px;
}

.win-cmd-title {
  color: var(--ink);
  font-size: 12px;
  font-weight: 620;
  line-height: 1.45;
  overflow-wrap: anywhere;
}

.win-cmd-title.is-caution {
  color: var(--warning);
}

.win-cmd-note {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.win-cmd-actions {
  display: flex;
  flex: none;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.win-cmd-toggle {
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

.win-cmd-toggle:hover {
  background: var(--accent-soft);
}

.win-cmd-toggle:focus-visible {
  outline: 2px solid var(--focus-ring);
  outline-offset: 2px;
}

.win-cmd-chevron {
  width: 14px;
  height: 14px;
  flex: none;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.8;
  stroke-linecap: round;
  stroke-linejoin: round;
  transition: transform 0.15s ease;
}

.win-cmd-chevron.open {
  transform: rotate(180deg);
}

.win-cmd-copy {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  min-height: 30px;
  padding: 5px 11px;
  font-size: 11px;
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
  border-color: color-mix(in srgb, var(--success) 40%, var(--line));
  background: var(--success-soft);
  color: var(--success);
}

.win-cmd-code {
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

@media (max-width: 520px) {
  .win-cmd-line {
    align-items: flex-start;
    flex-direction: column;
  }

  .win-cmd-info {
    flex: none;
    width: 100%;
  }

  .win-cmd-actions {
    width: 100%;
    justify-content: flex-end;
  }
}

@media (prefers-reduced-motion: reduce) {
  .win-cmd-chevron {
    transition: none;
  }
}
</style>
