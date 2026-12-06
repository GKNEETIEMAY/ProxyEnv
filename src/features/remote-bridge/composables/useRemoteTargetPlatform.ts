import { computed, onBeforeUnmount, ref, watch, type Ref } from "vue";
import { bridgeErrorCode } from "../../../shared/i18n/remote-bridge";
import type { BridgeSummary, RemoteTarget, TargetPlatformProbe } from "../state";

let globalProbeSequence = 0;

function createUniqueProbeId(targetId: string): string {
  const seq = ++globalProbeSequence;
  const entropy = typeof globalThis.crypto?.randomUUID === "function"
    ? globalThis.crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
  return `probe-${seq}-${entropy}-${targetId}`;
}

export function useRemoteTargetPlatform(
  target: Readonly<Ref<RemoteTarget | undefined>>,
  summary: () => BridgeSummary,
  probe: (id: string, probeId?: string) => Promise<TargetPlatformProbe>,
  cancelBackend?: (targetId: string | null, probeId?: string | null) => Promise<void> | void,
) {
  const observation = ref<TargetPlatformProbe>();
  const pending = ref(false);
  const probeError = ref<unknown>();
  let revision = 0;
  let pendingTargetId: string | null = null;
  let pendingProbeId: string | null = null;

  function cancelProbe() {
    revision++;
    const activeTarget = pendingTargetId;
    const activeProbeId = pendingProbeId;
    pendingTargetId = null;
    pendingProbeId = null;
    const wasPending = pending.value;
    pending.value = false;
    if (wasPending && cancelBackend) {
      void Promise.resolve(cancelBackend(activeTarget, activeProbeId)).catch(() => undefined);
    }
  }
  watch(target, () => {
    cancelProbe();
    observation.value = undefined;
    probeError.value = undefined;
  }, { flush: "sync" });
  onBeforeUnmount(cancelProbe);

  const currentSummary = computed(() => {
    const current = summary();
    return target.value && current.target?.id === target.value.id ? current : undefined;
  });
  const platform = computed(() => {
    if (!target.value?.available) return "unsupported";
    return currentSummary.value?.targetPlatform ?? observation.value?.platform ?? "unknown";
  });
  const windowsBridge = computed(() => platform.value === "windows"
    ? currentSummary.value?.windowsBridge ?? observation.value?.windowsBridge
    : undefined);

  async function checkPlatform() {
    const id = target.value?.id;
    if (!id || pending.value || !target.value?.available) return;
    const ticket = ++revision;
    const probeId = createUniqueProbeId(id);
    pending.value = true;
    pendingTargetId = id;
    pendingProbeId = probeId;
    probeError.value = undefined;
    try {
      const result = await probe(id, probeId);
      if (ticket === revision && target.value?.id === result.targetId) observation.value = result;
    } catch (cause) {
      if (ticket === revision && bridgeErrorCode(cause) !== "operationCancelled") probeError.value = cause;
    } finally {
      if (ticket === revision) {
        pending.value = false;
        pendingTargetId = null;
        pendingProbeId = null;
      }
    }
  }

  function acceptLoginProbe(result: TargetPlatformProbe) {
    if (result.targetId !== target.value?.id) return;
    cancelProbe();
    probeError.value = undefined;
    observation.value = result;
  }
  return { platform, windowsBridge, checkPlatform, acceptLoginProbe, cancelProbe, pending, probeError };
}
