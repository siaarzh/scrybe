/**
 * Full-build marker: a full run records that it started before it deletes anything,
 * and only a run that finishes successfully clears it. The fetch poller must not
 * stamp a branch carrying the marker as up to date; it queues an incremental instead.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { execSync } from "child_process";
import { cloneFixture, cloneLocal, type FixtureHandle } from "./helpers/fixtures.js";
import { createTempProject, type TempProject } from "./helpers/project.js";
import { runIndex } from "./helpers/index-wait.js";
import { getCurrentBranch } from "./helpers/git.js";

// One chunk per embed batch, so a run can be stopped after it has written some but not all.
process.env["SCRYBE_EMBED_BATCH_SIZE"] = "1";
process.env["SCRYBE_DAEMON_FETCH_ACTIVE_MS"] = "500";
process.env["SCRYBE_DAEMON_FETCH_IDLE_MS"] = "500";

vi.mock("../src/daemon/queue.js", () => ({
  enqueue: vi.fn().mockResolvedValue("job-marker"),
  initQueue: vi.fn(),
  getQueueStats: vi.fn().mockReturnValue({ active: 0, pending: 0, maxConcurrent: 1 }),
  stopQueue: vi.fn(),
}));

const handles: FixtureHandle[] = [];
let project: TempProject | null = null;

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(async () => {
  try {
    const { stopFetchPoller } = await import("../src/daemon/fetch-poller.js");
    stopFetchPoller();
  } catch { /* ignore */ }
  await project?.cleanup();
  project = null;
  for (const h of handles.splice(0)) await h.cleanup();
});

describe("full-build marker", () => {
  it("is set before anything is wiped and cleared when a full run succeeds", async () => {
    const fixture = await cloneFixture("sample-multi-branch-repo");
    handles.push(fixture);
    project = await createTempProject({ rootPath: fixture.path });
    const { projectId: P, sourceId: S } = project;
    const branch = getCurrentBranch(fixture);
    const { getFullStartedAt, getLastIndexedSha, getChunkIdsForBranch } = await import("../src/branch-state.js");

    await runIndex(P, S, "full");
    expect(getFullStartedAt(P, S, branch)).toBeNull();
    expect(getLastIndexedSha(P, S, branch)).not.toBeNull();
    const tagsBefore = getChunkIdsForBranch(P, S, branch);
    expect(tagsBefore.size).toBeGreaterThan(0);

    // Stop during the diff, which runs before the wipe.
    const { indexSource } = await import("../src/indexer.js");
    const controller = new AbortController();
    await expect(
      indexSource(P, S, "full", { signal: controller.signal, onScanProgress: () => controller.abort() }),
    ).rejects.toThrow("INDEX_CANCELLED");

    expect(getFullStartedAt(P, S, branch)).not.toBeNull();
    expect(getLastIndexedSha(P, S, branch)).toBeNull();
    // Nothing was wiped yet, but the marker is already down.
    expect(getChunkIdsForBranch(P, S, branch)).toEqual(tagsBefore);
    const { getBranchBuildState } = await import("../src/branch-state.js");
    expect(getBranchBuildState(P, S, branch)!.full_wiped_at).toBeNull();

    await runIndex(P, S, "full");
    expect(getFullStartedAt(P, S, branch)).toBeNull();
    expect(getBranchBuildState(P, S, branch)!.full_wiped_at).toBeNull();
    expect(getLastIndexedSha(P, S, branch)).toMatch(/^[0-9a-f]{40}$/);
  });

  it("survives a full run stopped mid-embed; the poller queues an incremental instead of stamping it, and that run clears it", async () => {
    const remote = await cloneFixture("sample-multi-branch-repo");
    handles.push(remote);
    const local = cloneLocal(remote.path);
    handles.push(local);
    project = await createTempProject({ rootPath: local.path });
    const { projectId: P, sourceId: S } = project;
    const B = "feat/example";
    const REF = "origin/feat/example";

    const { updateSource, listProjects, getSource } = await import("../src/registry.js");
    updateSource(P, S, { pinned_branches: [B] });

    const { getFullStartedAt, getLastIndexedSha, listBranches, getChunkIdsForBranch } =
      await import("../src/branch-state.js");
    const { indexSource } = await import("../src/indexer.js");

    const controller = new AbortController();
    await expect(
      indexSource(P, S, "full", {
        branch: B,
        contentRef: REF,
        signal: controller.signal,
        onProgress: (e) => { if (e.phase === "embed_batch") controller.abort(); },
      }),
    ).rejects.toThrow("INDEX_CANCELLED");

    // The shape a dead full build leaves: tags present, no indexed commit, marker set.
    expect(listBranches(P, S)).toContain(B);
    expect(getLastIndexedSha(P, S, B)).toBeNull();
    expect(getFullStartedAt(P, S, B)).not.toBeNull();
    // It died after the wipe, so the start-up reconcile resumes it with an incremental pass.
    const { getBranchBuildState } = await import("../src/branch-state.js");
    expect(getBranchBuildState(P, S, B)!.full_wiped_at).not.toBeNull();

    const { listBranchesTool } = await import("../src/tools/branch.js");
    type Listed = Array<{ full_build_incomplete?: string[] }>;
    const listed = (await listBranchesTool.handler({ project_id: P })) as Listed;
    expect(listed[0]!.full_build_incomplete).toEqual([B]);

    const { enqueue } = await import("../src/daemon/queue.js");
    const { initFetchPoller, startFetchPoller, stopFetchPoller } = await import("../src/daemon/fetch-poller.js");
    initFetchPoller({ pushEvent: vi.fn() });
    startFetchPoller(listProjects());
    await vi.waitUntil(() => vi.mocked(enqueue).mock.calls.length > 0, { timeout: 10_000, interval: 50 });
    stopFetchPoller();

    expect(enqueue).toHaveBeenCalledWith(
      expect.objectContaining({ projectId: P, sourceId: S, branch: B, contentRef: REF, mode: "incremental" }),
    );
    // Not stamped up to date.
    expect(getLastIndexedSha(P, S, B)).toBeNull();
    expect(getFullStartedAt(P, S, B)).not.toBeNull();

    await indexSource(P, S, "incremental", { branch: B, contentRef: REF });

    expect(getFullStartedAt(P, S, B)).toBeNull();
    const remoteSha = execSync(`git rev-parse ${REF}`, { cwd: local.path, encoding: "utf8" }).trim();
    expect(getLastIndexedSha(P, S, B)).toBe(remoteSha);
    expect(((await listBranchesTool.handler({ project_id: P })) as Listed)[0]!.full_build_incomplete).toEqual([]);

    // The resumed branch is whole: every file is tagged and every tag has a row.
    const { listChunkIds } = await import("../src/vector-store.js");
    const rows = new Set(await listChunkIds(P, getSource(P, S)!.table_name!));
    const tagged = getChunkIdsForBranch(P, S, B);
    for (const id of tagged) expect(rows.has(id)).toBe(true);
    const { getDB } = await import("../src/branch-state.js");
    const files = (getDB().prepare(
      "SELECT DISTINCT file_path FROM branch_tags WHERE project_id=? AND source_id=? AND branch=? ORDER BY file_path",
    ).all(P, S, B) as { file_path: string }[]).map((r) => r.file_path);
    expect(files).toEqual(["src/alpha.ts", "src/beta.ts", "src/gamma.ts"]);
  });
});
