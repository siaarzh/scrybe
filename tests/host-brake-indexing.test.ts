import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DEFAULT_BRAKE_CONFIG, HostBrake, ThreadBudget, type BrakeReaders } from "../src/host-brake.js";
import { createBrakeGate } from "../src/brake-gate.js";

const GB = 1024 * 1024 * 1024;
const MB = 1024 * 1024;

const h = vi.hoisted(() => ({ impl: null as null | ((args: any[]) => Promise<any>) }));
vi.mock("../src/indexer.js", () => ({
  indexSource: (...args: any[]) => h.impl!(args),
  indexProject: vi.fn(),
}));

let signalsPath = "";
const setSignals = (s: Record<string, number>): void => writeFileSync(signalsPath, JSON.stringify(s));
const result = { files_scanned: 0, chunks_prepared: 0, files_reindexed: 0, files_removed: 0 };

/** An indexSource stand-in that goes through the gate before each of `n` batches, like the real indexer. */
function batches(n: number, onBatch?: (i: number) => void | Promise<void>) {
  return async ([, , , opts]: any[]) => {
    // The real indexer scans before its first batch, by which time the queue has registered the job.
    await new Promise((r) => setImmediate(r));
    for (let i = 0; i < n; i++) {
      await opts.gate?.beforeBatch(opts.signal);
      await onBatch?.(i);
    }
    return result;
  };
}

beforeEach(() => {
  signalsPath = join(mkdtempSync(join(tmpdir(), "brake-sig-")), "signals.json");
  setSignals({ freeBytes: 8 * GB });
  process.env["SCRYBE_HOST_BRAKE"] = "1";
  process.env["SCRYBE_HOST_BRAKE_TEST_SIGNALS"] = signalsPath;
  delete process.env["SCRYBE_INDEX_THREADS"];
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
});

afterEach(async () => {
  vi.useRealTimers();
  delete process.env["SCRYBE_HOST_BRAKE_TEST_SIGNALS"];
  h.impl = null;
  try {
    const { _resetForTests } = await import("../src/daemon/queue.js");
    _resetForTests();
  } catch { /* queue not loaded in this test */ }
  const { setJobParkHandler } = await import("../src/jobs.js");
  setJobParkHandler(undefined);
});

describe("a job pauses and resumes with the host", () => {
  it("shows paused with its reason, then runs again and finishes", async () => {
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    const { getJobRow } = await import("../src/jobs-store.js");
    let done = 0;
    h.impl = batches(2, () => { done++; });
    setSignals({ freeBytes: 0.5 * GB });

    const id = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(getJobStatus(id)?.status).toBe("paused"));
    expect(getJobStatus(id)).toMatchObject({ status: "paused", pause_reason: "memory" });
    expect(getJobRow(id)).toMatchObject({ status: "paused", pause_reason: "memory" });
    expect(done).toBe(0);

    setSignals({ freeBytes: 8 * GB });
    await vi.advanceTimersByTimeAsync(45_000);
    await vi.waitFor(() => expect(getJobStatus(id)?.status).toBe("done"));
    expect(done).toBe(2);
    expect(getJobRow(id)).toMatchObject({ status: "done", pause_reason: null });
  });

  it("ends promptly as cancelled when cancelled during a pause", async () => {
    const { submitSourceJob, getJobStatus, cancelJob } = await import("../src/jobs.js");
    h.impl = batches(2);
    setSignals({ freeBytes: 0.5 * GB });

    const id = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(getJobStatus(id)?.status).toBe("paused"));
    expect(cancelJob(id)).toBe(true);
    // No clock advance: the wait must wake on the abort, not on its next 5 s check.
    await vi.waitFor(() => expect(getJobStatus(id)?.status).toBe("cancelled"), { timeout: 1000 });
  });

  it("never pauses when the brake is off", async () => {
    process.env["SCRYBE_HOST_BRAKE"] = "0";
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    h.impl = batches(2);
    setSignals({ freeBytes: 0 });
    const id = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitFor(() => expect(getJobStatus(id)?.status).toBe("done"));
  });

  it("never pauses a run started with brake: false", async () => {
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    h.impl = batches(2);
    setSignals({ freeBytes: 0 });
    const id = submitSourceJob("p", "s", "incremental", undefined, undefined, undefined, { brake: false }) as string;
    await vi.waitFor(() => expect(getJobStatus(id)?.status).toBe("done"));
  });
});

describe("own memory parks the job", () => {
  async function startParkable(uptimeMs: number) {
    setSignals({ freeBytes: 8 * GB, rssBytes: 3000 * MB, uptimeMs });
    const jobs = await import("../src/jobs.js");
    const queue = await import("../src/daemon/queue.js");
    queue.initQueue({ pushEvent: vi.fn() });
    jobs.setJobParkHandler({ park: queue.deferActiveJobForMemory, thresholdBytes: 2304 * MB });
    return { jobs, queue };
  }

  it("defers the job and frees its queue slot", async () => {
    const { jobs, queue } = await startParkable(11 * 60_000);
    const { getJobRow } = await import("../src/jobs-store.js");
    let done = 0;
    h.impl = batches(3, () => { done++; });

    const id = await queue.enqueue({ projectId: "p", sourceId: "s", mode: "incremental" });
    await vi.waitFor(() => expect(jobs.getJobStatus(id)?.status).toBe("deferred_memory"));
    expect(getJobRow(id)).toMatchObject({ status: "deferred_memory", finished_at: null });
    expect(queue.getQueueStats().active).toBe(0);
    expect(done).toBe(0);
  });

  it("does not park in the first 10 minutes of uptime", async () => {
    const { jobs, queue } = await startParkable(2 * 60_000);
    h.impl = batches(3);
    const id = await queue.enqueue({ projectId: "p", sourceId: "s", mode: "incremental" });
    await vi.waitFor(() => expect(jobs.getJobStatus(id)?.status).toBe("done"));
  });

  it("does not park below the threshold", async () => {
    const { jobs, queue } = await startParkable(11 * 60_000);
    setSignals({ freeBytes: 8 * GB, rssBytes: 1400 * MB, uptimeMs: 11 * 60_000 });
    h.impl = batches(3);
    const id = await queue.enqueue({ projectId: "p", sourceId: "s", mode: "incremental" });
    await vi.waitFor(() => expect(jobs.getJobStatus(id)?.status).toBe("done"));
  });
});

describe("on-demand versus background", () => {
  it("defaults to background and carries on_demand through the queue", async () => {
    const jobs = await import("../src/jobs.js");
    const queue = await import("../src/daemon/queue.js");
    queue.initQueue({ pushEvent: vi.fn() });
    h.impl = batches(1);
    const a = await queue.enqueue({ projectId: "p1", sourceId: "s", mode: "incremental" });
    const b = await queue.enqueue({ projectId: "p2", sourceId: "s", mode: "incremental", priority: "on_demand" });
    expect((jobs.getJobStatus(a) as any).priority).toBe("background");
    expect((jobs.getJobStatus(b) as any).priority).toBe("on_demand");
  });

  it("upgrades a queued background job that an on-demand request folds into", async () => {
    const jobs = await import("../src/jobs.js");
    const queue = await import("../src/daemon/queue.js");
    queue.initQueue({ pushEvent: vi.fn() });
    let release!: () => void;
    const gateOpen = new Promise<void>((r) => { release = r; });
    h.impl = async ([, sid]: any[]) => { if (sid === "blocker") await gateOpen; return result; };

    await queue.enqueue({ projectId: "p", sourceId: "blocker", mode: "incremental" });
    const queued = queue.enqueue({ projectId: "p", sourceId: "s", mode: "incremental" });
    await vi.waitFor(() => expect(queue.getQueueStats().pending).toBe(1));
    const folded = await queue.enqueue({ projectId: "p", sourceId: "s", mode: "incremental", priority: "on_demand" });
    expect(queue.getQueueStats().pending).toBe(1);

    release();
    const id = await queued;
    expect(folded).toBe(id);
    expect((jobs.getJobStatus(id) as any).priority).toBe("on_demand");
  });
});

describe("thread budget through the gate", () => {
  function fakeBrake(cores: number) {
    const s = { t: 1_000_000, host: 0, proc: 0 };
    const readers: BrakeReaders = {
      nowMs: () => s.t, cores: () => cores, hostBusyMs: () => s.host, processCpuMs: () => s.proc,
      freeBytes: () => 8 * GB, totalBytes: () => 16 * GB, tempC: () => undefined, rssBytes: () => 100 * MB, uptimeMs: () => 0,
    };
    const brake = new HostBrake(readers, DEFAULT_BRAKE_CONFIG);
    const advance = (ms: number, others: number): void => {
      for (let i = 0; i < ms / 5000; i++) { s.t += 5000; s.host += others * 5000; brake.check(); }
    };
    return { brake, advance };
  }

  it("reloads the local model once when the budget changes, after the hold, and never for a cloud provider", async () => {
    const { brake, advance } = fakeBrake(16);
    let loadedThreads: number | undefined = 8;
    const reloadThreads = vi.fn(async (_m: string, n: number) => { loadedThreads = n; });
    const gate = createBrakeGate({
      brake,
      budget: new ThreadBudget({ cores: 16, priority: "background" }),
      hooks: { pause: vi.fn(), resume: vi.fn(), loadedThreads: () => ({ loaded: true, threads: loadedThreads }), reloadThreads },
    });
    advance(5_000, 0);
    await gate.beforeBatch(undefined, "m");

    // 9 of 16 cores busy elsewhere is 56%: still running, with 7 left, so the budget becomes 7 once that holds.
    const others = 9;
    advance(35_000, others);
    await gate.beforeBatch(undefined, "m");
    expect(reloadThreads).not.toHaveBeenCalled();
    advance(65_000, others);
    await gate.beforeBatch(undefined, "m");
    expect(reloadThreads).toHaveBeenCalledTimes(1);
    expect(reloadThreads).toHaveBeenCalledWith("m", 7);
    await gate.beforeBatch(undefined, "m");
    expect(reloadThreads).toHaveBeenCalledTimes(1);

    // Cloud call (no model id): no reload, whatever the load.
    advance(65_000, 0);
    await gate.beforeBatch(undefined, undefined);
    expect(reloadThreads).toHaveBeenCalledTimes(1);
  });

  it("does not reload a model that is not loaded yet", async () => {
    const { brake, advance } = fakeBrake(4);
    const reloadThreads = vi.fn(async () => {});
    const gate = createBrakeGate({
      brake,
      budget: new ThreadBudget({ cores: 4, priority: "on_demand" }),
      hooks: { pause: vi.fn(), resume: vi.fn(), loadedThreads: () => ({ loaded: false, threads: undefined }), reloadThreads },
    });
    advance(5_000, 0);
    await gate.beforeBatch(undefined, "m");
    expect(reloadThreads).not.toHaveBeenCalled();
    expect(gate.initialThreads()).toBe(4);
  });
});
