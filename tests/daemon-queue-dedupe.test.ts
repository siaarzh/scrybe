import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

vi.mock("../src/jobs.js", () => ({
  submitJob: vi.fn(),
  submitSourceJob: vi.fn(),
  getJobStatus: vi.fn(),
  cancelJob: vi.fn(),
  cancelAllJobs: vi.fn(),
  deferJobForMemory: vi.fn(() => true),
}));

beforeEach(async () => {
  vi.clearAllMocks();
  vi.useFakeTimers();
  const { getJobStatus, submitSourceJob } = await import("../src/jobs.js");
  // Started jobs stay running, so they stay in the queue's active set.
  vi.mocked(getJobStatus).mockReturnValue({ status: "running" } as ReturnType<typeof getJobStatus>);
  let n = 0;
  vi.mocked(submitSourceJob).mockImplementation(() => `run-${++n}`);
});

afterEach(async () => {
  try {
    const { stopQueue } = await import("../src/daemon/queue.js");
    stopQueue();
  } catch { /* ignore */ }
  vi.useRealTimers();
});

/** Fill the project with a running job so later requests for it stay queued. */
async function startBlocker() {
  const { enqueue } = await import("../src/daemon/queue.js");
  return enqueue({ projectId: "p", sourceId: "other", branch: "b", mode: "incremental" });
}

describe("enqueue dedupe", () => {
  it("returns the existing id for a duplicate incremental while one is queued", async () => {
    const { initQueue, enqueue, getQueueStats } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();

    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" }).catch(() => {});
    const second = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    const { getPending } = await import("../src/daemon/queue.js");
    expect(getPending()).toHaveLength(1);
    expect(second).toBe(getPending()[0]!.jobId);
    expect(getQueueStats().pending).toBe(1);
  });

  it("queues one incremental behind a running one, then merges further requests into it", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    const running = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(running).toBe("run-1");
    // A running pass may already have read files the new request is about, so it must not absorb it.
    void enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(getPending()).toHaveLength(1);
    const queuedId = getPending()[0]!.jobId;
    expect(queuedId).not.toBe(running);
    const third = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(third).toBe(queuedId);
    expect(getPending()).toHaveLength(1);
  });

  it("covers an incremental request with a queued full", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "full" }).catch(() => {});
    const fullId = getPending()[0]!.jobId;
    const inc = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(inc).toBe(fullId);
    expect(getPending()).toHaveLength(1);
  });

  it("enqueues a full request while a full is running", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    const running = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "full" });
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "full" }).catch(() => {});
    expect(getPending()).toHaveLength(1);
    expect(getPending()[0]!.jobId).not.toBe(running);
  });

  it("does not treat a full request as covered by a queued incremental", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" }).catch(() => {});
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "full" }).catch(() => {});
    expect(getPending()).toHaveLength(2);
  });

  it("keeps different branches and sources apart", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();
    enqueue({ projectId: "p", sourceId: "s", branch: "b1", mode: "incremental" }).catch(() => {});
    enqueue({ projectId: "p", sourceId: "s", branch: "b2", mode: "incremental" }).catch(() => {});
    enqueue({ projectId: "p", sourceId: "t", branch: "b1", mode: "incremental" }).catch(() => {});
    expect(getPending()).toHaveLength(3);
  });

  it("keeps requests that read different git refs apart, and merges a missing ref only with another missing one", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();
    enqueue({ projectId: "p", sourceId: "s", branch: "b", contentRef: "origin/b", mode: "incremental" }).catch(() => {});
    enqueue({ projectId: "p", sourceId: "s", branch: "b", contentRef: "refs/mr/1", mode: "incremental" }).catch(() => {});
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" }).catch(() => {});
    expect(getPending()).toHaveLength(3);
    const noRef = getPending()[2]!.jobId;
    expect(await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" })).toBe(noRef);
    expect(getPending()).toHaveLength(3);
  });
});

describe("submitToQueue dedupe", () => {
  it("returns the existing job instead of adding a second one", async () => {
    const { initQueue, submitToQueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();
    const first = submitToQueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(first).toMatchObject({ status: "queued", duplicateOfPending: false });
    const second = submitToQueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(second.jobId).toBe(first.jobId);
    expect(second.duplicateOfPending).toBe(true);
    expect(getPending()).toHaveLength(1);
  });

  it("stores the re-queue attempt on the new job's row", async () => {
    const { initQueue, submitToQueue } = await import("../src/daemon/queue.js");
    const { getJobRow } = await import("../src/jobs-store.js");
    initQueue({ pushEvent: vi.fn() });
    await startBlocker();
    const r = submitToQueue({ projectId: "p", sourceId: "s", branch: "b", mode: "full", requeueAttempt: 2 });
    expect(getJobRow(r.jobId)).toMatchObject({ mode: "full", requeue_attempt: 2 });
  });

  it("still rejects a non-duplicate at the depth cap", async () => {
    process.env["SCRYBE_DAEMON_MAX_QUEUE_DEPTH"] = "1";
    try {
      const { initQueue, submitToQueue, _resetForTests } = await import("../src/daemon/queue.js");
      _resetForTests();
      initQueue({ pushEvent: vi.fn() });
      await startBlocker();
      expect(submitToQueue({ projectId: "p", sourceId: "s", branch: "b1" }).status).toBe("queued");
      expect(submitToQueue({ projectId: "p", sourceId: "s", branch: "b2" }).status).toBe("rejected");
    } finally {
      delete process.env["SCRYBE_DAEMON_MAX_QUEUE_DEPTH"];
    }
  });
});

describe("deferActiveJobForMemory", () => {
  it("frees the active slot and leaves nothing pending", async () => {
    const { initQueue, enqueue, getQueueStats, deferActiveJobForMemory } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    const id = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" });
    expect(getQueueStats()).toMatchObject({ active: 1, pending: 0 });
    expect(deferActiveJobForMemory(id)).toBe(true);
    expect(getQueueStats()).toMatchObject({ active: 0, pending: 0 });
    expect(deferActiveJobForMemory(id)).toBe(false);
  });
});
