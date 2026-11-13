import { describe, it, expect, beforeEach } from "vitest";
import { writeFileSync } from "fs";
import { join } from "path";
import type { JobRow } from "../src/jobs-store.js";
import type { JobState } from "../src/types.js";

const CUTOFF = 1_000_000;

function writeRegistry(): void {
  const dir = process.env["SCRYBE_DATA_DIR"]!;
  writeFileSync(join(dir, "projects.json"), JSON.stringify([{
    id: "live", description: "",
    sources: [{ source_id: "code", source_config: { type: "code", root_path: "/nowhere", languages: [] } }],
  }]), "utf8");
}

function row(job_id: string, over: Partial<JobRow> = {}): JobRow {
  return {
    job_id, project_id: "live", source_id: "code", branch: "main", mode: "incremental", status: "running",
    phase: null, queued_at: CUTOFF - 10, started_at: CUTOFF - 10, finished_at: null, error_message: null,
    origin: "daemon", type: "reindex", result: null, ...over,
  };
}

beforeEach(() => writeRegistry());

describe("paused job status", () => {
  it("survives a crash, then the start-up reconcile closes it and re-enqueues one job", async () => {
    const { insertJob, markJobPaused, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const { closeDB } = await import("../src/branch-state.js");
    insertJob(row("p1", { content_ref: "origin/main" }));
    expect(markJobPaused("p1", "cpu", 123)).toBe(true);
    closeDB(); // the reopened store is what a restarted daemon sees

    expect(getJobRow("p1")).toMatchObject({ status: "paused", pause_reason: "cpu", paused_at: 123 });

    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res).toMatchObject({ interrupted: 1, cancelled: 0 });
    expect(res.requeue).toEqual([
      { projectId: "live", sourceId: "code", branch: "main", contentRef: "origin/main", mode: "incremental", requeueAttempt: 1 },
    ]);
    expect(getJobRow("p1")!.status).toBe("interrupted");
    expect(reconcileOrphanedJobs(CUTOFF).requeue).toEqual([]);
  });

  it("resumes a paused job and refuses to pause one that is not running", async () => {
    const { insertJob, markJobPaused, markJobResumed, getJobRow } = await import("../src/jobs-store.js");
    insertJob(row("p2"));
    insertJob(row("q2", { status: "queued" }));
    expect(markJobPaused("q2", "memory")).toBe(false);
    expect(markJobPaused("p2", "heat")).toBe(true);
    expect(markJobResumed("p2")).toBe(true);
    expect(getJobRow("p2")).toMatchObject({ status: "running", pause_reason: null, paused_at: null });
    expect(markJobResumed("p2")).toBe(false);
  });

  it("re-enqueues a deferred_memory job once and only once", async () => {
    const { insertJob, markJobDeferredMemory, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const { setFullStartedAt, setFullWipedAt } = await import("../src/branch-state.js");
    insertJob(row("d1", { mode: "full" }));
    setFullStartedAt("live", "code", "main");
    setFullWipedAt("live", "code", "main");
    expect(markJobDeferredMemory("d1")).toBe(true);
    expect(getJobRow("d1")).toMatchObject({ status: "deferred_memory", finished_at: null });

    const first = reconcileOrphanedJobs(CUTOFF);
    expect(first.interrupted).toBe(1);
    // A full run that wiped the branch saves hashes per file, so resuming is an incremental pass; a park adds no attempt.
    expect(first.requeue).toEqual([{ projectId: "live", sourceId: "code", branch: "main", mode: "incremental", requeueAttempt: 0 }]);
    expect(getJobRow("d1")!.status).toBe("interrupted");
    expect(getJobRow("d1")!.error_message).toContain("re-queued");

    expect(reconcileOrphanedJobs(CUTOFF)).toMatchObject({ interrupted: 0, requeue: [] });
  });

  it("keeps re-queueing a build parked for memory three times in a row, with its attempt unchanged", async () => {
    const { insertJob, markJobDeferredMemory, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    for (const id of ["park1", "park2", "park3"]) {
      insertJob(row(id, { branch: "big", requeue_attempt: 2 }));
      markJobDeferredMemory(id);
      const res = reconcileOrphanedJobs(CUTOFF);
      expect(res.requeue).toEqual([expect.objectContaining({ branch: "big", requeueAttempt: 2 })]);
      expect(res.requeueSkipped).toBe(0);
      expect(getJobRow(id)!.error_message).toBe("deferred for memory; re-queued after daemon restart");
    }
    // A real interruption still counts.
    insertJob(row("crash", { branch: "big", requeue_attempt: 2 }));
    expect(reconcileOrphanedJobs(CUTOFF)).toMatchObject({ requeue: [], requeueSkipped: 1 });
  });

  it("re-queues nothing for work at the cap, even with a sibling row that has no count", async () => {
    const { insertJob, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("killer", { branch: "dev", content_ref: "origin/dev", requeue_attempt: 2 }));
    // The fetch poller queues the branch again while the re-queued job is running.
    insertJob(row("poller", { branch: "dev", content_ref: "origin/dev", status: "queued", started_at: null, queued_at: CUTOFF - 5 }));

    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.requeue).toEqual([]);
    expect(res.requeueSkipped).toBe(2);
    expect(getJobRow("killer")!.error_message).toContain("not re-queued after repeated interruptions");
    expect(getJobRow("poller")!.error_message).toContain("not re-queued after repeated interruptions");
  });

  it("keeps dead jobs that read different git refs apart", async () => {
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("a", { branch: "x", content_ref: "origin/x", queued_at: CUTOFF - 9 }));
    insertJob(row("b", { branch: "x", content_ref: null, status: "queued", queued_at: CUTOFF - 8 }));
    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.requeue).toEqual([
      { projectId: "live", sourceId: "code", branch: "x", contentRef: "origin/x", mode: "incremental", requeueAttempt: 1 },
      { projectId: "live", sourceId: "code", branch: "x", mode: "incremental", requeueAttempt: 1 },
    ]);
  });

  it("resumes a whole-project full job per source: finished skipped, wiped incremental, the rest full", async () => {
    const dir = process.env["SCRYBE_DATA_DIR"]!;
    const src = (id: string) => ({ source_id: id, source_config: { type: "code", root_path: "/nowhere", languages: [] } });
    writeFileSync(join(dir, "projects.json"), JSON.stringify([{
      id: "live", description: "", sources: ["done", "wiped", "started", "unreached", "stale"].map(src),
    }]), "utf8");
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const { setFullStartedAt, setFullWipedAt, setLastIndexedSha } = await import("../src/branch-state.js");
    insertJob(row("whole", { source_id: null, mode: "full", files_total: 3 } as Partial<JobRow>));
    // Each source's run set and then cleared its marker; "done" finished after the job started.
    setLastIndexedSha("live", "done", "main", "abc", CUTOFF - 5);
    setFullStartedAt("live", "wiped", "main");
    setFullWipedAt("live", "wiped", "main");
    setFullStartedAt("live", "started", "main");
    setLastIndexedSha("live", "stale", "main", "def", CUTOFF - 100);

    const modes = Object.fromEntries((reconcileOrphanedJobs(CUTOFF).requeue ?? []).map((s) => [s.sourceId, s.mode]));
    expect(modes).toEqual({ wiped: "incremental", started: "full", unreached: "full", stale: "full" });
  });

  it("closes a whole-project full request that never started without re-queueing it", async () => {
    const { insertJob, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("refused", { source_id: null, branch: null, mode: "full", status: "queued", started_at: null }));
    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.interrupted).toBe(1);
    expect(res.requeue).toEqual([]);
    expect(getJobRow("refused")).toMatchObject({ status: "interrupted", error_message: "interrupted by daemon restart" });
  });

  it("treats a wipe stamp older than the current full run's start as not wiped", async () => {
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const { getDB, setFullStartedAt, setFullWipedAt } = await import("../src/branch-state.js");
    // An earlier run wiped and died; a binary that does not know the wipe column then started a new full run.
    setFullStartedAt("live", "code", "main", CUTOFF - 100);
    setFullWipedAt("live", "code", "main", CUTOFF - 99);
    getDB().prepare("UPDATE branch_state SET full_started_at=? WHERE project_id='live'").run(CUTOFF - 9);
    insertJob(row("f1", { mode: "full" }));
    expect(reconcileOrphanedJobs(CUTOFF).requeue).toEqual([expect.objectContaining({ branch: "main", mode: "full" })]);
  });

  it("merges rows for the same project, source and branch into one re-enqueue", async () => {
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("m1"));
    insertJob(row("m2", { status: "queued", queued_at: CUTOFF - 20 }));
    insertJob(row("m3", { branch: "dev" }));
    expect(reconcileOrphanedJobs(CUTOFF).requeue).toHaveLength(2);
  });

  it("re-queues each job in its own mode, resuming a full run that wiped its branch as incremental", async () => {
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const { setFullStartedAt, setFullWipedAt } = await import("../src/branch-state.js");
    insertJob(row("f-queued", { mode: "full", status: "queued", branch: "a" }));
    insertJob(row("f-early", { mode: "full", branch: "b" }));
    insertJob(row("f-embedding", { mode: "full", branch: "c" }));
    insertJob(row("inc", { branch: "d" }));
    setFullStartedAt("live", "code", "b");
    setFullStartedAt("live", "code", "c");
    setFullWipedAt("live", "code", "c");

    const modes = Object.fromEntries((reconcileOrphanedJobs(CUTOFF).requeue ?? []).map((s) => [s.branch, s.mode]));
    expect(modes).toEqual({ a: "full", b: "full", c: "incremental", d: "incremental" });
  });

  it("stops re-queueing work after two automatic re-runs", async () => {
    const { insertJob, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("first", { requeue_attempt: null }));
    insertJob(row("second", { branch: "two", requeue_attempt: 1 }));
    insertJob(row("third", { branch: "three", requeue_attempt: 2 }));

    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.requeue).toEqual([
      expect.objectContaining({ branch: "main", requeueAttempt: 1 }),
      expect.objectContaining({ branch: "two", requeueAttempt: 2 }),
    ]);
    expect(res.requeueSkipped).toBe(1);
    expect(getJobRow("third")).toMatchObject({ status: "interrupted" });
    expect(getJobRow("third")!.error_message).toContain("not re-queued after repeated interruptions");
    expect(getJobRow("second")!.error_message).toBe("interrupted by daemon restart");
  });

  it("closes a job run by a separate CLI or MCP process without re-queueing it", async () => {
    const { insertJob, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("cli-run", { origin: "cli" }));
    insertJob(row("mcp-run", { origin: "mcp", branch: "dev" }));

    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.interrupted).toBe(2);
    expect(res.requeue).toEqual([]);
    expect(getJobRow("cli-run")!.status).toBe("interrupted");
    expect(getJobRow("mcp-run")!.status).toBe("interrupted");
  });

  it("cancels, and does not re-enqueue, a job whose project or source is gone", async () => {
    const { insertJob, markJobDeferredMemory, getJobRow, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    insertJob(row("g1", { project_id: "gone", status: "paused", pause_reason: "cpu" } as Partial<JobRow>));
    insertJob(row("g2", { project_id: "gone" }));
    markJobDeferredMemory("g2");
    insertJob(row("s1", { source_id: "removed-source" }));

    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.cancelled).toBe(2);
    expect(getJobRow("g1")!.status).toBe("cancelled");
    expect(getJobRow("g2")!.status).toBe("cancelled");
    expect(res.requeue).toEqual([]);
    expect(getJobRow("s1")!.status).toBe("interrupted");
  });

  it("reports the re-enqueue in the jobs.reconciled event", async () => {
    const { reconcileJobsAtStartup } = await import("../src/daemon/main.js");
    const emitted: Array<{ event: string; detail?: Record<string, unknown> }> = [];
    const requeued: unknown[] = [];
    reconcileJobsAtStartup(
      { outcome: "acquired", acquiredAtMs: 5 },
      (e) => emitted.push(e),
      () => ({
        interrupted: 3, cancelled: 0, sampleJobIds: ["a", "b", "c"],
        requeue: [
          { projectId: "live", mode: "incremental", requeueAttempt: 1 },
          { projectId: "other", sourceId: "s", mode: "full", requeueAttempt: 2 },
        ],
        requeueSkipped: 1,
      }),
      (spec) => { requeued.push(spec); return `new-${requeued.length}`; },
    );
    expect(requeued).toHaveLength(2);
    expect(requeued[1]).toMatchObject({ mode: "full", requeueAttempt: 2 });
    expect(emitted[0]!.detail).toMatchObject({ interrupted: 3, requeued: 2, requeuedJobIds: ["new-1", "new-2"], requeueSkipped: 1 });
  });

  it("shows paused and its reason in reindex_status and list_jobs", async () => {
    const { insertJob, markJobPaused } = await import("../src/jobs-store.js");
    const { reindexStatusTool, listJobsTool } = await import("../src/tools/reindex.js");
    insertJob(row("v1"));
    markJobPaused("v1", "memory", 777);

    const status = await reindexStatusTool.handler({ job_id: "v1" });
    expect(status).toMatchObject({ status: "paused", pause_reason: "memory", paused_at: 777 });

    const { jobs } = (await listJobsTool.handler({ status: "paused" })) as { jobs: JobState[] };
    expect(jobs).toHaveLength(1);
    expect(jobs[0]).toMatchObject({ job_id: "v1", status: "paused", pause_reason: "memory" });
    expect(listJobsTool.formatCli!({ jobs, count: 1 })).toContain("paused (memory)");
  });
});
