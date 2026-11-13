// The worker runs from dist/, so build before running this file.
// One worker serves the whole file, as in the daemon: tests share it and run in order.
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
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

/** Nice value per thread of a process, from field 19 of /proc/<pid>/task/<tid>/stat. */
function threadNice(pid: number | "self" = "self"): Map<number, number> {
  const out = new Map<number, number>();
  for (const tid of readdirSync(`/proc/${pid}/task`)) {
    try {
      const stat = readFileSync(`/proc/${pid}/task/${tid}/stat`, "utf8");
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
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

describe.skipIf(process.platform !== "linux" || !existsSync(modelPath))("embed worker", () => {
  // Runs after the shared setup, which resets modules and turns the worker and the brake off for every test.
  beforeEach(() => {
    process.env["SCRYBE_MODEL_CACHE_DIR"] = cacheDir;
    process.env["SCRYBE_EMBED_WORKER"] = "1";
    delete process.env["SCRYBE_INDEX_THREADS"];
  });

  afterEach(() => {
    h.impl = null;
  });

  afterAll(async () => {
    const { shutdownEmbedWorker } = await import("../src/embed-worker-client.js");
    await shutdownEmbedWorker();
    delete process.env["SCRYBE_MODEL_CACHE_DIR"];
  });

  it("runs the worker's inference threads at nice 19 and leaves the main thread at 0", async () => {
    delete process.env["SCRYBE_HOST_BRAKE"];
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = getEmbedWorkerClient();
    const before = new Set(threadNice().keys());
    await client.load(modelId, 2);
    await client.run(modelId, texts);
    const nice = threadNice();
    const state = client.state();
    expect(state).toMatchObject({ starts: 1, lowPriority: true, lowered: true });
    expect(nice.get(process.pid)).toBe(0);
    expect(nice.get(state.tid!)).toBe(19);
    const newLow = [...nice].filter(([tid, n]) => !before.has(tid) && n === 19);
    // The worker thread plus at least one ORT pool thread it created.
    expect(newLow.length).toBeGreaterThanOrEqual(2);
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
      const v = await embedBatched(texts, localConfig, 64, 0);
      expect(v).toHaveLength(4);
      return result;
    };
    const second = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(getJobStatus(second)?.status).toBe("done"), { timeout: 20_000 });
    expect(runs).toBe(2);
    expect(client.state().starts).toBe(1);
  });

  it("reloads at a new thread count through the worker and reports it", async () => {
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = getEmbedWorkerClient();
    await client.reload(modelId, 2);
    expect(client.loadedThreads(modelId)).toEqual({ loaded: true, threads: 2 });
    await client.reload(modelId, 1);
    expect(client.loadedThreads(modelId)).toEqual({ loaded: true, threads: 1 });
    const [v] = await client.run(modelId, ["after reload"]);
    expect(v).toHaveLength(384);
    expect(client.loadedThreads(modelId).threads).toBe(1);
    await expect(client.reload(modelId, 0)).rejects.toThrow(/positive integer/);
    // An error raised inside the worker comes back as a rejection and leaves the worker running.
    const raw = client as unknown as { call(body: object, p: undefined, m: string): Promise<unknown> };
    await expect(raw.call({ type: "reload", modelId, threads: 0 }, undefined, modelId)).rejects.toThrow(/positive integer/);
    expect(client.state()).toMatchObject({ alive: true, starts: 1 });
  });

  it("serves several jobs separated by idle time on the same worker", async () => {
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = getEmbedWorkerClient();
    const tid = client.state().tid;
    h.impl = async () => {
      const { embedBatched } = await import("../src/embedder.js");
      const v = await embedBatched(texts, localConfig, 64, 0, undefined, undefined, { initialThreads: 1 });
      expect(v).toHaveLength(4);
      return result;
    };
    for (let i = 0; i < 4; i++) {
      const job = submitSourceJob("p", "s", "incremental") as string;
      await vi.waitFor(() => expect(getJobStatus(job)?.status).toBe("done"), { timeout: 20_000 });
      await sleep(1_500);
    }
    expect(client.state()).toMatchObject({ alive: true, busy: false, starts: 1, tid });
  });

  it("runs a --no-brake job on the existing worker at the priority it was created with", async () => {
    delete process.env["SCRYBE_HOST_BRAKE"];
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const client = getEmbedWorkerClient();
    let gate: unknown = "unset";
    h.impl = async ([, , , o]: any[]) => {
      const { embedBatched } = await import("../src/embedder.js");
      gate = o.gate;
      const v = await embedBatched(texts, localConfig, 64, 0);
      expect(v).toHaveLength(4);
      return result;
    };
    const job = submitSourceJob("p", "s", "incremental", undefined, undefined, undefined, { brake: false }) as string;
    await vi.waitFor(() => expect(getJobStatus(job)?.status).toBe("done"), { timeout: 20_000 });
    expect(gate).toBeUndefined();
    const state = client.state();
    expect(state).toMatchObject({ alive: true, starts: 1, lowPriority: true });
    expect(threadNice().get(state.tid!)).toBe(19);
  });

  it("starts the worker at normal priority when SCRYBE_HOST_BRAKE=0", () => {
    const clientUrl = new URL("../dist/embed-worker-client.js", import.meta.url).href;
    const script = [
      `const { getEmbedWorkerClient } = await import(${JSON.stringify(clientUrl)});`,
      `const c = getEmbedWorkerClient();`,
      `await c.load(${JSON.stringify(modelId)}, 1);`,
      `const s = c.state();`,
      `const stat = (await import("node:fs")).readFileSync("/proc/self/task/" + s.tid + "/stat", "utf8");`,
      `console.log(JSON.stringify({ ...s, nice: Number(stat.slice(stat.lastIndexOf(")") + 2).split(" ")[16]) }));`,
      `process.exit(0);`,
    ].join("\n");
    // A script file, not -e: the worker inherits the parent's exec flags.
    const file = join(mkdtempSync(join(tmpdir(), "scrybe-embed-worker-")), "probe.mjs");
    writeFileSync(file, script);
    const out = execFileSync(process.execPath, [file], {
      env: { ...process.env, SCRYBE_HOST_BRAKE: "0", SCRYBE_EMBED_WORKER: "1", SCRYBE_MODEL_CACHE_DIR: cacheDir },
      encoding: "utf8",
      timeout: 60_000,
    });
    const state = JSON.parse(out.trim().split("\n").pop()!);
    expect(state).toMatchObject({ starts: 1, lowPriority: false, lowered: false, nice: 0 });
  });

  it("keeps indexing in-process when SCRYBE_EMBED_WORKER=0", async () => {
    process.env["SCRYBE_EMBED_WORKER"] = "0";
    const { embedBatched } = await import("../src/embedder.js");
    const { getEmbedWorkerClient } = await import("../src/embed-worker-client.js");
    const { isEmbedWorkerEnabled, isLocalModelLoaded } = await import("../src/local-embedder.js");
    const load = vi.spyOn(getEmbedWorkerClient(), "load");
    expect(isEmbedWorkerEnabled()).toBe(false);
    const v = await embedBatched(texts, localConfig, 64, 0);
    expect(v).toHaveLength(4);
    expect(isLocalModelLoaded(modelId)).toBe(true);
    expect(load).not.toHaveBeenCalled();
    load.mockRestore();
  });

  // Last: it ends the worker for the rest of the file.
  it("fails the job when the worker dies, then indexes in-process without starting another worker", async () => {
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    const { getEmbedWorkerClient, indexingModelThreads } = await import("../src/embed-worker-client.js");
    const { getLocalModelThreads } = await import("../src/local-embedder.js");
    const client = getEmbedWorkerClient();
    h.impl = async () => {
      const { embedBatched } = await import("../src/embedder.js");
      await embedBatched(longTexts, localConfig, 64, 0, undefined, undefined, { initialThreads: 1 });
      return result;
    };
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const first = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(client.state().busy).toBe(true), { timeout: 20_000, interval: 2 });
    // Report an exit without killing the thread: terminating mid-inference would abort the process.
    (client as unknown as { worker: { emit(e: string, code: number): void } }).worker.emit("exit", 1);
    await vi.waitFor(() => expect(getJobStatus(first)?.status).toBe("failed"), { timeout: 20_000 });
    expect(JSON.stringify(getJobStatus(first))).toMatch(/Re-run the index to continue/);
    expect(client.state()).toMatchObject({ alive: false, failed: true, starts: 1 });
    expect(errors.mock.calls.filter(([m]) => /indexing embeds in the main thread/.test(String(m)))).toHaveLength(1);
    errors.mockRestore();

    h.impl = async () => {
      const { embedBatched } = await import("../src/embedder.js");
      const v = await embedBatched(texts, localConfig, 64, 0);
      expect(v).toHaveLength(4);
      return result;
    };
    const second = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(getJobStatus(second)?.status).toBe("done"), { timeout: 20_000 });
    expect(client.state()).toMatchObject({ alive: false, failed: true, starts: 1 });
    expect(indexingModelThreads(modelId)).toEqual({ loaded: true, threads: getLocalModelThreads(modelId) });
  });
});
