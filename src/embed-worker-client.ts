/**
 * Main-thread side of the embed worker: starts it on first use, sends one request at a time,
 * and turns a crash into an error for the current job and in-process embedding from then on.
 */
import { Worker } from "worker_threads";
import {
  embedLocalBatched,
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
import { isHostBrakeEnabled } from "./host-brake.js";
import { installOrtThreadCap } from "./util/ort-thread-cap.js";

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

// One embed worker for the process's life (restarting one crashes onnxruntime-node); on globalThis so module resets share it.
const shared = ((globalThis as { [k: symbol]: unknown })[Symbol.for("scrybe.embedWorker")] ??= { workerStarted: false }) as {
  workerStarted: boolean;
  client?: EmbedWorkerClient;
};
let warnedPriority = false;

export interface EmbedWorkerState {
  alive: boolean;
  busy: boolean;
  starts: number;
  /** True once the worker has died; indexing then embeds in this thread for the rest of the process. */
  failed: boolean;
  lowPriority: boolean;
  lowered: boolean;
  tid: number | null;
}

export class EmbedWorkerClient {
  private worker: Worker | undefined;
  private workerLow = false;
  private ready: Promise<void> | undefined;
  private settleReady: { resolve(): void; reject(err: Error): void } | undefined;
  private pending: Pending | undefined;
  private queue: Promise<unknown> = Promise.resolve();
  private nextId = 1;
  private closed = false;
  private failed = false;
  /** Models loaded in the worker, with the thread count it last reported. */
  private models = new Map<string, number | undefined>();
  /** Thread count to load each model at when the worker does not hold it yet. */
  private lastThreads = new Map<string, number | undefined>();
  private starts = 0;
  private tid: number | null = null;
  private lowered = false;

  state(): EmbedWorkerState {
    return { alive: !!this.worker, busy: !!this.pending, starts: this.starts, failed: this.failed, lowPriority: this.workerLow, lowered: this.lowered, tid: this.tid };
  }

  /** False once the worker has died or could not be started; callers then embed in this thread. */
  usable(): boolean {
    return !this.failed;
  }

  loadedThreads(modelId: string): { loaded: boolean; threads: number | undefined } {
    return { loaded: this.models.has(modelId), threads: this.models.get(modelId) };
  }

  /** Like loadedThreads, but a model the worker has not loaded yet reports the count it will load at. */
  sessionThreads(modelId: string): { loaded: boolean; threads: number | undefined } {
    if (this.models.has(modelId)) return this.loadedThreads(modelId);
    return { loaded: this.lastThreads.has(modelId), threads: this.lastThreads.get(modelId) };
  }

  async load(modelId: string, threads: number | undefined, onProgress?: (progress: ModelDownloadProgress) => void): Promise<LocalModelInfo> {
    const reply = await this.call({ type: "load", modelId, ...(threads !== undefined && { threads }) }, onProgress);
    if (reply?.type !== "loaded") throw new Error("Local embedding worker gave an unexpected reply to load");
    this.noteThreads(modelId, reply.threads);
    return { maxSeqTokens: reply.maxSeqTokens, tokenizerTruncates: reply.tokenizerTruncates, threads: reply.threads };
  }

  async run(modelId: string, texts: string[]): Promise<number[][]> {
    const threads = this.lastThreads.get(modelId);
    const reply = await this.call({ type: "run", modelId, texts, ...(threads !== undefined && { threads }) });
    if (reply?.type !== "vectors") throw new Error("Local embedding worker gave an unexpected reply to run");
    this.noteThreads(modelId, reply.threads);
    const rows: number[][] = [];
    for (let i = 0; i < texts.length; i++) rows.push(Array.from(reply.data.subarray(i * reply.dims, (i + 1) * reply.dims)));
    return rows;
  }

  /** Reloads the model at a new thread count; when the worker does not hold it, the next load uses that count. */
  async reload(modelId: string, threads: number): Promise<void> {
    if (!Number.isSafeInteger(threads) || threads < 1) throw new RangeError("threads must be a positive integer");
    const reply = await this.call({ type: "reload", modelId, threads }, undefined, modelId);
    if (reply?.type === "reloaded") this.noteThreads(modelId, reply.threads);
    else if (reply === undefined) this.lastThreads.set(modelId, threads);
  }

  /** Waits for the in-flight request (up to `timeoutMs`) and refuses new ones; the worker ends with the process. */
  async shutdown(timeoutMs = 30_000): Promise<void> {
    this.closed = true;
    let timer: NodeJS.Timeout | undefined;
    await Promise.race([
      this.queue,
      new Promise<void>((r) => { timer = setTimeout(r, timeoutMs); timer.unref(); }),
    ]);
    clearTimeout(timer);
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

  /** `requireModel` skips the call unless the worker holds that model. */
  private call(
    body: RequestBody,
    onProgress?: (progress: ModelDownloadProgress) => void,
    requireModel?: string,
  ): Promise<EmbedWorkerReply | undefined> {
    return this.enqueue(async () => {
      if (this.closed) throw new Error("Local embedding worker is shutting down");
      if (this.failed) throw new Error("Local embedding worker is not running");
      if (requireModel !== undefined && (!this.worker || !this.models.has(requireModel))) return undefined;
      if (!this.worker) await this.start();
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
        if (this.worker === w) w.unref();
      }
    });
  }

  private async start(): Promise<void> {
    if (shared.workerStarted) {
      this.markFailed("another embed worker already ran in this process");
      throw new Error("Local embedding worker is not running");
    }
    shared.workerStarted = true;
    // onnxruntime-node is not context-aware: the worker can load it only while this thread holds it.
    await installOrtThreadCap();
    // Priority is fixed for the worker's life (a lowered thread cannot raise itself again).
    const lowPriority = isHostBrakeEnabled();
    const data: EmbedWorkerData = { lowPriority };
    const w = new Worker(workerUrl(), { workerData: data });
    this.worker = w;
    this.workerLow = lowPriority;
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
    w.unref();
    this.worker = undefined;
    this.models.clear();
    this.markFailed(message);
    const err = new Error(`${message}. Re-run the index to continue.`);
    this.settleReady?.reject(err);
    const p = this.pending;
    this.pending = undefined;
    p?.reject(err);
  }

  private markFailed(reason: string): void {
    if (this.failed) return;
    this.failed = true;
    console.error(`[scrybe] ${reason}; indexing embeds in the main thread until the daemon restarts`);
  }
}

export function getEmbedWorkerClient(): EmbedWorkerClient {
  shared.client ??= new EmbedWorkerClient();
  return shared.client;
}

/** True when indexing embeds through the worker: enabled, and the worker has not died. */
function indexingUsesWorker(): boolean {
  return isEmbedWorkerEnabled() && getEmbedWorkerClient().usable();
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
  if (!indexingUsesWorker()) return embedLocalBatched(texts, opts, batchSize, onDownloadProgress, hooks);
  const c = getEmbedWorkerClient();
  const info = await c.load(opts.modelId, hooks?.initialThreads, onDownloadProgress);
  return embedMicroBatches(texts, opts, batchSize, info, (group) => c.run(opts.modelId, group), hooks?.beforeMicroBatch);
}

/** Thread count of the session that indexes: the worker's when it is in use, else this thread's. */
export function indexingModelThreads(modelId: string): { loaded: boolean; threads: number | undefined } {
  if (indexingUsesWorker()) return getEmbedWorkerClient().sessionThreads(modelId);
  return { loaded: isLocalModelLoaded(modelId), threads: getLocalModelThreads(modelId) };
}

export function reloadIndexingModel(modelId: string, threads: number): Promise<void> {
  if (indexingUsesWorker()) return getEmbedWorkerClient().reload(modelId, threads);
  return reloadLocalModel(modelId, threads);
}

/** Waits for the in-flight request and refuses new ones; the worker itself ends with the process. */
export async function shutdownEmbedWorker(timeoutMs?: number): Promise<void> {
  await shared.client?.shutdown(timeoutMs);
}
