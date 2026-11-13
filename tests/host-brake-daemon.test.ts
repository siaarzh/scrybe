// Spawns a real daemon, so run after `npm run build`.
import { afterEach, describe, expect, it } from "vitest";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startTempDaemon } from "./helpers/daemon.js";
import type { TempDaemon } from "./helpers/daemon.js";
import { createTempProject } from "./helpers/project.js";

let daemon: TempDaemon | null = null;

afterEach(async () => {
  if (daemon) { await daemon.stop(); daemon = null; }
});

async function until<T>(read: () => Promise<T | undefined>, timeoutMs: number): Promise<T> {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const v = await read();
    if (v !== undefined) return v;
    if (Date.now() > deadline) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 200));
  }
}

describe("host brake in a live daemon", () => {
  it("shows a brake pause as paused with its reason in reindex_status", async () => {
    const root = mkdtempSync(join(tmpdir(), "brake-proj-"));
    writeFileSync(join(root, "a.ts"), "export const a = 1;\n");
    const project = await createTempProject({ rootPath: root });
    const signals = join(mkdtempSync(join(tmpdir(), "brake-sig-")), "signals.json");
    writeFileSync(signals, JSON.stringify({ freeBytes: 0 }));

    const dataDir = process.env["SCRYBE_DATA_DIR"]!;
    daemon = await startTempDaemon({
      dataDir,
      projects: [project],
      extraEnv: { SCRYBE_HOST_BRAKE: "1", SCRYBE_HOST_BRAKE_TEST_SIGNALS: signals },
    });

    const kick = await daemon.client.submitReindex({ projectId: project.projectId, sourceId: project.sourceId, mode: "incremental", priority: "on_demand" });
    const jobId = kick.jobs[0]!.jobId;

    const { reindexStatusTool } = await import("../src/tools/reindex.js");
    const status = await until(async () => {
      const s = await reindexStatusTool.handler({ job_id: jobId });
      return s.status === "paused" ? s : undefined;
    }, 20_000);
    expect(status).toMatchObject({ status: "paused", pause_reason: "memory" });

    const { cancelled } = await daemon.client.cancelJob(jobId);
    expect(cancelled).toBe(true);
    await until(async () => ((await reindexStatusTool.handler({ job_id: jobId })).status === "cancelled" ? true : undefined), 10_000);
  }, 90_000);
});
