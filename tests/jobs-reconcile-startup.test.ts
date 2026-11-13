import { describe, it, expect, vi } from "vitest";
import { mkdirSync, writeFileSync } from "fs";
import { join } from "path";

const CUTOFF = 1_000_000;

describe("reconcileOrphanedJobs", () => {
  it("marks pre-cutoff pending jobs, leaves later ones, and is idempotent", async () => {
    const dir = process.env["SCRYBE_DATA_DIR"]!;
    mkdirSync(dir, { recursive: true });
    writeFileSync(
      join(dir, "projects.json"),
      JSON.stringify([{ id: "live", description: "", sources: [] }]),
      "utf8"
    );

    const { insertJob, reconcileOrphanedJobs, listJobRows } = await import("../src/jobs-store.js");
    const mk = (job_id: string, project_id: string, status: "queued" | "running", queued_at: number) =>
      insertJob({
        job_id, project_id, source_id: null, branch: null, mode: "incremental", status,
        phase: null, queued_at, started_at: null, finished_at: null, error_message: null,
        origin: "daemon", type: "reindex", result: null,
      });

    mk("live-run-old", "live", "running", CUTOFF - 10);
    mk("live-q-old", "live", "queued", CUTOFF - 20);
    mk("gone-run-old", "gone", "running", CUTOFF - 30);
    mk("gone-q-old", "gone", "queued", CUTOFF - 40);
    mk("all-run-old", "*", "running", CUTOFF - 50);
    mk("live-run-new", "live", "running", CUTOFF + 10);
    mk("live-q-new", "live", "queued", CUTOFF + 20);
    mk("gone-q-new", "gone", "queued", CUTOFF + 30);

    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res.interrupted).toBe(3);
    expect(res.cancelled).toBe(2);
    expect(res.sampleJobIds.sort()).toEqual(["all-run-old", "gone-q-old", "gone-run-old", "live-q-old", "live-run-old"]);

    const byId = new Map(listJobRows({ limit: 50 }).map((j) => [j.job_id, j]));
    for (const id of ["live-run-old", "live-q-old", "all-run-old"]) {
      expect(byId.get(id)!.status).toBe("interrupted");
      expect(byId.get(id)!.error_message).toBe("interrupted by daemon restart");
      expect(byId.get(id)!.finished_at).not.toBeNull();
    }
    for (const id of ["gone-run-old", "gone-q-old"]) {
      expect(byId.get(id)!.status).toBe("cancelled");
      expect(byId.get(id)!.error_message).toContain("zombie cleanup");
    }
    expect(byId.get("live-run-new")!.status).toBe("running");
    expect(byId.get("live-q-new")!.status).toBe("queued");
    expect(byId.get("gone-q-new")!.status).toBe("queued");

    expect(res.requeue).toEqual([{ projectId: "live", mode: "incremental", requeueAttempt: 1 }]);
    expect(reconcileOrphanedJobs(CUTOFF)).toEqual({ interrupted: 0, cancelled: 0, sampleJobIds: [], requeue: [], requeueSkipped: 0 });
  });
});

describe("reconcileOrphanedJobs with an unreadable registry", () => {
  it("interrupts instead of cancelling everything as removed", async () => {
    const dir = process.env["SCRYBE_DATA_DIR"]!;
    writeFileSync(join(dir, "projects.json"), "{ not json", "utf8");
    const { insertJob, reconcileOrphanedJobs, getJobRow } = await import("../src/jobs-store.js");
    insertJob({
      job_id: "unreadable-old", project_id: "live", source_id: null, branch: null, mode: "incremental", status: "running",
      phase: null, queued_at: CUTOFF - 5, started_at: null, finished_at: null, error_message: null,
      origin: "daemon", type: "reindex", result: null,
    });
    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res).toMatchObject({ interrupted: 1, cancelled: 0 });
    expect(getJobRow("unreadable-old")!.status).toBe("interrupted");
  });
});

describe("reconcileOrphanedJobs while another process holds the write lock", () => {
  it("waits for it instead of failing at once", async () => {
    const dir = process.env["SCRYBE_DATA_DIR"]!;
    writeFileSync(join(dir, "projects.json"), JSON.stringify([{ id: "live", description: "", sources: [] }]), "utf8");
    const { insertJob, reconcileOrphanedJobs, getJobRow } = await import("../src/jobs-store.js");
    insertJob({
      job_id: "busy-old", project_id: "live", source_id: null, branch: null, mode: "incremental", status: "running",
      phase: null, queued_at: CUTOFF - 5, started_at: null, finished_at: null, error_message: null,
      origin: "daemon", type: "reindex", result: null,
    });
    const { spawn } = await import("child_process");
    const holderSrc = `const { DatabaseSync } = require("node:sqlite"); const db = new DatabaseSync(process.argv[1]);` +
      ` db.exec("BEGIN IMMEDIATE"); process.stdout.write("HELD"); setTimeout(() => { db.exec("COMMIT"); process.exit(0); }, 1200);`;
    const holder = spawn(process.execPath, ["-e", holderSrc, join(dir, "branch-tags.db")], { stdio: ["ignore", "pipe", "ignore"] });
    await new Promise<void>((resolve) => holder.stdout!.on("data", (b) => { if (String(b).includes("HELD")) resolve(); }));

    const t0 = Date.now();
    const res = reconcileOrphanedJobs(CUTOFF);
    const waited = Date.now() - t0;

    expect(res.interrupted).toBe(1);
    expect(getJobRow("busy-old")!.status).toBe("interrupted");
    expect(waited).toBeGreaterThan(500);
  }, 20_000);
});

describe("reconcileOrphanedJobs with a valid but empty registry", () => {
  it("cancels rows for projects that are no longer registered", async () => {
    const dir = process.env["SCRYBE_DATA_DIR"]!;
    writeFileSync(join(dir, "projects.json"), "[]", "utf8");
    const { insertJob, reconcileOrphanedJobs, getJobRow } = await import("../src/jobs-store.js");
    insertJob({
      job_id: "empty-reg-old", project_id: "gone", source_id: null, branch: null, mode: "incremental", status: "queued",
      phase: null, queued_at: CUTOFF - 5, started_at: null, finished_at: null, error_message: null,
      origin: "daemon", type: "reindex", result: null,
    });
    const res = reconcileOrphanedJobs(CUTOFF);
    expect(res).toMatchObject({ interrupted: 0, cancelled: 1 });
    expect(getJobRow("empty-reg-old")!.status).toBe("cancelled");
  });
});

describe("POST /kick for work the reconcile gave up on", () => {
  it("reports a background kick as quarantined and lets a person-started one through", async () => {
    const dir = process.env["SCRYBE_DATA_DIR"]!;
    writeFileSync(join(dir, "projects.json"), JSON.stringify([{
      id: "p", description: "", sources: [{ source_id: "s", source_config: { type: "code", root_path: "/nowhere", languages: [] } }],
    }]), "utf8");
    const { insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");
    const t = Date.now();
    insertJob({
      job_id: "killer", project_id: "p", source_id: "s", branch: "dev", mode: "incremental", status: "running",
      phase: null, queued_at: t - 10, started_at: t - 10, finished_at: null, error_message: null,
      origin: "daemon", type: "reindex", result: null, requeue_attempt: 2,
    });
    expect(reconcileOrphanedJobs(t).requeueSkipped).toBe(1);

    const { initQueue, stopQueue } = await import("../src/daemon/queue.js");
    const { kickHandler } = await import("../src/daemon/main.js");
    initQueue({ pushEvent: () => {} });
    try {
      const hook = await kickHandler({ projectId: "p", sourceId: "s", branch: "dev" });
      expect(hook.jobs[0]).toMatchObject({ jobId: "killer", status: "rejected", quarantined: true });
      const person = await kickHandler({ projectId: "p", sourceId: "s", branch: "dev", manual: true });
      expect(person.jobs[0]!.status).not.toBe("rejected");
      expect(person.jobs[0]).not.toHaveProperty("quarantined");
    } finally {
      stopQueue();
    }
  });
});

describe("job pruning", () => {
  it("runs at once and then on every interval", async () => {
    vi.useFakeTimers();
    try {
      const { scheduleJobPrune } = await import("../src/daemon/main.js");
      const prune = vi.fn();
      const stop = scheduleJobPrune(prune, 1000);
      expect(prune).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(2500);
      expect(prune).toHaveBeenCalledTimes(3);
      stop();
      vi.advanceTimersByTime(5000);
      expect(prune).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a recent row the quarantine reads and drops old finished rows", async () => {
    const { insertJob, pruneOldJobs, getJobRow } = await import("../src/jobs-store.js");
    const now = Date.now();
    const day = 24 * 60 * 60 * 1000;
    const mk = (job_id: string, status: "done" | "interrupted", finished_at: number, error_message: string | null = null) => insertJob({
      job_id, project_id: "p", source_id: "s", branch: null, mode: "incremental", status,
      phase: null, queued_at: finished_at - 1, started_at: finished_at - 1, finished_at, error_message,
      origin: "daemon", type: "reindex", result: null,
    });
    mk("limit", "interrupted", now - 60_000, "interrupted by daemon restart; not re-queued after repeated interruptions");
    // More than the 1000 newest rows, so the age cut applies to the old ones.
    for (let i = 0; i < 1001; i++) mk(`recent-${i}`, "done", now - 2 * 60_000 - i);
    mk("old", "done", now - 40 * day);
    pruneOldJobs();
    expect(getJobRow("limit")).not.toBeNull();
    expect(getJobRow("old")).toBeNull();
  });
});

describe("reconcileJobsAtStartup", () => {
  it("runs only for the data-dir lock holder, with the time it took the lock as the cutoff", async () => {
    const { reconcileJobsAtStartup } = await import("../src/daemon/main.js");
    const calls: number[] = [];
    const emitted: unknown[] = [];
    const reconcile = (t: number) => { calls.push(t); return { interrupted: 1, cancelled: 0, sampleJobIds: ["x"] }; };

    reconcileJobsAtStartup({ outcome: "contended" }, (e) => emitted.push(e), reconcile);
    reconcileJobsAtStartup({ outcome: "unavailable" }, (e) => emitted.push(e), reconcile);
    expect(calls).toEqual([]);
    expect(emitted).toEqual([]);

    reconcileJobsAtStartup({ outcome: "acquired", acquiredAtMs: 42 }, (e) => emitted.push(e), reconcile);
    expect(calls).toEqual([42]);
    expect(emitted).toHaveLength(1);
    expect(emitted[0]).toMatchObject({ event: "jobs.reconciled", detail: { interrupted: 1, cancelled: 0, sampleJobIds: ["x"], cutoffMs: 42 } });
  });

  it("emits nothing when there was nothing to close, and survives a failing reconcile", async () => {
    const { reconcileJobsAtStartup } = await import("../src/daemon/main.js");
    const emitted: unknown[] = [];
    reconcileJobsAtStartup({ outcome: "acquired", acquiredAtMs: 1 }, (e) => emitted.push(e), () => ({ interrupted: 0, cancelled: 0, sampleJobIds: [] }));
    expect(() => reconcileJobsAtStartup({ outcome: "acquired", acquiredAtMs: 1 }, (e) => emitted.push(e), () => { throw new Error("db locked"); })).not.toThrow();
    expect(emitted).toEqual([]);
  });
});
