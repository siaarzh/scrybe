/**
 * Job-side gate: called before each embedding batch. Pauses the job while the host brake says so,
 * wakes at once on cancel, parks the job when this process holds too much memory, and keeps the
 * local model's thread count on budget. Job and model effects are injected so the gate has no daemon imports.
 */
import type { BrakeReason, HostBrake, ThreadBudget } from "./host-brake.js";

export interface GateHooks {
  pause(reason: BrakeReason): void;
  resume(): void;
  /** Park the job in SQLite so a restart can fire; false when parking is not available. */
  park?(): boolean;
  /** Thread count of the loaded local model; undefined when it is not loaded or runs uncapped. */
  loadedThreads?(modelId: string): { loaded: boolean; threads: number | undefined };
  reloadThreads?(modelId: string, threads: number): Promise<void>;
}

export interface BrakeGate {
  /** Resolves when the batch may run; rejects with INDEX_CANCELLED on abort. */
  beforeBatch(signal?: AbortSignal, localModelId?: string): Promise<void>;
  /** Thread count to load the local model with on its first load. */
  initialThreads(): number | undefined;
}

export interface BrakeGateOptions {
  brake: HostBrake;
  budget?: ThreadBudget;
  hooks: GateHooks;
  /** Park when own RSS exceeds this; 0 disables parking. */
  parkRssBytes?: number;
  /** Never park this early after process start, so each restart cycle makes real progress. */
  minUptimeForParkMs?: number;
  pollMs?: number;
  sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
}

export function abortableSleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(new Error("INDEX_CANCELLED"));
    const onAbort = (): void => { clearTimeout(timer); reject(new Error("INDEX_CANCELLED")); };
    const timer = setTimeout(() => { signal?.removeEventListener("abort", onAbort); resolve(); }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

export function createBrakeGate(o: BrakeGateOptions): BrakeGate {
  const pollMs = o.pollMs ?? 5_000;
  const sleep = o.sleep ?? abortableSleep;
  const minUptime = o.minUptimeForParkMs ?? 10 * 60_000;
  let synced = false;

  const abortIf = (signal?: AbortSignal): void => {
    if (signal?.aborted) throw new Error("INDEX_CANCELLED");
  };

  // True when the job was parked; the caller then throws so the runner ends the task without finalizing it.
  const parkIfHeavy = (): boolean => {
    if (!o.parkRssBytes || !o.hooks.park) return false;
    const r = o.brake.readers;
    if (r.uptimeMs() < minUptime || r.rssBytes() <= o.parkRssBytes) return false;
    return o.hooks.park();
  };

  return {
    initialThreads: () => o.budget?.initial(o.brake.othersCores()),

    async beforeBatch(signal, localModelId) {
      abortIf(signal);
      if (parkIfHeavy()) throw new Error("INDEX_CANCELLED");

      let pausedByUs = false;
      try {
        for (;;) {
          const d = o.brake.check();
          if (!d.paused || d.crawl) break;
          if (!pausedByUs) { o.hooks.pause(d.reason ?? "cpu"); pausedByUs = true; }
          await sleep(pollMs, signal);
          if (parkIfHeavy()) throw new Error("INDEX_CANCELLED");
        }
      } finally {
        // Leave the job running on resume; on cancel the runner finalizes a paused job itself.
        if (pausedByUs && !signal?.aborted) o.hooks.resume();
      }

      if (localModelId && o.budget && o.hooks.loadedThreads && o.hooks.reloadThreads) {
        const now = o.brake.readers.nowMs();
        const others = o.brake.othersCores();
        const state = o.hooks.loadedThreads(localModelId);
        let want: number | undefined;
        if (!synced) { want = o.budget.initial(others); synced = true; }
        else want = o.budget.poll(others, now);
        if (want !== undefined && state.loaded && state.threads !== want) {
          await o.hooks.reloadThreads(localModelId, want);
        }
      }
    },
  };
}
