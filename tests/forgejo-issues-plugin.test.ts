import { describe, it, expect, vi, afterEach } from "vitest";
import {
  ForgejoIssuesPlugin,
  forgejoApiBase,
  isForgejoPullRequest,
  validateForgejoToken,
} from "../src/plugins/forgejo-issues.js";

function makeSource(base_url = "https://git.example.com") {
  return {
    source_id: "forgejo-issues",
    source_config: { type: "ticket" as const, provider: "forgejo", base_url, project_id: "owner/repo", token: "tok" },
    table_name: "t",
    last_indexed: null,
  };
}
const project = { id: "p", description: "", sources: [makeSource()] };

function issue(number: number, extra: Record<string, unknown> = {}) {
  return {
    number,
    title: `Issue ${number}`,
    body: "Body text",
    user: { login: "alice" },
    state: "open",
    updated_at: "2026-12-05T10:00:00+05:00",
    html_url: `https://git.example.com/owner/repo/issues/${number}`,
    labels: [{ name: "bug" }],
    milestone: { title: "M1", due_on: null },
    assignees: null,
    pull_request: null,
    ...extra,
  };
}

function reply(body: unknown, status = 200) {
  return { ok: status < 400, status, statusText: "", headers: { get: () => null }, json: async () => body };
}

const origFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = origFetch;
});

describe("forgejoApiBase", () => {
  it("appends /api/v1 to an instance root and leaves an API URL alone", () => {
    expect(forgejoApiBase("https://git.example.com/")).toBe("https://git.example.com/api/v1");
    expect(forgejoApiBase("https://git.example.com/api/v1")).toBe("https://git.example.com/api/v1");
  });
  it("refuses an empty URL", () => {
    expect(() => forgejoApiBase("")).toThrow(/base URL/);
  });
});

describe("isForgejoPullRequest", () => {
  it("treats Gitea's pull_request: null as a plain issue", () => {
    expect(isForgejoPullRequest(issue(1) as never)).toBe(false);
    expect(isForgejoPullRequest(issue(2, { pull_request: { merged: false } }) as never)).toBe(true);
  });
});

describe("scanSources", () => {
  it("pages in 50s, keeps issues with pull_request: null, drops pull requests", async () => {
    const page1 = Array.from({ length: 50 }, (_, i) => issue(i + 1));
    const page2 = [issue(51), issue(52, { pull_request: { merged: true } })];
    const fetchMock = vi.fn().mockResolvedValueOnce(reply(page1)).mockResolvedValueOnce(reply(page2));
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    const map = await new ForgejoIssuesPlugin().scanSources(project, makeSource(), null);

    expect(Object.keys(map)).toHaveLength(51);
    expect(map["issues/52"]).toBeUndefined();
    const urls = fetchMock.mock.calls.map((c) => c[0] as string);
    expect(urls[0]).toBe("https://git.example.com/api/v1/repos/owner/repo/issues?state=all&type=issues&limit=50&page=1");
    expect(urls[1]).toContain("page=2");
    expect(fetchMock.mock.calls[0][1].headers.Authorization).toBe("token tok");
  });

  it("passes since (minus the skew margin) when a cursor is given", async () => {
    const fetchMock = vi.fn().mockResolvedValue(reply([]));
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    await new ForgejoIssuesPlugin().scanSources(project, makeSource(), "2026-12-05T00:01:00.000Z");
    expect(fetchMock.mock.calls[0][0]).toContain(`since=${encodeURIComponent("2026-12-05T00:00:00.000Z")}`);
  });
});

describe("fetchChunks", () => {
  it("emits the issue and each comment with issue metadata", async () => {
    const comments = [
      { id: 7, body: "only in a comment", user: { login: "bob" }, created_at: "2026-12-06T00:00:00Z", html_url: "https://git.example.com/owner/repo/issues/3#issuecomment-7" },
      { id: 8, body: "   ", user: { login: "bob" }, created_at: "2026-12-06T00:00:00Z" },
    ];
    globalThis.fetch = vi.fn(async (url: string) =>
      reply(url.endsWith("/comments") ? comments : issue(3, { assignees: [{ login: "carol" }] })),
    ) as unknown as typeof fetch;

    const chunks = [];
    for await (const c of new ForgejoIssuesPlugin().fetchChunks(project, makeSource(), new Set(["issues/3"]))) chunks.push(c);

    expect(chunks).toHaveLength(2);
    const [body, comment] = chunks as Array<Record<string, string>>;
    expect(body.item_type).toBe("ticket");
    expect(body.content).toContain("# Issue 3");
    expect(body.labels).toBe('["bug"]');
    expect(body.assignees).toBe('["carol"]');
    expect(JSON.parse(body.milestone).title).toBe("M1");
    expect(comment.item_type).toBe("ticket_comment");
    expect(comment.item_path).toBe("issues/3#comment_7");
    expect(comment.author).toBe("bob");
    expect(comment.item_url).toBe("https://git.example.com/owner/repo/issues/3#issuecomment-7");
  });

  it("skips an issue that 404s", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue(reply({}, 404)) as unknown as typeof fetch;
    const chunks = [];
    for await (const c of new ForgejoIssuesPlugin().fetchChunks(project, makeSource(), new Set(["issues/9"]))) chunks.push(c);
    expect(chunks).toHaveLength(0);
  });
});

describe("validateForgejoToken", () => {
  it("names the unset variable", async () => {
    delete process.env["SCRYBE_TEST_FORGEJO_MISSING"];
    await expect(
      validateForgejoToken({ ...makeSource().source_config, token: "${SCRYBE_TEST_FORGEJO_MISSING}" }),
    ).rejects.toThrow(/SCRYBE_TEST_FORGEJO_MISSING/);
  });

  it("rejects a token that cannot read the repo", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue(reply({}, 404)) as unknown as typeof fetch;
    await expect(validateForgejoToken(makeSource().source_config)).rejects.toThrow(/cannot read the repository/);
  });
});
