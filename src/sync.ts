import { onCleanup } from "solid-js";

// Interaction-scheduling utilities shared by the editor's gesture paths.
// These exist so controls acknowledge input immediately and never drop a final value,
// regardless of how slow the engine round-trip is.

/** Latest-wins serialized slot. `push` records the newest desired value and, while no
 *  run is in flight, drains values one at a time in order. `run` receives the value and
 *  a `superseded()` probe so it can skip a rollback when a newer push already replaced
 *  the desired state. Rapid clicks therefore collapse into at most one in-flight engine
 *  call plus the trailing latest one, and an older failure can never undo a newer click. */
export function createSyncSlot<T>(opts: { edits?: boolean } = {}) {
  let pending = false;
  let desired: T | null = null;
  return {
    push(v: T, run: (val: T, superseded: () => boolean) => Promise<void>): void {
      desired = v;
      if (pending) return;
      pending = true;
      const drained = (async () => {
        while (desired !== null) {
          const val = desired;
          desired = null;
          try {
            await run(val, () => desired !== null);
          } catch {
            // run() owns its own error handling; never let the loop die
          }
        }
        pending = false;
      })();
      // A slot that only asks questions (a size estimate) is nobody's to wait for.
      if (opts.edits === false) return;
      draining.add(drained);
      void drained.finally(() => draining.delete(drained));
    },
  };
}

/** Slots with an edit still on its way to the engine. */
const draining = new Set<Promise<void>>();

/** Resolves once every slot's latest value has reached the engine. Saving, exporting and undo
 *  wait for this, or they would work from the value before the last drag. */
export async function syncSlotsDrained(): Promise<void> {
  while (draining.size > 0) await Promise.all(draining);
}

/** Coalesce pointermove storms into one handler call per animation frame. Each owner
 *  gets its own runner so gestures stay independent; the latest event wins. */
export function createPointerFrame() {
  let raf = 0;
  let latest: PointerEvent | null = null;
  let run: ((e: PointerEvent) => void) | null = null;
  const cancel = () => {
    if (raf) cancelAnimationFrame(raf);
    raf = 0;
    latest = null;
    run = null;
  };
  const flush = (e?: PointerEvent, fallbackHandler?: (ev: PointerEvent) => void) => {
    const event = e ?? latest;
    const handler = run ?? fallbackHandler;
    cancel();
    if (event && handler && !document.hidden) handler(event);
  };
  const pending = () => raf !== 0 || latest !== null;
  const schedule = (handler: (e: PointerEvent) => void) => (e: PointerEvent) => {
    if (document.hidden) return;
    latest = e;
    run = handler;
    if (!raf) raf = requestAnimationFrame(() => flush());
  };
  const onVisibility = () => {
    if (document.hidden) cancel();
  };
  document.addEventListener("visibilitychange", onVisibility);
  onCleanup(() => {
    cancel();
    document.removeEventListener("visibilitychange", onVisibility);
  });
  return Object.assign(schedule, { flush, cancel, pending });
}
