import { afterEach, describe, expect, it } from "vitest";
import http from "node:http";
import { cloneFixture, type FixtureHandle } from "./helpers/fixtures.js";
import { getCurrentBranch } from "./helpers/git.js";
import { createTempProject, type TempProject } from "./helpers/project.js";
import { runIndex } from "./helpers/index-wait.js";

let fixture: FixtureHandle | null = null;
let project: TempProject | null = null;
afterEach(async () => { await project?.cleanup(); project = null; await fixture?.cleanup(); fixture = null; });

async function indexed() {
  fixture = await cloneFixture("sample-multi-branch-repo");
  project = await createTempProject({ rootPath: fixture.path });
  await runIndex(project.projectId, project.sourceId, "full");
  return { projectId: project.projectId, sourceId: project.sourceId, branch: getCurrentBranch(fixture) };
}

async function search(projectId: string, extra: Record<string, unknown> = {}) {
  const { searchCodeTool } = await import("../src/tools/search.js");
  return await searchCodeTool.handler({ project_id: projectId, query: "alphaFarewell", ...extra }) as import("../src/tools/search-envelope.js").SearchEnvelope;
}

function rpcServer(handleMcpRoute: (req: http.IncomingMessage, res: http.ServerResponse) => Promise<boolean>): Promise<{ port: number; close: () => Promise<void> }> {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => { void handleMcpRoute(req, res); });
    server.listen(0, "127.0.0.1", () => resolve({
      port: (server.address() as { port: number }).port,
      close: () => new Promise<void>((done) => server.close(() => done())),
    }));
  });
}

describe("search index note across transports", () => {
  it("complete index: exactly one block, byte-identical to the bare array", async () => {
    const { projectId } = await indexed();
    const envelope = await search(projectId);
    expect(envelope.results.length).toBeGreaterThan(0);
    expect(envelope.note).toBeUndefined();
    const { toMcpContent } = await import("../src/tools/search-envelope.js");
    expect(toMcpContent(envelope).content).toEqual([{ type: "text", text: JSON.stringify(envelope.results, null, 2) }]);
  });

  it("a running job adds a second block with the percent", async () => {
    const { projectId, sourceId, branch } = await indexed();
    const { getDB } = await import("../src/branch-state.js");
    getDB().prepare("INSERT INTO jobs(job_id,project_id,source_id,branch,mode,status,queued_at,origin,type,files_total,files_done) VALUES(?,?,?,?,?,?,?,?,?,?,?)")
      .run("busy", projectId, sourceId, branch, "full", "running", 1, "daemon", "reindex", 8, 5);
    const envelope = await search(projectId);
    const { toMcpContent } = await import("../src/tools/search-envelope.js");
    const { content } = toMcpContent(envelope);
    expect(content).toHaveLength(2);
    expect(content[0]!.text).toBe(JSON.stringify(envelope.results, null, 2));
    expect(content[1]!.text).toContain("is building (63%)");
  });

  it("/mcp/rpc returns the bare array without the header and the tagged envelope with it", async () => {
    const { projectId, sourceId, branch } = await indexed();
    const { getDB } = await import("../src/branch-state.js");
    getDB().prepare("INSERT INTO jobs(job_id,project_id,source_id,branch,mode,status,queued_at,origin,type,files_total,files_done) VALUES(?,?,?,?,?,?,?,?,?,?,?)")
      .run("busy", projectId, sourceId, branch, "full", "running", 1, "daemon", "reindex", 4, 1);
    const { handleMcpRoute } = await import("../src/daemon/mcp-rpc.js");
    const srv = await rpcServer(handleMcpRoute);
    try {
      const call = async (headers: Record<string, string>) => {
        const res = await fetch(`http://127.0.0.1:${srv.port}/mcp/rpc`, {
          method: "POST", headers: { "Content-Type": "application/json", ...headers },
          body: JSON.stringify({ id: 1, method: "search_code", params: { project_id: projectId, query: "alphaFarewell" } }),
        });
        return ((await res.json()) as { result: unknown; error?: unknown });
      };
      const bare = await call({});
      expect(Array.isArray(bare.result)).toBe(true);
      const tagged = (await call({ "X-Scrybe-Envelope": "1" })).result as { scrybe_envelope: number; results: unknown[]; note: string };
      expect(tagged.scrybe_envelope).toBe(1);
      expect(tagged.results).toEqual(bare.result);
      expect(tagged.note).toContain("is building (25%)");
    } finally { await srv.close(); }
  });

  it("the shim turns a tagged envelope into two blocks and a bare array into one", async () => {
    const { toMcpContent } = await import("../src/tools/search-envelope.js");
    const results = [{ a: 1 }];
    expect(toMcpContent({ scrybe_envelope: 1, results, note: "Index note: x" }).content).toEqual([
      { type: "text", text: JSON.stringify(results, null, 2) },
      { type: "text", text: "Index note: x" },
    ]);
    expect(toMcpContent({ scrybe_envelope: 1, results }).content).toHaveLength(1);
    expect(toMcpContent(results).content).toEqual([{ type: "text", text: JSON.stringify(results, null, 2) }]);
  });

  it("a branch that was never indexed says so instead of a silent empty list", async () => {
    const { projectId } = await indexed();
    const envelope = await search(projectId, { branch: "never-indexed" });
    const { toMcpContent } = await import("../src/tools/search-envelope.js");
    const { content } = toMcpContent(envelope);
    expect(content[0]!.text).toBe("[]");
    expect(content[1]!.text).toContain("not indexed");
  });
});
