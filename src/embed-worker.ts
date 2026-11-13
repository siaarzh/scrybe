/**
 * Worker thread that runs the local model's indexing inference, so the main event loop stays free for search.
 * Handles one request at a time; the main thread's client serialises them.
 */
import { readlinkSync } from "fs";
import { setPriority } from "os";
import { parentPort, workerData } from "worker_threads";

export interface EmbedWorkerData {
  lowPriority: boolean;
}

export type EmbedWorkerRequest =
  | { type: "load"; id: number; modelId: string; threads?: number }
  | { type: "run"; id: number; modelId: string; texts: string[]; threads?: number }
  | { type: "reload"; id: number; modelId: string; threads: number };

export type EmbedWorkerReply =
  | { type: "ready"; tid: number | null; lowered: boolean }
  | { type: "progress"; id: number; percent: number }
  | { type: "loaded"; id: number; maxSeqTokens: number; tokenizerTruncates: boolean; threads: number | undefined }
  | { type: "vectors"; id: number; data: Float32Array; dims: number; threads: number | undefined }
  | { type: "reloaded"; id: number; threads: number | undefined }
  | { type: "error"; id: number; message: string; errorType?: string };

function ownTid(): number | null {
  try {
    return Number(readlinkSync("/proc/thread-self").split("/").pop());
  } catch {
    return null;
  }
}

async function main(): Promise<void> {
  const port = parentPort;
  if (!port) throw new Error("embed-worker must run in a worker thread");
  const { lowPriority } = workerData as EmbedWorkerData;
  const tid = process.platform === "linux" ? ownTid() : null;
  let lowered = false;
  // Lower this thread before the model loads so the inference threads it creates inherit the priority.
  if (lowPriority && tid !== null) {
    try {
      setPriority(tid, 19);
      lowered = true;
    } catch (err) {
      console.error(`[scrybe] could not lower the embed worker's priority: ${err instanceof Error ? err.message : String(err)}`);
    }
  }
  const embedder = await import("./local-embedder.js");
  const post = (msg: EmbedWorkerReply, transfer?: ArrayBuffer[]): void => {
    if (transfer) port.postMessage(msg, transfer);
    else port.postMessage(msg);
  };

  port.on("message", async (req: EmbedWorkerRequest) => {
    try {
      if (req.type === "load") {
        const info = await embedder.loadLocalModel(req.modelId, (p) => post({ type: "progress", id: req.id, percent: p.percent }), req.threads);
        post({ type: "loaded", id: req.id, ...info });
      } else if (req.type === "run") {
        const { data, dims } = await embedder.runLocalModel(req.modelId, req.texts, req.threads);
        const threads = embedder.getLocalModelThreads(req.modelId);
        post({ type: "vectors", id: req.id, data, dims, threads }, [data.buffer as ArrayBuffer]);
      } else {
        await embedder.reloadLocalModel(req.modelId, req.threads);
        post({ type: "reloaded", id: req.id, threads: embedder.getLocalModelThreads(req.modelId) });
      }
    } catch (err) {
      post({
        type: "error",
        id: req.id,
        message: err instanceof Error ? err.message : String(err),
        ...(typeof (err as { error_type?: unknown })?.error_type === "string" && { errorType: (err as { error_type: string }).error_type }),
      });
    }
  });
  post({ type: "ready", tid, lowered });
}

void main();
