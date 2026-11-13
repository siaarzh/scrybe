// Opt-in load test (SCRYBE_RUN_LOAD_TEST=1): spins 4 busy-loop processes for about 15 s. Build first; the worker runs from dist/.
import { describe, expect, it } from "vitest";
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import type { EmbeddingConfig } from "../src/types.js";

const modelId = "Xenova/all-MiniLM-L6-v2";
const cacheDir = process.env.SCRYBE_TEST_MODEL_CACHE ?? "";
const modelPath = join(cacheDir, modelId, "onnx", "model_quantized.onnx");
const localConfig = { provider_type: "local", model: modelId, dimensions: 384 } as EmbeddingConfig;
const longTexts = Array.from({ length: 64 }, (_, i) => `export function step${i}(rows) { return rows.filter((r) => r.id % ${i + 2} === 0); }\n`.repeat(30));
const LOAD_MS = 15_000;

describe.skipIf(!process.env.SCRYBE_RUN_LOAD_TEST || process.platform !== "linux" || !existsSync(modelPath))("embed worker under CPU load", () => {
  it("keeps query embedding under 500 ms while indexing with 4 busy processes running", async () => {
    process.env["SCRYBE_MODEL_CACHE_DIR"] = cacheDir;
    process.env["SCRYBE_EMBED_WORKER"] = "1";
    const { embedBatched, embedQuery } = await import("../src/embedder.js");
    const { shutdownEmbedWorker } = await import("../src/embed-worker-client.js");
    const hogs: ChildProcess[] = [];
    try {
      await embedQuery("warm up the query session", localConfig);
      await embedBatched(["warm up the worker"], localConfig, 64, 0, undefined, undefined, { initialThreads: 4, lowPriority: true });

      for (let i = 0; i < 4; i++) {
        hogs.push(spawn(process.execPath, ["-e", "const e=Date.now()+25000;let x=0;while(Date.now()<e){x++}"], { stdio: "ignore" }));
      }
      const end = Date.now() + LOAD_MS;
      let microBatches = 0;
      const indexing = (async () => {
        while (Date.now() < end) {
          await embedBatched(longTexts, localConfig, 64, 0, undefined, undefined, {
            lowPriority: true,
            beforeMicroBatch: async () => {
              if (Date.now() >= end) throw new Error("STOP");
              microBatches++;
            },
          }).catch((err: Error) => { if (err.message !== "STOP") throw err; });
        }
      })();

      const latencies: number[] = [];
      await new Promise((r) => setTimeout(r, 1_000));
      while (Date.now() < end - 500) {
        const t0 = performance.now();
        await embedQuery("where does the daemon decide to restart on memory", localConfig);
        latencies.push(performance.now() - t0);
        await new Promise((r) => setTimeout(r, 500));
      }
      await indexing;

      const sorted = [...latencies].sort((a, b) => a - b);
      const summary = {
        queries: latencies.length,
        meanMs: Math.round(latencies.reduce((a, b) => a + b, 0) / latencies.length),
        p50Ms: Math.round(sorted[Math.floor(sorted.length / 2)]!),
        maxMs: Math.round(sorted[sorted.length - 1]!),
        indexingMicroBatches: microBatches,
      };
      console.log(`embed-worker load test: ${JSON.stringify(summary)}`);
      expect(microBatches).toBeGreaterThan(0);
      expect(summary.maxMs).toBeLessThan(500);
    } finally {
      for (const h of hogs) h.kill("SIGKILL");
      await shutdownEmbedWorker();
    }
  }, 60_000);
});
