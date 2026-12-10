<script setup lang="ts">
import { computed } from "vue";
import type { RemoteBridgeCopy } from "../../../shared/i18n/remote-bridge";
import type { AiMigrationCandidate, AiMigrationState, PendingConfigRecovery } from "../state";

const props = defineProps<{
  copy: RemoteBridgeCopy;
  aiEnabled: boolean;
  state?: AiMigrationState;
  candidate?: AiMigrationCandidate | null;
  recoveries?: PendingConfigRecovery[];
  switching: boolean;
  disabled: boolean;
}>();

const emit = defineEmits<{
  migrate: [candidate: AiMigrationCandidate, allowInstanceSwitch: boolean];
}>();

const formattedCandidateHint = computed(() => {
  const c = props.candidate;
  if (!c) return "";
  const template = c.sameInstallIdentity
    ? props.copy.rbMigrateAiSameInstallHint
    : props.copy.rbMigrateAiDiffInstallHint;
  return template
    .replace("{port}", String(c.localPort))
    .replace("{version}", c.version ? ` (v${c.version})` : "");
});

const recoveryTools = computed(() => {
  if (!props.recoveries?.length) return "";
  const names = new Set(
    props.recoveries.map((item) => (item.tool === "codex" ? "Codex" : "Claude Code")),
  );
  return [...names].join(", ");
});
</script>

<template>
  <p v-if="switching || state === 'switching'" class="notice notice-warning remote-ai-migration-banner" role="status">
    {{ copy.rbMigrateAiSwitching }}
  </p>
  <p v-else-if="state === 'cleanupIncomplete'" class="notice notice-warning remote-ai-migration-banner" role="alert">
    {{ copy.rbMigrateAiCleanupIncomplete }}
  </p>
  <div v-else-if="candidate" class="notice notice-warning remote-migration-banner remote-ai-migration-banner" role="status">
    <p>
      <strong>{{ copy.rbMigrateAiTitle }}</strong>
      {{ formattedCandidateHint }}
    </p>
    <p v-if="!candidate.compatible">{{ copy.rbMigrateAiIncompatible }}</p>
    <button
      v-else
      class="primary-action remote-migrate-ai-action"
      type="button"
      :disabled="disabled"
      @click="emit('migrate', candidate, !candidate.sameInstallIdentity)"
    >
      {{ candidate.sameInstallIdentity ? copy.rbMigrateAiAction : copy.rbMigrateAiSwitchAction }}
    </button>
  </div>
  <p v-else-if="aiEnabled && state === 'paused'" class="notice notice-warning remote-ai-migration-banner" role="status">
    {{ copy.rbMigrateAiPaused }}
  </p>

  <p v-if="recoveryTools" class="notice notice-warning remote-config-recovery-banner" role="alert">
    <strong>{{ copy.rbPendingConfigRecoveryTitle }}</strong>
    {{ copy.rbPendingConfigRecoveryHint.replace("{tools}", recoveryTools) }}
  </p>
</template>
