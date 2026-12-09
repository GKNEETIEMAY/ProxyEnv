import { onBeforeUnmount, ref } from "vue";
import { copyText } from "../../../shared/utils/clipboard";

export function useCommandCopy(copyFn: (value: string) => Promise<void> = copyText, feedbackMs = 2000) {
  const copiedIds = ref<Record<string, boolean>>({});
  const copyFailed = ref(false);
  const timers = new Map<string, ReturnType<typeof setTimeout>>();
  const cardGenerations = new Map<string, number>();
  let sessionGeneration = 0;

  function clearCardTimer(id: string) {
    const existing = timers.get(id);
    if (existing !== undefined) {
      clearTimeout(existing);
      timers.delete(id);
    }
  }

  function reset() {
    sessionGeneration++;
    for (const timer of timers.values()) {
      clearTimeout(timer);
    }
    timers.clear();
    cardGenerations.clear();
    copiedIds.value = {};
    copyFailed.value = false;
  }

  async function copy(id: string, command: string) {
    const sessionRev = sessionGeneration;
    const cardRev = (cardGenerations.get(id) ?? 0) + 1;
    cardGenerations.set(id, cardRev);
    copyFailed.value = false;
    try {
      await copyFn(command);
      if (sessionRev !== sessionGeneration || cardGenerations.get(id) !== cardRev) return;
      copiedIds.value = { ...copiedIds.value, [id]: true };
      clearCardTimer(id);
      timers.set(id, setTimeout(() => {
        if (sessionRev !== sessionGeneration || cardGenerations.get(id) !== cardRev) return;
        const next = { ...copiedIds.value };
        delete next[id];
        copiedIds.value = next;
        timers.delete(id);
      }, feedbackMs));
    } catch {
      if (sessionRev === sessionGeneration && cardGenerations.get(id) === cardRev) {
        copyFailed.value = true;
      }
    }
  }

  function isCopied(id: string): boolean {
    return !!copiedIds.value[id];
  }

  onBeforeUnmount(reset);

  return { copy, isCopied, copyFailed, reset };
}
