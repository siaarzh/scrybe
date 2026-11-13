import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

vi.mock("../src/jobs.js", () => ({
  submitJob: vi.fn(),
  submitSourceJob: vi.fn(() => "job-1"),
  getJobStatus: vi.fn(),
  cancelJob: vi.fn(),
  cancelAllJobs: vi.fn(),
  deferJobForMemory: vi.fn(() => true),
}));

beforeEach(() => {
  vi.useFakeTimers();
  process.env["SCRYBE_DAEMON_IDLE_GRACE_MS"] = "200";
  process.env["SCRYBE_DAEMON_NO_CLIENT_TIMEOUT_MS"] = "300";
  delete process.env["SCRYBE_DAEMON_KEEP_ALIVE"];
});

afterEach(async () => {
  try {
    const { stopQueue } = await import("../src/daemon/queue.js");
    stopQueue();
  } catch { /* ignore */ }
  vi.useRealTimers();
  delete process.env["SCRYBE_DAEMON_IDLE_GRACE_MS"];
  delete process.env["SCRYBE_DAEMON_NO_CLIENT_TIMEOUT_MS"];
});

describe("a paused job still counts as active work", () => {
  it("stays in the queue's active set and holds the no-client and grace timers", async () => {
    const { getJobStatus } = await import("../src/jobs.js");
    vi.mocked(getJobStatus).mockReturnValue({ status: "paused" } as ReturnType<typeof getJobStatus>);

    const { initQueue, enqueue, getActiveReindexCount, getQueueStats } = await import("../src/daemon/queue.js");
    const { LifecycleManager } = await import("../src/daemon/lifecycle.js");
    initQueue({ pushEvent: vi.fn() });
    await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });

    // The queue's poll tick runs; a paused job must not be treated as finished.
    await vi.advanceTimersByTimeAsync(1000);
    expect(getActiveReindexCount()).toBe(1);
    expect(getQueueStats().active).toBe(1);

    const lc = new LifecycleManager({ getActiveReindexCount });
    const shutdown = vi.fn();
    lc.on("shutdown", shutdown);
    lc.start();

    // No client ever registers: without the active job this fires at 300 ms.
    vi.advanceTimersByTime(2000);
    expect(shutdown).not.toHaveBeenCalled();

    lc.registerOrUpdate({ clientId: "c1", pid: 1 });
    lc.unregister("c1");
    vi.advanceTimersByTime(2000);
    expect(shutdown).not.toHaveBeenCalled();

    // Once the job is no longer paused or running, the timers can fire again.
    vi.mocked(getJobStatus).mockReturnValue({ status: "done", finished_at: 1, started_at: 0 } as ReturnType<typeof getJobStatus>);
    await vi.advanceTimersByTimeAsync(1000);
    expect(getActiveReindexCount()).toBe(0);
    vi.advanceTimersByTime(1000);
    expect(shutdown).toHaveBeenCalledWith("grace");
    lc.stop();
  });
});
