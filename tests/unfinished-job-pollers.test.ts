import { afterEach, describe, expect, it, vi } from "vitest";

const fakeClient = {
  submitReindex: vi.fn(),
  submitGc: vi.fn(),
  jobStatus: vi.fn(),
  cancelJob: vi.fn(async () => {}),
};

vi.mock("../src/jobs.js", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../src/jobs.js")>();
  return { ...orig, submitSourceJob: vi.fn(orig.submitSourceJob), getJobStatus: vi.fn(orig.getJobStatus) };
});

vi.mock("../src/daemon/client.js", () => ({
  ensureRunning: vi.fn(async () => ({ ok: true, draining: false })),
  daemonWriteUnavailableError: vi.fn(() => null),
  DaemonClient: { fromPidfile: vi.fn(() => fakeClient) },
}));

vi.mock("../src/registry.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../src/registry.js")>()),
  getProject: vi.fn(() => ({ id: "p", description: "", sources: [] })),
}));

type EphemeralOutcome = { label: string; status?: string; message?: string; job_id?: string };

function daemonJob(status: string, extra: Record<string, unknown> = {}): void {
  fakeClient.submitReindex.mockResolvedValue({ jobs: [{ jobId: "j1", status: "queued" }] });
  fakeClient.jobStatus.mockResolvedValue({ status, ...extra });
}

afterEach(() => {
  vi.restoreAllMocks();
  process.exitCode = undefined;
});

describe("scrybe index waiting on a daemon job", () => {
  it("stops at deferred_memory with one clear line and a non-zero exit", async () => {
    daemonJob("deferred_memory");
    const errors: string[] = [];
    vi.spyOn(console, "error").mockImplementation((m: string) => { errors.push(m); });
    vi.spyOn(console, "log").mockImplementation(() => {});
    vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const { runIndexViaDaemon } = await import("../src/cli.js");

    await runIndexViaDaemon(fakeClient as unknown as Parameters<typeof runIndexViaDaemon>[0], "p", "s", "incremental", undefined, false);
    expect(process.exitCode).toBe(1);
    expect(errors).toEqual([expect.stringContaining("daemon's memory was high")]);
    expect(errors[0]).toContain("after the daemon restarts");
  });

  it("stops at interrupted with a non-zero exit", async () => {
    daemonJob("interrupted", { error_message: "interrupted by daemon restart" });
    const errors: string[] = [];
    vi.spyOn(console, "error").mockImplementation((m: string) => { errors.push(m); });
    vi.spyOn(console, "log").mockImplementation(() => {});
    vi.spyOn(process.stdout, "write").mockImplementation(() => true);
    const { runIndexViaDaemon } = await import("../src/cli.js");

    await runIndexViaDaemon(fakeClient as unknown as Parameters<typeof runIndexViaDaemon>[0], "p", "s", "incremental", undefined, false);
    expect(process.exitCode).toBe(1);
    expect(errors).toEqual(["Interrupted: interrupted by daemon restart"]);
  });
});

describe("index_ephemeral on a daemon job that did not finish", () => {
  it("returns deferred_memory with a message, not the success shape", async () => {
    daemonJob("deferred_memory");
    const { indexEphemeralTool } = await import("../src/tools/reindex.js");
    const result = await indexEphemeralTool.handler({ project_id: "p", branch: "feat" }) as EphemeralOutcome;
    expect(result).toMatchObject({ label: "_ephemeral/mr-feat", status: "deferred_memory", job_id: "j1" });
    expect(result.message).toContain("daemon's memory was high");
  });

  it("returns interrupted with the job's message", async () => {
    daemonJob("interrupted", { error_message: "interrupted by daemon restart" });
    const { indexEphemeralTool } = await import("../src/tools/reindex.js");
    const result = await indexEphemeralTool.handler({ project_id: "p", branch: "feat" }) as EphemeralOutcome;
    expect(result).toMatchObject({ status: "interrupted", message: "interrupted by daemon restart" });
  });

  it("returns a non-success status when the wait runs out before the job is done", async () => {
    vi.useFakeTimers();
    try {
      daemonJob("running");
      const { indexEphemeralTool } = await import("../src/tools/reindex.js");
      const pending = indexEphemeralTool.handler({ project_id: "p", branch: "feat" });
      await vi.advanceTimersByTimeAsync(10 * 60_000 + 1_000);
      const result = await pending as EphemeralOutcome;
      expect(result).toMatchObject({ status: "running", job_id: "j1" });
      expect(result.message).toContain("reindex_status");
    } finally {
      vi.useRealTimers();
    }
  });

  it("returns the same shape in-process when the wait runs out", async () => {
    vi.useFakeTimers();
    const { ensureRunning } = await import("../src/daemon/client.js");
    const jobs = await import("../src/jobs.js");
    try {
      vi.mocked(ensureRunning).mockResolvedValueOnce({ ok: false } as Awaited<ReturnType<typeof ensureRunning>>);
      vi.mocked(jobs.submitSourceJob).mockReturnValueOnce("local-1");
      vi.mocked(jobs.getJobStatus).mockReturnValue({ status: "queued" } as ReturnType<typeof jobs.getJobStatus>);
      const { indexEphemeralTool } = await import("../src/tools/reindex.js");
      const pending = indexEphemeralTool.handler({ project_id: "p", branch: "feat" });
      await vi.advanceTimersByTimeAsync(10 * 60_000 + 1_000);
      const result = await pending as EphemeralOutcome;
      expect(result).toMatchObject({ label: "_ephemeral/mr-feat", status: "queued", job_id: "local-1" });
      expect(result.message).toContain("reindex_status");
    } finally {
      vi.mocked(jobs.getJobStatus).mockReset();
      vi.useRealTimers();
    }
  });
});

describe("drop_ephemeral waiting on its gc job", () => {
  it("stops waiting when a daemon restart interrupted the gc job", async () => {
    fakeClient.submitGc.mockResolvedValue({ jobs: [{ jobId: "g1" }] });
    fakeClient.jobStatus.mockReset();
    fakeClient.jobStatus.mockResolvedValue({ status: "interrupted" });
    const { dropEphemeralTool } = await import("../src/tools/reindex.js");
    const result = await dropEphemeralTool.handler({ project_id: "p", label: "_ephemeral/mr-feat" });
    expect(result).toMatchObject({ label: "_ephemeral/mr-feat", orphans_deleted: 0 });
    expect(fakeClient.jobStatus.mock.calls.length).toBeLessThanOrEqual(3);
  });
});
