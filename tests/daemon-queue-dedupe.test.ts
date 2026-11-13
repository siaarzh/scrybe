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
    // Never starts in this test; teardown stops the queue and rejects it.
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" }).catch(() => {});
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

describe("work the start-up reconcile gave up on", () => {
  const WORK = { projectId: "p", sourceId: "s", branch: "dev", contentRef: "origin/dev", mode: "incremental" as const };

  /** Two automatic re-runs already died; the next start gives up and returns the job id that did. */
  async function giveUp(): Promise<string> {
    const { writeFileSync } = await import("fs");
    const { join } = await import("path");
    writeFileSync(join(process.env["SCRYBE_DATA_DIR"]!, "projects.json"), JSON.stringify([{
      id: "p", description: "", sources: [{ source_id: "s", source_config: { type: "code", root_path: "/nowhere", languages: [] } }],
    }]), "utf8");
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const t = Date.now();
    insertJob({
      job_id: "killer", project_id: "p", source_id: "s", branch: "dev", content_ref: "origin/dev", mode: "incremental",
      status: "running", phase: null, queued_at: t - 10, started_at: t - 10, finished_at: null, error_message: null,
      origin: "daemon", type: "reindex", result: null, requeue_attempt: 2,
    });
    expect(reconcileOrphanedJobs(t).requeueSkipped).toBe(1);
    return "killer";
  }

  it("drops a background request for it and logs one line naming the work", async () => {
    const { initQueue, submitToQueue, enqueue, getPending, getQueueStats } = await import("../src/daemon/queue.js");
    const { listJobRows } = await import("../src/jobs-store.js");
    const pushEvent = vi.fn();
    initQueue({ pushEvent });
    const gaveUp = await giveUp();

    expect(submitToQueue(WORK)).toMatchObject({ jobId: gaveUp, status: "rejected", quarantined: true });
    expect(await enqueue(WORK)).toBe(gaveUp);
    expect(getPending()).toHaveLength(0);
    expect(getQueueStats().active).toBe(0);
    expect(listJobRows()).toHaveLength(1);
    expect(submitToQueue(WORK)).toMatchObject({ quarantined: true });
    const dropped = pushEvent.mock.calls.map((c) => c[0]).filter((e) => e.detail?.dropped);
    expect(dropped).toHaveLength(1);
    expect(dropped[0]).toMatchObject({ event: "watcher.event", projectId: "p", sourceId: "s", branch: "dev" });
    expect(dropped[0].detail).toMatchObject({ contentRef: "origin/dev", quarantinedBy: gaveUp });
  });

  it("lets an on-demand request through", async () => {
    const { initQueue, submitToQueue } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await giveUp();
    const r = submitToQueue({ ...WORK, priority: "on_demand" });
    expect(r.status).not.toBe("rejected");
    expect(r.quarantined).toBeUndefined();
  });

  it("lets a person-started background request through", async () => {
    const { initQueue, submitToQueue } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await giveUp();
    const r = submitToQueue({ ...WORK, manual: true });
    expect(r.status).not.toBe("rejected");
    expect(r.quarantined).toBeUndefined();
  });

  it("tells the caller of enqueue that the request was dropped", async () => {
    const { initQueue, enqueue } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    await giveUp();
    const onDropped = vi.fn();
    await enqueue({ ...WORK, onDropped });
    expect(onDropped).toHaveBeenCalledWith("quarantined", "killer");
  });

  it("lifts after a done run of the same source and branch that read a different git ref", async () => {
    const { initQueue, submitToQueue } = await import("../src/daemon/queue.js");
    const { insertJob, findRequeueQuarantine } = await import("../src/jobs-store.js");
    initQueue({ pushEvent: vi.fn() });
    await giveUp();
    const t = Date.now();
    insertJob({
      job_id: "ok-local", project_id: "p", source_id: "s", branch: "dev", content_ref: null, mode: "incremental",
      status: "done", phase: null, queued_at: t, started_at: t, finished_at: t + 1, error_message: null,
      origin: "cli", type: "reindex", result: null,
    });
    expect(findRequeueQuarantine(WORK)).toBeNull();
    expect(submitToQueue(WORK).status).not.toBe("rejected");
  });

  it("lifts after a done run of the same work, or after six hours", async () => {
    const { initQueue, submitToQueue, stopQueue } = await import("../src/daemon/queue.js");
    const { insertJob, findRequeueQuarantine } = await import("../src/jobs-store.js");
    initQueue({ pushEvent: vi.fn() });
    await giveUp();
    expect(findRequeueQuarantine(WORK)).toBe("killer");
    vi.setSystemTime(Date.now() + 6 * 60 * 60 * 1000 + 1);
    expect(findRequeueQuarantine(WORK)).toBeNull();
    expect(submitToQueue(WORK).status).not.toBe("rejected");
    stopQueue();

    vi.setSystemTime(Date.now() - 6 * 60 * 60 * 1000);
    expect(findRequeueQuarantine(WORK)).toBe("killer");
    const t = Date.now();
    insertJob({
      job_id: "ok", project_id: "p", source_id: "s", branch: "dev", content_ref: "origin/dev", mode: "incremental",
      status: "done", phase: null, queued_at: t, started_at: t, finished_at: t + 1, error_message: null,
      origin: "cli", type: "reindex", result: null,
    });
    expect(findRequeueQuarantine(WORK)).toBeNull();
    expect(submitToQueue(WORK).status).not.toBe("rejected");
  });
});

describe("skipIfActive", () => {
  it("drops the request while a job for the same source and branch is running, whatever ref it reads", async () => {
    const { initQueue, enqueue, getPending } = await import("../src/daemon/queue.js");
    initQueue({ pushEvent: vi.fn() });
    const running = await enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "full" });
    const onDropped = vi.fn();
    expect(await enqueue({ projectId: "p", sourceId: "s", branch: "b", contentRef: "origin/b", mode: "incremental", skipIfActive: true, onDropped })).toBe(running);
    expect(onDropped).toHaveBeenCalledWith("active", running);
    expect(getPending()).toHaveLength(0);
    // Without the flag, or for another branch, the request still queues.
    enqueue({ projectId: "p", sourceId: "s", branch: "other", mode: "incremental", skipIfActive: true }).catch(() => {});
    enqueue({ projectId: "p", sourceId: "s", branch: "b", mode: "incremental" }).catch(() => {});
    expect(getPending()).toHaveLength(2);
  });
});

describe("shutdown drain counts", () => {
  it("leaves paused reindex jobs out of what the drain waits for", async () => {
    const { initQueue, enqueue, getDrainBlockingCounts, getQueueStats } = await import("../src/daemon/queue.js");
    const { getJobStatus } = await import("../src/jobs.js");
    initQueue({ pushEvent: vi.fn() });
    await enqueue({ projectId: "p1", sourceId: "s", mode: "incremental" });
    expect(getDrainBlockingCounts()).toEqual({ active: 1, reindex: 1 });
    vi.mocked(getJobStatus).mockReturnValue({ status: "paused" } as ReturnType<typeof getJobStatus>);
    expect(getQueueStats().active).toBe(1);
    expect(getDrainBlockingCounts()).toEqual({ active: 0, reindex: 0 });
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
