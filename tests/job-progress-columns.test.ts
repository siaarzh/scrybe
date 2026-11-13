import { describe, it, expect, vi, afterEach } from "vitest";
import type { IndexOptions } from "../src/indexer.js";

let release!: () => void;
let reportProgress!: NonNullable<IndexOptions["onProgress"]>;
let started!: () => void;
const startedPromise = new Promise<void>((r) => { started = r; });

vi.mock("../src/indexer.js", () => ({
  indexProject: vi.fn(),
  indexSource: vi.fn((_p: string, _s: string, _m: string, opts: IndexOptions) => {
    reportProgress = opts.onProgress!;
    started();
    return new Promise((resolve) => {
      release = () => resolve({ files_scanned: 3, chunks_prepared: 9 });
    });
  }),
}));

afterEach(() => vi.useRealTimers());

describe("durable job progress", () => {
  it("is readable from SQLite mid-job and after a reopen", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    const { submitSourceJob, getJobStatus } = await import("../src/jobs.js");
    const { getJobRow } = await import("../src/jobs-store.js");
    const { closeDB } = await import("../src/branch-state.js");

    const id = submitSourceJob("proj", "code", "incremental", "main") as string;
    await startedPromise;

    reportProgress({ phase: "embed_start", projectId: "proj", sourceId: "code", filesTotal: 10 });
    expect(getJobRow(id)).toMatchObject({ files_total: 10, files_done: 0, chunks_embedded: 0 });

    // A second report inside the same second is held back; the next one a second later lands.
    reportProgress({ phase: "embed_batch", projectId: "proj", sourceId: "code", filesEmbedded: 2, chunksIndexed: 20 });
    expect(getJobRow(id)).toMatchObject({ files_done: 0, chunks_embedded: 0 });
    vi.setSystemTime(Date.now() + 1500);
    reportProgress({ phase: "embed_batch", projectId: "proj", sourceId: "code", filesEmbedded: 5, chunksIndexed: 50 });
    expect(getJobRow(id)).toMatchObject({ files_total: 10, files_done: 5, chunks_embedded: 50 });

    // In-memory status keeps the counters too.
    expect(getJobStatus(id)).toMatchObject({ files_done: 5, chunks_embedded: 50 });

    closeDB();
    expect(getJobRow(id)).toMatchObject({ status: "running", files_total: 10, files_done: 5, chunks_embedded: 50 });

    reportProgress({ phase: "embed_done", projectId: "proj", sourceId: "code", chunksIndexed: 57 });
    expect(getJobRow(id)).toMatchObject({ files_done: 5, chunks_embedded: 57 });

    release();
    await vi.waitFor(() => expect(getJobRow(id)!.status).toBe("done"), { timeout: 2000 });
  });

  it("adds the new columns to a database created before they existed", async () => {
    const { DatabaseSync } = await import("node:sqlite");
    const { join } = await import("path");
    const { closeDB, getDB } = await import("../src/branch-state.js");
    closeDB();
    const old = new DatabaseSync(join(process.env["SCRYBE_DATA_DIR"]!, "branch-tags.db"));
    old.exec("DROP TABLE IF EXISTS jobs");
    old.exec(`CREATE TABLE jobs (job_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, source_id TEXT, branch TEXT,
      mode TEXT NOT NULL, status TEXT NOT NULL, phase TEXT, queued_at INTEGER NOT NULL, started_at INTEGER,
      finished_at INTEGER, error_message TEXT, origin TEXT NOT NULL, type TEXT NOT NULL DEFAULT 'reindex', result TEXT)`);
    old.close();

    const cols = () => (getDB().prepare("PRAGMA table_info(jobs)").all() as Array<{ name: string }>).map((c) => c.name);
    expect(cols()).toEqual(expect.arrayContaining(["pause_reason", "paused_at", "files_total", "files_done", "chunks_embedded", "content_ref"]));
    closeDB();
    expect(cols()).toContain("files_done"); // a second open is a no-op
  });
});
