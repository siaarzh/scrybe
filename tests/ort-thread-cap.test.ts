import { afterAll, describe, expect, it } from "vitest";
import { existsSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { execFileSync } from "node:child_process";
import ort from "onnxruntime-node";
import { embedLocalBatched, getLocalModelThreads, reloadLocalModel, resetLocalEmbedderCache } from "../src/local-embedder.js";
import { installOrtThreadCap, resolveIndexThreads } from "../src/util/ort-thread-cap.js";

const modelId = "Xenova/all-MiniLM-L6-v2";
const cacheDir = process.env.SCRYBE_TEST_MODEL_CACHE ?? process.env.SCRYBE_MODEL_CACHE_DIR ?? "/home/siaarzh/repos/scrybe-wt-146-p5/.model-cache";
const modelPath = join(cacheDir, modelId, "onnx", "model_quantized.onnx");
const previousCache = process.env.SCRYBE_MODEL_CACHE_DIR;
const previousThreads = process.env.SCRYBE_INDEX_THREADS;
const opts = { modelId, dimensions: 384 };
const texts = ["short note", "local search", "a TypeScript function", "fourth sentence"];

describe.skipIf(process.platform !== "linux" || !existsSync(modelPath))("ORT thread cap", () => {
  process.env.SCRYBE_MODEL_CACHE_DIR = cacheDir;
  delete process.env.SCRYBE_INDEX_THREADS;

  afterAll(() => {
    resetLocalEmbedderCache();
    if (previousCache === undefined) delete process.env.SCRYBE_MODEL_CACHE_DIR;
    else process.env.SCRYBE_MODEL_CACHE_DIR = previousCache;
    if (previousThreads === undefined) delete process.env.SCRYBE_INDEX_THREADS;
    else process.env.SCRYBE_INDEX_THREADS = previousThreads;
  });

  it("uses the default for an unset or invalid thread count", () => {
    expect(resolveIndexThreads(7)).toBe(7);
    process.env.SCRYBE_INDEX_THREADS = "3";
    expect(resolveIndexThreads(7)).toBe(3);
    for (const invalid of ["0", "abc", "-1"]) {
      process.env.SCRYBE_INDEX_THREADS = invalid;
      expect(resolveIndexThreads(7)).toBe(7);
    }
    delete process.env.SCRYBE_INDEX_THREADS;
  });

  it("passes create calls outside the cap context through unchanged", () => {
    const script = `
      import ort from "onnxruntime-node";
      const calls = [];
      ort.InferenceSession.create = (...args) => { calls.push(args); return Promise.resolve({}); };
      const { installOrtThreadCap } = await import("./src/util/ort-thread-cap.ts");
      await installOrtThreadCap();
      await installOrtThreadCap();
      const input = new Uint8Array([1, 2]);
      const options = { executionProviders: ["cpu", "wasm"] };
      await ort.InferenceSession.create(input, options);
      console.log(JSON.stringify({ sameInput: calls[0][0] === input, sameOptions: calls[0][1] === options, count: calls.length }));
    `;
    const result = execFileSync(process.execPath, ["--import", "tsx", "--input-type=module", "-e", script], { encoding: "utf8" });
    expect(JSON.parse(result.trim())).toEqual({ sameInput: true, sameOptions: true, count: 1 });
  });

  it("loads at one and two threads and matches the uncapped vectors", async () => {
    const created = await measureNewSessionThreads(() => reloadLocalModel(modelId, 1));
    expect(created).toBe(0);
    expect(getLocalModelThreads(modelId)).toBe(1);
    const capped = await embedLocalBatched(texts, opts);

    expect(await measureNewSessionThreads(() => reloadLocalModel(modelId, 2))).toBe(1);
    expect(getLocalModelThreads(modelId)).toBe(2);

    resetLocalEmbedderCache();
    const uncapped = await embedLocalBatched(texts, opts);
    expect(getLocalModelThreads(modelId)).toBeUndefined();
    for (let i = 0; i < texts.length; i++) {
      expect(capped[i]).toHaveLength(384);
      const a = capped[i]!;
      const b = uncapped[i]!;
      const dot = a.reduce((sum, x, j) => sum + x * b[j]!, 0);
      const normA = Math.hypot(...a);
      const normB = Math.hypot(...b);
      expect(dot / (normA * normB)).toBeGreaterThan(0.99999);
    }
  });

  it("recreates the session at the requested thread count", async () => {
    await reloadLocalModel(modelId, 4);
    expect(getLocalModelThreads(modelId)).toBe(4);
    expect(await measureNewSessionThreads(() => reloadLocalModel(modelId, 2))).toBe(1);
    expect(getLocalModelThreads(modelId)).toBe(2);
  });

  it("uses the environment thread count on a normal load", async () => {
    resetLocalEmbedderCache();
    process.env.SCRYBE_INDEX_THREADS = "3";
    await embedLocalBatched(["environment cap"], opts);
    expect(getLocalModelThreads(modelId)).toBe(3);
    delete process.env.SCRYBE_INDEX_THREADS;
  });
});

async function measureNewSessionThreads(load: () => Promise<void>): Promise<number> {
  await installOrtThreadCap();
  const original = ort.InferenceSession.create;
  let created = -1;
  ort.InferenceSession.create = (async (...args: Parameters<typeof original>) => {
    const before = new Set(readdirSync("/proc/self/task"));
    const session = await original(...args);
    created = readdirSync("/proc/self/task").filter((task) => !before.has(task)).length;
    return session;
  }) as typeof original;
  try {
    await load();
    return created;
  } finally {
    ort.InferenceSession.create = original;
  }
}
