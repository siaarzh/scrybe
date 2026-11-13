import { describe, it, expect, vi } from "vitest";
import { writeFileSync } from "fs";
import { join } from "path";

// An index run that only ends when it is cancelled.
vi.mock("../src/indexer.js", () => ({
  indexProject: vi.fn(),
  indexSource: vi.fn((_p: string, _s: string, _m: string, opts: { signal: AbortSignal }) =>
    new Promise((_, reject) => opts.signal.addEventListener("abort", () => reject(new Error("INDEX_CANCELLED")), { once: true }))),
}));

describe("daemon shutdown with a paused job", () => {
  it("leaves the paused job's row for the next start, which closes it as interrupted and re-queues it", async () => {
    writeFileSync(join(process.env["SCRYBE_DATA_DIR"]!, "projects.json"), JSON.stringify([{
      id: "p", description: "", sources: [{ source_id: "s", source_config: { type: "code", root_path: "/nowhere", languages: [] } }],
    }]), "utf8");
    const { submitSourceJob, pauseJob, interruptPausedJobs, cancelAllJobs } = await import("../src/jobs.js");
    const { getJobRow, insertJob, reconcileOrphanedJobs } = await import("../src/jobs-store.js");

    // The daemon queue writes the row first and hands its id to the job.
    insertJob({
      job_id: "pj1", project_id: "p", source_id: "s", branch: "main", mode: "full", status: "queued",
      phase: null, queued_at: Date.now(), started_at: null, finished_at: null, error_message: null,
      origin: "daemon", type: "reindex", result: null,
    });
    const paused = submitSourceJob("p", "s", "full", "main", "pj1") as string;
    await vi.waitUntil(() => getJobRow(paused)?.phase === "scanning");
    expect(pauseJob(paused, "cpu")).toBe(true);

    expect(interruptPausedJobs()).toBe(1);
    cancelAllJobs();
    await new Promise((r) => setTimeout(r, 20));
    expect(getJobRow(paused)!.status).toBe("paused");

    const res = reconcileOrphanedJobs(Date.now() + 1);
    expect(getJobRow(paused)!.status).toBe("interrupted");
    expect(res.requeue).toEqual([expect.objectContaining({ projectId: "p", sourceId: "s", branch: "main" })]);
  });

  it("still cancels a running job", async () => {
    writeFileSync(join(process.env["SCRYBE_DATA_DIR"]!, "projects.json"), JSON.stringify([{
      id: "p", description: "", sources: [{ source_id: "s", source_config: { type: "code", root_path: "/nowhere", languages: [] } }],
    }]), "utf8");
    const { submitSourceJob, interruptPausedJobs, cancelAllJobs } = await import("../src/jobs.js");
    const { getJobRow } = await import("../src/jobs-store.js");

    const running = submitSourceJob("p", "s", "incremental") as string;
    await vi.waitUntil(() => getJobRow(running)?.phase === "scanning");
    expect(interruptPausedJobs()).toBe(0);
    cancelAllJobs();
    await vi.waitUntil(() => getJobRow(running)?.status === "cancelled");
  });
});
