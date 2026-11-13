// The worker runs from dist/, so build before running this file.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import type { EmbeddingConfig } from "../src/types.js";

const modelId = "Xenova/all-MiniLM-L6-v2";
const cacheDir = process.env.SCRYBE_TEST_MODEL_CACHE ?? "";
const modelPath = join(cacheDir, modelId, "onnx", "model_quantized.onnx");
const opts = { modelId, dimensions: 384 };
const texts = ["short note", "local search", "a TypeScript function", "fourth sentence"];
const localConfig = { provider_type: "local", model: modelId, dimensions: 384 } as EmbeddingConfig;

const h = vi.hoisted(() => ({ impl: null as null | ((args: any[]) => Promise<any>) }));
vi.mock("../src/indexer.js", () => ({
  indexSource: (...args: any[]) => h.impl!(args),
  indexProject: vi.fn(),
}));

/** Nice value per thread of this process, from field 19 of /proc/self/task/<tid>/stat. */
function threadNice(): Map<number, number> {
  const out = new Map<number, number>();
  for (const tid of readdirSync("/proc/self/task")) {
    try {
      const stat = readFileSync(`/proc/self/task/${tid}/stat`, "utf8");
      const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
      out.set(Number(tid), Number(fields[16]));
    } catch { /* thread exited */ }
  }
  return out;
}

function cosine(a: number[], b: number[]): number {
  let dot = 0, na = 0, nb = 0;
  for (let i = 0; i < a.length; i++) { dot += a[i]! * b[i]!; na += a[i]! * a[i]!; nb += b[i]! * b[i]!; }
  return dot / Math.sqrt(na * nb);
}

const result = { files_scanned: 0, chunks_prepared: 0, files_reindexed: 0, files_removed: 0 };
const longTexts = Array.from({ length: 48 }, (_, i) => `function handler${i}(input) { return input.map((x) => x * ${i}); }\n`.repeat(40));

describe.skipIf(process.platform !== "linux" || !existsSync(modelPath))("embed worker", () => {
  beforeEach(() => {
    process.env["SCRYBE_MODEL_CACHE_DIR"] = cacheDir;
    process.env["SCRYBE_EMBED_WORKER"] = "1";
    delete process.env["SCRYBE_INDEX_THREADS"];
    delete process.env["SCRYBE_EMBED_WORKER_IDLE_MS"];
  });

  afterEach(async () => {
    h.impl = null;
    const { shutdownEmbedWorker } = await import("../src/embed-worker-client.js");
    await shutdownEmbedWorker();
    delete process.env["SCRYBE_MODEL_CACHE_DIR"];
    delete process.env["SCRYBE_EMBED_WORKER_IDLE_MS"];
  });

  it("runs the worker's inference threads at nice 19 and leaves the main thread at 0", async () => {
    const { EmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = new EmbedWorkerClient();
    const before = new Set(threadNice().keys());
    await client.load(modelId, 2, true);
    await client.run(modelId, texts, true);
    const nice = threadNice();
    const state = client.state();
    expect(state.lowered).toBe(true);
    expect(nice.get(process.pid)).toBe(0);
    expect(nice.get(state.tid!)).toBe(19);
    const newLow = [...nice].filter(([tid, n]) => !before.has(tid) && n === 19);
    // The worker thread plus at least one ORT pool thread it created.
    expect(newLow.length).toBeGreaterThanOrEqual(2);
    await client.shutdown();
  });

  it("returns the same vectors as in-process embedding", async () => {
    const { embedBatched } = await import("../src/embedder.js");
    const { embedLocalBatched } = await import("../src/local-embedder.js");
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const viaWorker = await embedBatched(texts, localConfig, 64, 0);
    expect(getEmbedWorkerClient().state().starts).toBe(1);
    const inProcess = await embedLocalBatched(texts, opts);
    expect(viaWorker).toHaveLength(4);
    for (let i = 0; i < texts.length; i++) {
      expect(viaWorker[i]).toHaveLength(384);
      expect(cosine(viaWorker[i]!, inProcess[i]!)).toBeGreaterThan(0.99999);
    }
  });

  it("cancels while a micro-batch is in flight without crashing, and the worker serves the next job", async () => {
    const { submitSourceJob, getJobStatus, cancelJob } = await import("../src/jobs.js");
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    let runs = 0;
    h.impl = async ([, , , o]: any[]) => {
      const { embedBatched } = await import("../src/embedder.js");
      const hooks = {
        initialThreads: 1,
        lowPriority: true,
        beforeMicroBatch: async () => { if (o.signal?.aborted) throw new Error("INDEX_CANCELLED"); },
      };
      runs++;
      await embedBatched(longTexts, localConfig, 64, 0, undefined, undefined, hooks);
      return result;
    };
    const client = getEmbedWorkerClient();

    const first = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => {
      expect(client.loadedThreads(modelId).loaded).toBe(true);
      expect(client.state().busy).toBe(true);
    }, { timeout: 20_000, interval: 2 });
    expect(cancelJob(first)).toBe(true);
    await vi.waitFor(() => expect(getJobStatus(first)?.status).toBe("cancelled"), { timeout: 20_000 });
    expect(client.state()).toMatchObject({ alive: true, busy: false, starts: 1 });

    h.impl = async () => {
      const { embedBatched } = await import("../src/embedder.js");
      runs++;
      const v = await embedBatched(texts, localConfig, 64, 0, undefined, undefined, { lowPriority: true });
      expect(v).toHaveLength(4);
      return result;
    };
    const second = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(getJobStatus(second)?.status).toBe("done"), { timeout: 20_000 });
    expect(runs).toBe(2);
    expect(client.state().starts).toBe(1);
  });

  it("switches worker priority at most once per hold period, running on the current worker meanwhile", async () => {
    const { EmbedWorkerClient } = await import("../src/embed-worker-client.js");
    let now = 1_000_000;
    const client = new EmbedWorkerClient({ priorityHoldMs: 60_000, now: () => now });
    await client.load(modelId, 1, true);
    expect(client.state()).toMatchObject({ starts: 1, lowPriority: true });
    await client.run(modelId, texts, false);
    expect(client.state()).toMatchObject({ starts: 2, lowPriority: false });
    now += 10_000;
    expect(await client.run(modelId, texts, true)).toHaveLength(4);
    await client.run(modelId, texts, false);
    expect(client.state()).toMatchObject({ starts: 2, lowPriority: false });
    now += 60_000;
    await client.run(modelId, texts, true);
    expect(client.state()).toMatchObject({ starts: 3, lowPriority: true });
    await client.shutdown();
  });

  it("reloads at a new thread count through the worker and reports it", async () => {
    const { EmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = new EmbedWorkerClient();
    await client.load(modelId, 2, false);
    expect(client.loadedThreads(modelId)).toEqual({ loaded: true, threads: 2 });
    // The brake is off for this run, so the worker keeps normal priority.
    expect(threadNice().get(client.state().tid!)).toBe(0);
    await client.reload(modelId, 1);
    expect(client.loadedThreads(modelId)).toEqual({ loaded: true, threads: 1 });
    const [v] = await client.run(modelId, ["after reload"], false);
    expect(v).toHaveLength(384);
    expect(client.loadedThreads(modelId).threads).toBe(1);
    await expect(client.reload(modelId, 0)).rejects.toThrow(/positive integer/);
    // An error raised inside the worker comes back as a rejection and leaves the worker running.
    const raw = client as unknown as { call(body: object, low: undefined, p: undefined, m: string): Promise<unknown> };
    await expect(raw.call({ type: "reload", modelId, threads: 0 }, undefined, undefined, modelId)).rejects.toThrow(/positive integer/);
    expect(client.state()).toMatchObject({ alive: true, starts: 1 });
    await client.shutdown();
  });

  it("stops after the idle timeout and starts a fresh worker on the next call", async () => {
    process.env["SCRYBE_EMBED_WORKER_IDLE_MS"] = "300";
    const { EmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = new EmbedWorkerClient();
    await client.load(modelId, 1, true);
    expect(client.state().alive).toBe(true);
    await vi.waitFor(() => expect(client.state().alive).toBe(false), { timeout: 5_000 });
    expect(client.loadedThreads(modelId).loaded).toBe(false);
    expect(client.sessionThreads(modelId)).toEqual({ loaded: true, threads: 1 });
    // A reload while stopped starts nothing; the next worker loads at the new count.
    await client.reload(modelId, 2);
    expect(client.state()).toMatchObject({ alive: false, starts: 1 });
    const [v] = await client.run(modelId, ["again"], true);
    expect(v).toHaveLength(384);
    expect(client.state()).toMatchObject({ alive: true, starts: 2 });
    expect(client.loadedThreads(modelId)).toEqual({ loaded: true, threads: 2 });
    await client.shutdown();
  });

  it("starts a fresh worker after the old one died", async () => {
    const { EmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = new EmbedWorkerClient();
    await client.load(modelId, 1, true);
    // Idle here, so stopping it from outside is safe.
    await (client as unknown as { worker: { terminate(): Promise<number> } }).worker.terminate();
    await vi.waitFor(() => expect(client.state().alive).toBe(false));
    const [v] = await client.run(modelId, ["after a crash"], true);
    expect(v).toHaveLength(384);
    expect(client.state().starts).toBe(2);
    await client.shutdown();
  });

  it("keeps indexing in-process when SCRYBE_EMBED_WORKER=0", async () => {
    process.env["SCRYBE_EMBED_WORKER"] = "0";
    const { embedBatched } = await import("../src/embedder.js");
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const { isEmbedWorkerEnabled, isLocalModelLoaded } = await import("../src/local-embedder.js");
    expect(isEmbedWorkerEnabled()).toBe(false);
    const v = await embedBatched(texts, localConfig, 64, 0);
    expect(v).toHaveLength(4);
    expect(isLocalModelLoaded(modelId)).toBe(true);
    expect(getEmbedWorkerClient().state().starts).toBe(0);
  });
});
