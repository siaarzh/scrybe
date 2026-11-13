import { afterEach, describe, expect, it, vi } from "vitest";
import { writeFileSync } from "fs";
import { join } from "path";
import { spawnSync } from "child_process";
import { cloneFixture, type FixtureHandle } from "./helpers/fixtures.js";
import { commitFile, getCurrentBranch } from "./helpers/git.js";
import { createTempProject, type TempProject } from "./helpers/project.js";
import { runIndex } from "./helpers/index-wait.js";
import type { StatusOutput } from "../src/tools/status-mcp.js";

let fixture: FixtureHandle | null = null;
let project: TempProject | null = null;
afterEach(async () => { await project?.cleanup(); project = null; await fixture?.cleanup(); fixture = null; });

describe("status coverage", () => {
  it("reports indexed source and branch shape, with a missing file in the tree", async () => {
    fixture = await cloneFixture("sample-multi-branch-repo");
    const branch = getCurrentBranch(fixture);
    project = await createTempProject({ rootPath: fixture.path });
    const { projectId, sourceId } = project;
    await runIndex(projectId, sourceId, "full");
    const { gitExec } = await import("../src/util/git-exec.js");
    const sha = gitExec(["rev-parse", "HEAD"], { cwd: fixture.path })!;
    writeFileSync(join(fixture.path, "src", "missing.ts"), "export const missing = true;\n");

    const { statusTool } = await import("../src/tools/status-mcp.js");
    const result = await statusTool.handler({ tree: { project_id: projectId, source_id: sourceId } }) as StatusOutput;
    expect(result.coverage).toEqual([expect.objectContaining({ project_id: projectId, source_id: sourceId, branch, kind: "code", state: "complete", indexed_sha: sha, head_sha: sha, last_indexed_at: expect.any(Number) })]);
    expect(result.coverage_tree).toMatchObject({ folders: [{ path: "src", indexed: 3, total: 4 }], missing: ["src/missing.ts"] });
    expect(result.coverage_tree).not.toHaveProperty("missing_truncated");
    const cli = spawnSync(process.execPath, [join(import.meta.dirname, "../dist/index.js"), "status", "--tree", `${projectId}:${sourceId}`, "--json"], {
      env: { ...process.env, SCRYBE_NO_AUTO_DAEMON: "1", SCRYBE_SKIP_MIGRATION: "1", NO_UPDATE_NOTIFIER: "1" }, encoding: "utf8", timeout: 15_000,
    });
    expect(cli.status, cli.stderr).toBe(0);
    expect(JSON.parse(cli.stdout).coverage_tree).toMatchObject({ folders: [{ path: "src", indexed: 3, total: 4 }], missing: ["src/missing.ts"] });
  });

  it("reuses git answers for a source for five seconds", async () => {
    fixture = await cloneFixture("sample-multi-branch-repo");
    const { addProject } = await import("../src/registry.js");
    addProject({ id: "cached", description: "", sources: [{ source_id: "code", source_config: { type: "code", root_path: fixture.path, languages: ["ts"] } }] });
    const { getSearchCoverage } = await import("../src/coverage.js");
    const { gitExec } = await import("../src/util/git-exec.js");
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      const before = gitExec(["rev-parse", "HEAD"], { cwd: fixture.path });
      expect(getSearchCoverage("cached", { kind: "code" })[0]!.head_sha).toBe(before);
      commitFile(fixture, "src/later.ts", "export const later = 1;\n", "later");
      const after = gitExec(["rev-parse", "HEAD"], { cwd: fixture.path });
      expect(after).not.toBe(before);
      expect(getSearchCoverage("cached", { kind: "code" })[0]!.head_sha).toBe(before);
      vi.setSystemTime(Date.now() + 5_001);
      expect(getSearchCoverage("cached", { kind: "code" })[0]!.head_sha).toBe(after);
    } finally {
      vi.useRealTimers();
    }
  });

  it("explains that ticket sources have no tree view", async () => {
    const { addProject } = await import("../src/registry.js");
    addProject({ id: "tickets", description: "Tickets", sources: [{ source_id: "issues", source_config: { type: "ticket", provider: "gitlab", base_url: "https://example.test", project_id: "1", token: "x" } }] });
    const { statusTool } = await import("../src/tools/status-mcp.js");
    const result = await statusTool.handler({ tree: { project_id: "tickets", source_id: "issues" } }) as StatusOutput;
    expect(result.coverage).toEqual([expect.objectContaining({ project_id: "tickets", source_id: "issues", branch: "*", state: "not_indexed" })]);
    expect(result.coverage_tree).toEqual({ error: "The coverage tree view is for code sources only" });
  });

  it("applies a whole-project running job to every source", async () => {
    fixture = await cloneFixture("sample-multi-branch-repo");
    const { addProject } = await import("../src/registry.js");
    const { getDB } = await import("../src/branch-state.js");
    addProject({ id: "whole", description: "Whole project", sources: [
      { source_id: "first", source_config: { type: "code", root_path: fixture.path, languages: ["ts"] } },
      { source_id: "second", source_config: { type: "code", root_path: fixture.path, languages: ["ts"] } },
    ] });
    getDB().prepare("INSERT INTO jobs(job_id,project_id,source_id,branch,mode,status,queued_at,origin,type,files_total,files_done) VALUES(?,?,?,?,?,?,?,?,?,?,?)")
      .run("whole-job", "whole", null, null, "full", "running", 1, "daemon", "reindex", 4, 1);
    const { getCoverage } = await import("../src/coverage.js");
    expect(getCoverage("whole")).toEqual([
      expect.objectContaining({ source_id: "first", state: "building", percent: 25, job_id: "whole-job" }),
      expect.objectContaining({ source_id: "second", state: "building", percent: 25, job_id: "whole-job" }),
    ]);
  });

  it("applies a whole-project running job to the HEAD branch only, not to a pinned branch", async () => {
    fixture = await cloneFixture("sample-multi-branch-repo");
    const branch = getCurrentBranch(fixture);
    const { addProject } = await import("../src/registry.js");
    const { getDB } = await import("../src/branch-state.js");
    addProject({ id: "pinned", description: "Pinned", sources: [
      { source_id: "code", source_config: { type: "code", root_path: fixture.path, languages: ["ts"] }, pinned_branches: ["zz-pinned"] },
    ] });
    getDB().prepare("INSERT INTO jobs(job_id,project_id,source_id,branch,mode,status,queued_at,origin,type,files_total,files_done) VALUES(?,?,?,?,?,?,?,?,?,?,?)")
      .run("project-job", "pinned", null, null, "incremental", "running", 1, "daemon", "reindex", 4, 2);
    const { getCoverage } = await import("../src/coverage.js");
    const entries = getCoverage("pinned");
    expect(entries.find((e) => e.branch === branch)).toMatchObject({ state: "building", job_id: "project-job" });
    const pinnedEntry = entries.find((e) => e.branch === "zz-pinned");
    expect(pinnedEntry).toMatchObject({ state: "not_indexed" });
    expect(pinnedEntry).not.toHaveProperty("job_id");
  });

  it("reports the running job, not a newer one queued behind it", async () => {
    fixture = await cloneFixture("sample-multi-branch-repo");
    const branch = getCurrentBranch(fixture);
    const { addProject } = await import("../src/registry.js");
    const { getDB } = await import("../src/branch-state.js");
    addProject({ id: "behind", description: "Queued behind", sources: [
      { source_id: "code", source_config: { type: "code", root_path: fixture.path, languages: ["ts"] } },
    ] });
    const insert = getDB().prepare("INSERT INTO jobs(job_id,project_id,source_id,branch,mode,status,queued_at,origin,type,files_total,files_done) VALUES(?,?,?,?,?,?,?,?,?,?,?)");
    insert.run("running-job", "behind", "code", branch, "full", "running", 1, "daemon", "reindex", 10, 5);
    insert.run("queued-job", "behind", "code", branch, "incremental", "queued", 2, "daemon", "reindex", null, null);
    const { getCoverage } = await import("../src/coverage.js");
    expect(getCoverage("behind")).toEqual([
      expect.objectContaining({ branch, state: "building", percent: 50, job_id: "running-job" }),
    ]);
  });
});
