import { describe, expect, it } from "vitest";
import { deriveCoverageState, type CoverageInput } from "../src/coverage.js";

const base: CoverageInput = {
  project_id: "project", source_id: "code", branch: "main", kind: "code",
  branch_state: { last_indexed_sha: "old", last_indexed_at: 100, full_started_at: null },
  tag_count: 2, head_sha: "old", now: 200, ticket_interval: 100,
};

describe("coverage state", () => {
  it("paused wins over an incomplete full build and carries progress", () => {
    const entry = deriveCoverageState({ ...base, branch_state: { ...base.branch_state!, full_started_at: 50 }, job: { job_id: "j", status: "paused", pause_reason: "memory", files_done: 1, files_total: 3 } });
    expect(entry).toMatchObject({ state: "paused", pause_reason: "memory", percent: 33, job_id: "j" });
  });

  it("building rounds progress and omits it without a total", () => {
    expect(deriveCoverageState({ ...base, job: { job_id: "j", status: "running", files_done: 2, files_total: 3 } })).toMatchObject({ state: "building", percent: 67 });
    expect(deriveCoverageState({ ...base, job: { job_id: "j", status: "running", files_done: 2, files_total: null } })).not.toHaveProperty("percent");
  });

  it("a whole-project running job applies to each source supplied by the reader", () => {
    for (const source_id of ["code", "issues"]) {
      expect(deriveCoverageState({ ...base, source_id, job: { job_id: "whole", status: "running" } })).toMatchObject({ source_id, state: "building", job_id: "whole" });
    }
  });

  it("marks an incomplete full build interrupted", () => {
    expect(deriveCoverageState({ ...base, branch_state: { ...base.branch_state!, full_started_at: 50 } }).state).toBe("interrupted");
  });

  it("does not let a queued job change the state", () => {
    expect(deriveCoverageState({ ...base, job: { job_id: "q", status: "queued" } })).toMatchObject({ state: "complete", queued: true });
  });

  it("marks code without tags or an indexed SHA not indexed", () => {
    expect(deriveCoverageState({ ...base, tag_count: 0, branch_state: null }).state).toBe("not_indexed");
  });

  it("compares indexed SHA with resolvable HEAD", () => {
    expect(deriveCoverageState({ ...base, head_sha: "new" }).state).toBe("stale");
    expect(deriveCoverageState(base)).toMatchObject({ state: "complete", age_ms: 100 });
    expect(deriveCoverageState({ ...base, head_sha: null }).state).toBe("complete");
  });

  it("marks a ticket without tags or a successful job not indexed", () => {
    expect(deriveCoverageState({ ...base, kind: "ticket", branch: "*", tag_count: 0, last_done_at: null }).state).toBe("not_indexed");
  });

  it("marks ticket data stale only beyond three idle intervals", () => {
    const ticket = { ...base, kind: "ticket" as const, branch: "*", head_sha: null, last_done_at: 0 };
    expect(deriveCoverageState({ ...ticket, now: 300 }).state).toBe("complete");
    expect(deriveCoverageState({ ...ticket, now: 301 }).state).toBe("stale");
    expect(deriveCoverageState({ ...ticket, last_done_at: null }).state).toBe("stale");
  });
});
