/**
 * A full rebuild of one branch must not remove rows another indexed branch still uses.
 */
import { describe, it, expect, afterEach } from "vitest";
import { cloneFixture, type FixtureHandle } from "./helpers/fixtures.js";
import { createTempProject, type TempProject } from "./helpers/project.js";
import { runIndex } from "./helpers/index-wait.js";
import { search } from "./helpers/search.js";
import { getCurrentBranch } from "./helpers/git.js";

let fixture: FixtureHandle | null = null;
let project: TempProject | null = null;

afterEach(async () => {
  await project?.cleanup();
  await fixture?.cleanup();
  project = null;
  fixture = null;
});

async function branchView(projectId: string, sourceId: string, branch: string) {
  const { getChunkIdsForBranch } = await import("../src/branch-state.js");
  const { getSource } = await import("../src/registry.js");
  const { listChunkIds } = await import("../src/vector-store.js");
  const rows = new Set(await listChunkIds(projectId, getSource(projectId, sourceId)!.table_name!));
  const tagged = [...getChunkIdsForBranch(projectId, sourceId, branch)].sort();
  const hits = await search(projectId, "alpha greeting farewell beta gamma", { branch, topK: 100 });
  return {
    tagged,
    missingRows: tagged.filter((id) => !rows.has(id)),
    hitPaths: hits.map((h) => `${h.item_path}:${h.start_line}-${h.end_line}`).sort(),
    hitCount: hits.length,
    farewell: hits.some((h) => h.content.includes("alphaFarewell")),
  };
}

describe("full rebuild is branch-safe", () => {
  it("rebuilding the default branch leaves a pinned branch's search results unchanged", async () => {
    fixture = await cloneFixture("sample-multi-branch-repo");
    project = await createTempProject({ rootPath: fixture.path });
    const { projectId: P, sourceId: S } = project;
    const defaultBranch = getCurrentBranch(fixture);
    const PINNED = "feat/example";

    const { updateSource } = await import("../src/registry.js");
    updateSource(P, S, { pinned_branches: [PINNED] });

    await runIndex(P, S, "full");
    await runIndex(P, S, "incremental", PINNED);

    const before = await branchView(P, S, PINNED);
    expect(before.tagged.length).toBeGreaterThan(0);
    expect(before.missingRows).toEqual([]);
    expect(before.farewell).toBe(true);

    const { getChunkIdsForBranch } = await import("../src/branch-state.js");
    const defaultIds = getChunkIdsForBranch(P, S, defaultBranch);
    // The fixture must have chunks only the pinned branch owns, or this test proves nothing.
    expect(before.tagged.some((id) => !defaultIds.has(id))).toBe(true);

    await runIndex(P, S, "full");

    const after = await branchView(P, S, PINNED);
    expect(after.tagged).toEqual(before.tagged);
    expect(after.missingRows).toEqual([]);
    expect(after.hitPaths).toEqual(before.hitPaths);
    expect(after.hitCount).toBe(before.hitCount);
    expect(after.farewell).toBe(true);

    // The rebuilt branch is whole too.
    const { getSource } = await import("../src/registry.js");
    const { listChunkIds } = await import("../src/vector-store.js");
    const rows = new Set(await listChunkIds(P, getSource(P, S)!.table_name!));
    const rebuilt = getChunkIdsForBranch(P, S, defaultBranch);
    expect(rebuilt.size).toBe(defaultIds.size);
    for (const id of rebuilt) expect(rows.has(id)).toBe(true);
  });
});
