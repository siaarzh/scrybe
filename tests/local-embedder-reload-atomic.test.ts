import { afterEach, describe, expect, it, vi } from "vitest";

const loads: Array<{ threads: unknown; release: () => void; id: number }> = [];
let nextId = 0;
let failNext = false;

vi.mock("../src/util/transformers-loader.js", () => ({
  resolveModelCacheDir: () => "/nonexistent",
  getTransformers: async () => ({
    pipeline: () => {
      if (failNext) { failNext = false; return Promise.reject(new Error("boom")); }
      const id = ++nextId;
      const extractor: any = async () => [{ data: new Float32Array([id]) }];
      extractor.tokenizer = {};
      return new Promise((resolve) => {
        loads.push({ threads: undefined, id, release: () => resolve(extractor) });
      });
    },
  }),
}));

// The stub never creates an ORT session, so the cap context just runs the load.
vi.mock("../src/util/ort-thread-cap.js", () => ({
  resolveIndexThreads: (d: number) => d,
  withThreadCap: async (_m: string, _t: number, fn: () => Promise<unknown>) => ({ value: await fn(), applied: true }),
}));

const opts = { modelId: "stub/model", dimensions: 1 };

describe("reloadLocalModel", () => {
  afterEach(async () => {
    const { resetLocalEmbedderCache } = await import("../src/local-embedder.js");
    resetLocalEmbedderCache();
    loads.length = 0;
    nextId = 0;
  });

  it("keeps serving the old pipeline until the new one is ready", async () => {
    const m = await import("../src/local-embedder.js");
    const first = m.embedLocalQuery("a", opts);
    await vi.waitFor(() => expect(loads).toHaveLength(1));
    loads[0]!.release();
    expect(await first).toEqual([1]);
    expect(m.isLocalModelLoaded(opts.modelId)).toBe(true);

    const reload = m.reloadLocalModel(opts.modelId, 2);
    await vi.waitFor(() => expect(loads).toHaveLength(2));

    // Mid-reload: the cache still holds the old pipeline, so a search neither waits nor triggers another load.
    expect(m.isLocalModelLoaded(opts.modelId)).toBe(true);
    expect(await m.embedLocalQuery("b", opts)).toEqual([1]);
    expect(loads).toHaveLength(2);

    loads[1]!.release();
    await reload;
    expect(await m.embedLocalQuery("c", opts)).toEqual([2]);
    expect(m.getLocalModelThreads(opts.modelId)).toBe(2);
  });

  it("leaves the old pipeline in place when the new load fails", async () => {
    const m = await import("../src/local-embedder.js");
    const first = m.embedLocalQuery("a", opts);
    await vi.waitFor(() => expect(loads).toHaveLength(1));
    loads[0]!.release();
    await first;

    failNext = true;
    await expect(m.reloadLocalModel(opts.modelId, 2)).rejects.toThrow("boom");
    expect(await m.embedLocalQuery("b", opts)).toEqual([1]);
  });

  it("rejects an invalid thread count without touching the cache", async () => {
    const m = await import("../src/local-embedder.js");
    await expect(m.reloadLocalModel(opts.modelId, 0)).rejects.toThrow(RangeError);
    expect(m.isLocalModelLoaded(opts.modelId)).toBe(false);
  });

  it("runs the hook before every micro-batch and uses a pipeline reloaded by it", async () => {
    const m = await import("../src/local-embedder.js");
    const seen: number[] = [];
    const run = m.embedLocalBatched(["a", "b", "c"], opts, 1, undefined, {
      initialThreads: 3,
      beforeMicroBatch: async () => {
        seen.push(seen.length);
        if (seen.length === 2) {
          const reload = m.reloadLocalModel(opts.modelId, 1);
          await vi.waitFor(() => expect(loads).toHaveLength(2));
          loads[1]!.release();
          await reload;
        }
      },
    });
    await vi.waitFor(() => expect(loads).toHaveLength(1));
    loads[0]!.release();
    // Batches 1 uses the first pipeline; the reload lands before batch 2, so batches 2 and 3 use the second.
    expect(await run).toEqual([[1], [2], [2]]);
    expect(seen).toEqual([0, 1, 2]);
    expect(m.getLocalModelThreads(opts.modelId)).toBe(1);
  });
});
