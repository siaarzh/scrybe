/**
 * Main-thread side of the embed worker: starts it lazily, sends one request at a time,
 * stops it after an idle period, and turns a crash into an error for the current job.
 */
import { Worker } from "worker_threads";
import {
  embedMicroBatches,
  getLocalModelThreads,
  isEmbedWorkerEnabled,
  isLocalModelLoaded,
  reloadLocalModel,
  type LocalBatchHooks,
  type LocalEmbedderOptions,
  type LocalModelInfo,
  type ModelDownloadProgress,
} from "./local-embedder.js";
import type { EmbedWorkerData, EmbedWorkerReply, EmbedWorkerRequest } from "./embed-worker.js";
import { installOrtThreadCap } from "./util/ort-thread-cap.js";

const DEFAULT_IDLE_MS = 10 * 60_000;

function resolveIdleMs(): number {
  const raw = process.env["SCRYBE_EMBED_WORKER_IDLE_MS"];
  const parsed = raw === undefined ? NaN : Number(raw);
  return Number.isFinite(parsed) && parsed > 0 ? Math.floor(parsed) : DEFAULT_IDLE_MS;
}

function workerUrl(): URL {
  // From TypeScript source (tests) use the built worker; tsx does not resolve `.js` imports inside a worker thread.
  return import.meta.url.endsWith(".ts")
    ? new URL("../dist/embed-worker.js", import.meta.url)
    : new URL("./embed-worker.js", import.meta.url);
}

type RequestBody<T = EmbedWorkerRequest> = T extends unknown ? Omit<T, "id"> : never;

interface Pending {
  id: number;
  resolve(reply: EmbedWorkerReply): void;
  reject(err: Error): void;
  onProgress?: (progress: ModelDownloadProgress) => void;
}

let warnedPriority = false;

export interface EmbedWorkerState {
  alive: boolean;
  busy: boolean;
  starts: number;
  lowPriority: boolean;
  lowered: boolean;
  tid: number | null;
}

/** Shortest gap between two priority switches; a switch inside it is held back and the request runs on the current worker. */
const PRIORITY_SWITCH_HOLD_MS = 60_000;

export class EmbedWorkerClient {
  private readonly priorityHoldMs: number;
  private readonly now: () => number;
  private lastPrioritySwitch = -Infinity;
  private worker: Worker | undefined;
  private workerLow = false;
  private ready: Promise<void> | undefined;
  private settleReady: { resolve(): void; reject(err: Error): void } | undefined;
  private pending: Pending | undefined;
  private queue: Promise<unknown> = Promise.resolve();
  private idleTimer: NodeJS.Timeout | undefined;
  private nextId = 1;
  private closing = false;
  /** Models loaded in the current worker, with the thread count it last reported. */
  private models = new Map<string, number | undefined>();
  /** Last thread count per model, kept across restarts so a fresh worker loads at the same count. */
  private lastThreads = new Map<string, number | undefined>();
  private starts = 0;
  private tid: number | null = null;
  private lowered = false;

  constructor(opts: { priorityHoldMs?: number; now?: () => number } = {}) {
    this.priorityHoldMs = opts.priorityHoldMs ?? PRIORITY_SWITCH_HOLD_MS;
    this.now = opts.now ?? Date.now;
  }

  state(): EmbedWorkerState {
    return { alive: !!this.worker, busy: !!this.pending, starts: this.starts, lowPriority: this.workerLow, lowered: this.lowered, tid: this.tid };
  }

  loadedThreads(modelId: string): { loaded: boolean; threads: number | undefined } {
    return { loaded: this.models.has(modelId), threads: this.models.get(modelId) };
  }

  /** Like loadedThreads, but a model the worker dropped while idle still reports the count a fresh worker will load. */
  sessionThreads(modelId: string): { loaded: boolean; threads: number | undefined } {
    if (this.models.has(modelId)) return this.loadedThreads(modelId);
    return { loaded: this.lastThreads.has(modelId), threads: this.lastThreads.get(modelId) };
  }

  async load(
    modelId: string,
    threads: number | undefined,
    lowPriority: boolean,
    onProgress?: (progress: ModelDownloadProgress) => void,
  ): Promise<LocalModelInfo> {
    const reply = await this.call({ type: "load", modelId, ...(threads !== undefined && { threads }) }, lowPriority, onProgress);
    if (reply?.type !== "loaded") throw new Error("Local embedding worker gave an unexpected reply to load");
    this.noteThreads(modelId, reply.threads);
    return { maxSeqTokens: reply.maxSeqTokens, tokenizerTruncates: reply.tokenizerTruncates, threads: reply.threads };
  }

  async run(modelId: string, texts: string[], lowPriority: boolean): Promise<number[][]> {
    const threads = this.lastThreads.get(modelId);
    const reply = await this.call({ type: "run", modelId, texts, ...(threads !== undefined && { threads }) }, lowPriority);
    if (reply?.type !== "vectors") throw new Error("Local embedding worker gave an unexpected reply to run");
    this.noteThreads(modelId, reply.threads);
    const rows: number[][] = [];
    for (let i = 0; i < texts.length; i++) rows.push(Array.from(reply.data.subarray(i * reply.dims, (i + 1) * reply.dims)));
    return rows;
  }

  /** Reloads the model at a new thread count; when the worker does not hold it, the next load uses that count. */
  async reload(modelId: string, threads: number): Promise<void> {
    if (!Number.isSafeInteger(threads) || threads < 1) throw new RangeError("threads must be a positive integer");
    const reply = await this.call({ type: "reload", modelId, threads }, undefined, undefined, modelId);
    if (reply?.type === "reloaded") this.noteThreads(modelId, reply.threads);
    else if (reply === undefined) this.lastThreads.set(modelId, threads);
  }

  /** Waits for the in-flight request (up to `timeoutMs`), then stops the worker. */
  async shutdown(timeoutMs = 30_000): Promise<void> {
    this.closing = true;
    this.clearIdle();
    let timer: NodeJS.Timeout | undefined;
    const drained = await Promise.race([
      this.queue.then(() => true),
      new Promise<boolean>((r) => { timer = setTimeout(() => r(false), timeoutMs); timer.unref(); }),
    ]);
    clearTimeout(timer);
    if (drained) await this.stop();
    this.closing = false;
  }

  private noteThreads(modelId: string, threads: number | undefined): void {
    this.models.set(modelId, threads);
    this.lastThreads.set(modelId, threads);
  }

  private enqueue<T>(fn: () => Promise<T>): Promise<T> {
    const p = this.queue.then(fn, fn);
    this.queue = p.catch(() => {});
    return p;
  }

  /** `lowPriority` undefined keeps whatever worker is running; `requireModel` skips the call unless the worker holds that model. */
  private call(
    body: RequestBody,
    lowPriority: boolean | undefined,
    onProgress?: (progress: ModelDownloadProgress) => void,
    requireModel?: string,
  ): Promise<EmbedWorkerReply | undefined> {
    return this.enqueue(async () => {
      if (this.closing) throw new Error("Local embedding worker is shutting down");
      if (requireModel !== undefined && (!this.worker || !this.models.has(requireModel))) return undefined;
      this.clearIdle();
      // Priority is fixed per worker (a lowered thread cannot raise itself again), so a change restarts it between requests.
      if (this.worker && lowPriority !== undefined && this.workerLow !== lowPriority && this.now() - this.lastPrioritySwitch >= this.priorityHoldMs) {
        this.lastPrioritySwitch = this.now();
        await this.stop();
      }
      if (!this.worker) await this.start(lowPriority ?? false);
      const w = this.worker!;
      try {
        w.ref();
        await this.ready;
        const id = this.nextId++;
        return await new Promise<EmbedWorkerReply>((resolve, reject) => {
          this.pending = { id, resolve, reject, ...(onProgress && { onProgress }) };
          w.postMessage({ ...body, id } as EmbedWorkerRequest);
        });
      } finally {
        if (this.worker === w) {
          w.unref();
          this.armIdle();
        }
      }
    });
  }

  private async start(lowPriority: boolean): Promise<void> {
    // onnxruntime-node is not context-aware: a later worker can load it only while this thread holds it.
    await installOrtThreadCap();
    const data: EmbedWorkerData = { lowPriority };
    const w = new Worker(workerUrl(), { workerData: data });
    this.worker = w;
    this.workerLow = lowPriority;
    this.models.clear();
    this.tid = null;
    this.lowered = false;
    this.starts++;
    this.ready = new Promise<void>((resolve, reject) => { this.settleReady = { resolve, reject }; });
    this.ready.catch(() => {});
    if (lowPriority && process.platform !== "linux" && !warnedPriority) {
      warnedPriority = true;
      console.error(`[scrybe] embed worker runs at normal priority on ${process.platform}`);
    }
    w.on("message", (m: EmbedWorkerReply) => this.onMessage(w, m));
    w.on("error", (err: unknown) => this.onFailure(w, `Local embedding worker crashed: ${err instanceof Error ? err.message : String(err)}`));
    w.on("messageerror", (err: Error) => this.onFailure(w, `Local embedding worker sent an unreadable message: ${err.message}`));
    w.on("exit", (code) => this.onFailure(w, `Local embedding worker exited unexpectedly (code ${code})`));
  }

  private onMessage(w: Worker, m: EmbedWorkerReply): void {
    if (w !== this.worker) return;
    if (m.type === "ready") {
      this.tid = m.tid;
      this.lowered = m.lowered;
      this.settleReady?.resolve();
      return;
    }
    const p = this.pending;
    if (!p || p.id !== m.id) return;
    if (m.type === "progress") {
      p.onProgress?.({ percent: m.percent });
      return;
    }
    this.pending = undefined;
    if (m.type === "error") {
      const err = new Error(m.message) as Error & { error_type?: string };
      if (m.errorType) err.error_type = m.errorType;
      p.reject(err);
    } else {
      p.resolve(m);
    }
  }

  private onFailure(w: Worker, message: string): void {
    if (w !== this.worker) return;
    this.worker = undefined;
    this.models.clear();
    this.clearIdle();
    const err = new Error(`${message}. Re-run the index to continue.`);
    this.settleReady?.reject(err);
    const p = this.pending;
    this.pending = undefined;
    p?.reject(err);
  }

  /** Only ever called between requests. */
  private async stop(): Promise<void> {
    const w = this.worker;
    // Never terminate during a request: killing a worker inside a native ORT run aborts the whole process.
    if (!w || this.pending) return;
    this.worker = undefined;
    this.models.clear();
    this.clearIdle();
    await w.terminate();
  }

  private armIdle(): void {
    this.clearIdle();
    this.idleTimer = setTimeout(() => {
      this.idleTimer = undefined;
      void this.enqueue(() => this.stop());
    }, resolveIdleMs());
    this.idleTimer.unref();
  }

  private clearIdle(): void {
    if (this.idleTimer) clearTimeout(this.idleTimer);
    this.idleTimer = undefined;
  }
}

let client: EmbedWorkerClient | undefined;

export function getEmbedWorkerClient(): EmbedWorkerClient {
  client ??= new EmbedWorkerClient();
  return client;
}

/** Indexing embed through the worker; the micro-batch loop and its hook stay on this thread. */
export async function embedLocalBatchedViaWorker(
  texts: string[],
  opts: LocalEmbedderOptions,
  batchSize = 64,
  onDownloadProgress?: (progress: ModelDownloadProgress) => void,
  hooks?: LocalBatchHooks,
): Promise<number[][]> {
  if (texts.length === 0) return [];
  const c = getEmbedWorkerClient();
  const low = hooks?.lowPriority === true;
  const info = await c.load(opts.modelId, hooks?.initialThreads, low, onDownloadProgress);
  return embedMicroBatches(texts, opts, batchSize, info, (group) => c.run(opts.modelId, group, low), hooks?.beforeMicroBatch);
}

/** Thread count of the session that indexes: the worker's when it is on, else this thread's. */
export function indexingModelThreads(modelId: string): { loaded: boolean; threads: number | undefined } {
  if (isEmbedWorkerEnabled()) return getEmbedWorkerClient().sessionThreads(modelId);
  return { loaded: isLocalModelLoaded(modelId), threads: getLocalModelThreads(modelId) };
}

export function reloadIndexingModel(modelId: string, threads: number): Promise<void> {
  if (isEmbedWorkerEnabled()) return getEmbedWorkerClient().reload(modelId, threads);
  return reloadLocalModel(modelId, threads);
}

/** Waits for the in-flight request, then stops the worker; no-op when it never started. */
export async function shutdownEmbedWorker(timeoutMs?: number): Promise<void> {
  await client?.shutdown(timeoutMs);
}
