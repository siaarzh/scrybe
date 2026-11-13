import { describe, expect, it } from "vitest";
import { buildIndexNote, type CoverageEntry } from "../src/coverage.js";

const entry = (over: Partial<CoverageEntry>): CoverageEntry => ({ project_id: "p", source_id: "s", branch: "dev", kind: "code", state: "complete", ...over });
const MIN = 60_000;

describe("buildIndexNote", () => {
  it("is undefined when every entry is complete", () => {
    expect(buildIndexNote([entry({}), entry({ kind: "ticket", branch: "*" })])).toBeUndefined();
    expect(buildIndexNote([])).toBeUndefined();
  });

  it("describes building with and without a percent", () => {
    expect(buildIndexNote([entry({ state: "building", percent: 62 })])).toBe("Index note: p/s@dev is building (62%); results may be missing or out of date.");
    expect(buildIndexNote([entry({ state: "building" })])).toContain("p/s@dev is building;");
  });

  it("maps each pause reason and adds the percent", () => {
    expect(buildIndexNote([entry({ state: "paused", pause_reason: "cpu", percent: 62 })])).toContain("is paused (machine busy) at 62%");
    expect(buildIndexNote([entry({ state: "paused", pause_reason: "memory" })])).toContain("is paused (low memory);");
    expect(buildIndexNote([entry({ state: "paused", pause_reason: "heat" })])).toContain("is paused (machine hot)");
  });

  it("describes interrupted and not indexed", () => {
    expect(buildIndexNote([entry({ state: "interrupted" })])).toContain("p/s@dev was interrupted mid-rebuild");
    expect(buildIndexNote([entry({ state: "not_indexed" })])).toContain("p/s@dev is not indexed, so these results are empty for it");
  });

  it("words stale differently for code and tickets", () => {
    expect(buildIndexNote([entry({ state: "stale", age_ms: 3 * 60 * MIN })])).toContain("p/s@dev is behind its branch (indexed 3 h ago)");
    expect(buildIndexNote([entry({ state: "stale", kind: "ticket", branch: "*", age_ms: 3 * 60 * MIN })])).toContain("p/s is stale (last fetch 3 h ago)");
    expect(buildIndexNote([entry({ state: "stale", kind: "ticket", branch: "*" })])).toContain("p/s is stale;");
  });

  it("rounds ages to minutes, hours and days", () => {
    const note = (age_ms: number) => buildIndexNote([entry({ state: "stale", age_ms })])!;
    expect(note(10 * 1000)).toContain("indexed 1 min ago");
    expect(note(25 * MIN)).toContain("indexed 25 min ago");
    expect(note(89 * MIN)).toContain("indexed 1 h ago");
    expect(note(5 * 60 * MIN)).toContain("indexed 5 h ago");
    expect(note(50 * 60 * MIN)).toContain("indexed 2 d ago");
  });

  it("skips complete entries and summarises past four", () => {
    const entries = ["a", "b", "c", "d", "e", "f"].map((source_id) => entry({ source_id, state: "interrupted" }));
    const note = buildIndexNote([entry({ source_id: "ok" }), ...entries])!;
    expect(note).not.toContain("p/ok");
    expect(note).toContain("p/d@dev was interrupted");
    expect(note).not.toContain("p/e@dev");
    expect(note).toContain("and 2 more; results may be missing");
    expect(note.length).toBeLessThan(400);
  });
});
