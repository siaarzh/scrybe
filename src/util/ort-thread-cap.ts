import { AsyncLocalStorage } from "node:async_hooks";
import { statSync } from "node:fs";
import { join } from "node:path";
import type { InferenceSession } from "onnxruntime-node";
import { resolveModelCacheDir } from "./transformers-loader.js";

interface ThreadCapContext {
  modelId: string;
  threads: number;
  applied: boolean;
}

const context = new AsyncLocalStorage<ThreadCapContext>();
let installed: Promise<void> | undefined;
let warnedUnmatched = false;
let warnedInvalid = false;

export function resolveIndexThreads(defaultN: number): number {
  const raw = process.env.SCRYBE_INDEX_THREADS;
  if (raw === undefined) return defaultN;
  const parsed = Number(raw);
  if (/^[1-9]\d*$/.test(raw) && Number.isSafeInteger(parsed)) return parsed;
  if (!warnedInvalid) {
    console.error(`Invalid SCRYBE_INDEX_THREADS value ${JSON.stringify(raw)}; using default`);
    warnedInvalid = true;
  }
  return defaultN;
}

export async function withThreadCap<T>(modelId: string, threads: number, fn: () => Promise<T>): Promise<{ value: T; applied: boolean }> {
  const state: ThreadCapContext = { modelId, threads, applied: false };
  const value = await context.run(state, fn);
  return { value, applied: state.applied };
}

export function installOrtThreadCap(): Promise<void> {
  installed ??= patchOrt();
  return installed;
}

async function patchOrt(): Promise<void> {
  // Loaded lazily so commands that never embed locally don't load the native addon.
  const mod = await import("onnxruntime-node");
  const ort = (mod as unknown as { default?: typeof mod }).default ?? mod;
  const original = ort.InferenceSession.create.bind(ort.InferenceSession);
  ort.InferenceSession.create = ((...args: Parameters<typeof ort.InferenceSession.create>) => {
    const state = context.getStore();
    if (!state || state.threads < 1) return original(...args);

    const buffer = args[0];
    if (buffer instanceof Uint8Array) {
      for (const name of ["model_quantized.onnx", "model.onnx"]) {
        const path = join(resolveModelCacheDir(), state.modelId, "onnx", name);
        let matches = false;
        try {
          matches = statSync(path).size === buffer.byteLength;
        } catch {
          continue;
        }
        if (!matches) continue;
        const opts = args[1] as InferenceSession.SessionOptions | undefined;
        // ORT ignores session options on buffer loads, so use the matching cached file path.
        const next = {
          ...opts,
          executionProviders: (opts?.executionProviders ?? ["cpu"]).filter((provider) => provider !== "wasm"),
          intraOpNumThreads: state.threads,
          interOpNumThreads: 1,
        };
        return original(path, next).then((session) => {
          state.applied = true;
          return session;
        });
      }
    }
    if (!warnedUnmatched) {
      console.error(`Could not apply local model thread cap for ${state.modelId}: matching cached ONNX file not found`);
      warnedUnmatched = true;
    }
    return original(...args);
  }) as typeof ort.InferenceSession.create;
}
