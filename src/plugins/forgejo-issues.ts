/**
 * Forgejo / Gitea issues plugin.
 * Indexes issues + issue comments through the Gitea-shaped REST API (/api/v1).
 * Same chunk shape as github-issues.ts: source_type "ticket"/"ticket_comment",
 * issue-level metadata on every chunk, cursor-based incremental fetch.
 */

import { chunkLines, stampChunkId } from "../chunker.js";
import { normalizeContent } from "../normalize.js";
import { resolveEnvRef, daemonEnvRefRemedy } from "../config.js";
import { markCallerFacing } from "../daemon/caller-error.js";
import type { KnowledgeChunk, RawKnowledgeChunk, Project, Source, SourceConfig } from "../types.js";
import type { AnyChunk, SourcePlugin } from "./base.js";

// ─── API response shapes ──────────────────────────────────────────────────────

interface ForgejoUser {
  login: string;
}

interface ForgejoIssue {
  number: number;
  title: string;
  body: string | null;
  user: ForgejoUser | null;
  state: "open" | "closed";
  updated_at: string;
  html_url: string;
  labels: { name: string }[] | null;
  milestone: { title: string; due_on?: string | null } | null;
  assignees: ForgejoUser[] | null;
  /** Gitea returns `null` here for plain issues and an object for pull requests. */
  pull_request?: unknown;
}

interface ForgejoComment {
  id: number;
  body: string;
  user: ForgejoUser | null;
  created_at: string;
  html_url?: string;
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

type TicketConfig = Extract<SourceConfig, { type: "ticket" }>;

/** Gitea caps list pages at its MAX_RESPONSE_ITEMS, 50 by default. */
const PAGE_SIZE = 50;

function ticketConfig(source: Source): TicketConfig {
  if (source.source_config.type !== "ticket") {
    throw new Error(`Source "${source.source_id}" is not a ticket source`);
  }
  return source.source_config as TicketConfig;
}

/** Accepts either the instance root or a URL already ending in /api/v1. */
export function forgejoApiBase(baseUrl: string): string {
  const trimmed = (baseUrl || "").replace(/\/+$/, "");
  if (!trimmed) throw new Error("Forgejo source needs a base URL (the instance root, e.g. https://git.example.com)");
  return trimmed.endsWith("/api/v1") ? trimmed : `${trimmed}/api/v1`;
}

export function isForgejoPullRequest(issue: ForgejoIssue): boolean {
  return issue.pull_request !== undefined && issue.pull_request !== null;
}

function serializeIssueMetadata(issue: ForgejoIssue) {
  return {
    state: issue.state,
    labels: JSON.stringify((issue.labels ?? []).map((l) => l.name)),
    assignees: JSON.stringify((issue.assignees ?? []).map((a) => a.login)),
    milestone: issue.milestone
      ? JSON.stringify({ title: issue.milestone.title, due_date: issue.milestone.due_on ?? null })
      : "",
    confidential: "false",
  };
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function repoPath(projectId: string): string {
  const [owner, repo] = projectId.split("/");
  if (!owner || !repo) throw new Error(`Forgejo project must be "owner/repo", got "${projectId}"`);
  return `${encodeURIComponent(owner)}/${encodeURIComponent(repo)}`;
}

// ─── HTTP client ──────────────────────────────────────────────────────────────

async function forgejoFetch<T>(url: string, token: string, projectId: string): Promise<T> {
  const maxRetries = 3;
  let lastError: Error | null = null;
  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    const res = await fetch(url, {
      headers: { Authorization: `token ${token}`, Accept: "application/json" },
    });
    if (res.status === 401 || res.status === 403) {
      throw new Error(
        `Forgejo token for project "${projectId}" is invalid or lacks access (HTTP ${res.status}). ` +
        `Ensure the token has the read:issue and read:repository scopes.`
      );
    }
    if (res.status === 404) {
      throw new Error(`Forgejo API error 404 Not Found for ${url}`);
    }
    if (!res.ok) {
      lastError = new Error(`Forgejo API error ${res.status} ${res.statusText} for ${url}`);
      if (attempt < maxRetries) {
        const retryAfter = parseInt(res.headers.get("Retry-After") ?? "", 10);
        await delay(Number.isFinite(retryAfter) ? retryAfter * 1_000 : 1_000 * (attempt + 1));
        continue;
      }
      throw lastError;
    }
    return res.json() as Promise<T>;
  }
  throw lastError ?? new Error(`Forgejo API request failed for ${url}`);
}

async function fetchAllIssuePages(baseUrl: string, token: string, projectId: string): Promise<ForgejoIssue[]> {
  const results: ForgejoIssue[] = [];
  for (let page = 1; ; page++) {
    const batch = await forgejoFetch<ForgejoIssue[]>(`${baseUrl}&limit=${PAGE_SIZE}&page=${page}`, token, projectId);
    results.push(...batch);
    if (batch.length < PAGE_SIZE) break;
  }
  return results;
}

// ─── Token validation ─────────────────────────────────────────────────────────

export async function validateForgejoToken(cfg: SourceConfig): Promise<void> {
  if (cfg.type !== "ticket") return;
  const c = cfg as TicketConfig;
  let token: string;
  try {
    token = resolveEnvRef(c.token);
  } catch {
    const varMatch = c.token.match(/\$\{([A-Z_][A-Z0-9_]*)\}/);
    const varName = varMatch ? varMatch[1] : c.token;
    throw markCallerFacing(new Error(
      `Token for Forgejo source "${c.project_id}" references env var ${varName} which is not set. ` +
      `Set it in your environment or in <DATA_DIR>/.env: ${varName}=<your-token>` +
      (varMatch ? daemonEnvRefRemedy(varName!, true) : "")
    ));
  }
  const api = forgejoApiBase(c.base_url);
  const res = await fetch(`${api}/repos/${repoPath(c.project_id)}`, {
    headers: { Authorization: `token ${token}`, Accept: "application/json" },
  });
  if (res.status === 401 || res.status === 403 || res.status === 404) {
    throw new Error(
      `Forgejo token for project "${c.project_id}" cannot read the repository (HTTP ${res.status}). ` +
      `Check the owner/repo name and that the token has the read:issue and read:repository scopes.`
    );
  }
  if (!res.ok) {
    throw new Error(`Forgejo API error ${res.status} ${res.statusText} during token validation`);
  }
}

// ─── Plugin ───────────────────────────────────────────────────────────────────

export class ForgejoIssuesPlugin implements SourcePlugin {
  readonly type = "ticket";
  readonly embeddingProfile = "text" as const;

  async scanSources(project: Project, source: Source, cursor?: string | null): Promise<Record<string, string>> {
    const cfg = ticketConfig(source);
    const token = resolveEnvRef(cfg.token);
    const api = forgejoApiBase(cfg.base_url);
    // 60s margin for clock skew, as in the other ticket plugins.
    const since = cursor ? new Date(Date.parse(cursor) - 60_000).toISOString() : null;
    let url = `${api}/repos/${repoPath(cfg.project_id)}/issues?state=all&type=issues`;
    if (since) url += `&since=${encodeURIComponent(since)}`;

    const issues = await fetchAllIssuePages(url, token, project.id);
    const map: Record<string, string> = {};
    for (const issue of issues) {
      if (isForgejoPullRequest(issue)) continue;
      map[`issues/${issue.number}`] = issue.updated_at;
    }
    return map;
  }

  async *fetchChunks(project: Project, source: Source, changed: Set<string>): AsyncGenerator<AnyChunk> {
    const cfg = ticketConfig(source);
    const token = resolveEnvRef(cfg.token);
    const api = forgejoApiBase(cfg.base_url);
    const repo = repoPath(cfg.project_id);

    for (const key of changed) {
      const number = key.replace("issues/", "");
      try {
        // The comments endpoint is unpaginated in Gitea 1.22: one call returns them all.
        const [issue, comments] = await Promise.all([
          forgejoFetch<ForgejoIssue>(`${api}/repos/${repo}/issues/${number}`, token, project.id),
          forgejoFetch<ForgejoComment[]>(`${api}/repos/${repo}/issues/${number}/comments`, token, project.id),
        ]);
        if (isForgejoPullRequest(issue)) continue;

        const meta = serializeIssueMetadata(issue);
        const emit = function* (
          itemPath: string,
          content: string,
          author: string,
          timestamp: string,
          itemType: string,
          itemUrl: string,
        ): Generator<KnowledgeChunk> {
          const lines = content.split("\n").map((l) => l + "\n");
          for (const chunk of chunkLines(lines)) {
            yield stampChunkId({
              project_id: project.id,
              source_id: source.source_id,
              item_path: itemPath,
              item_url: itemUrl,
              item_type: itemType,
              author,
              timestamp,
              content: chunk.content,
              state: meta.state,
              labels: meta.labels,
              assignees: meta.assignees,
              milestone: meta.milestone,
              confidential: meta.confidential,
            } satisfies RawKnowledgeChunk) as KnowledgeChunk;
          }
        };

        const issueBody = normalizeContent(`# ${issue.title}\n\n${issue.body?.trim() || ""}`.trim());
        yield* emit(`issues/${issue.number}`, issueBody, issue.user?.login ?? "unknown", issue.updated_at, "ticket", issue.html_url);

        for (const comment of comments ?? []) {
          const body = normalizeContent(comment.body?.trim() ?? "");
          if (!body) continue;
          yield* emit(
            `issues/${issue.number}#comment_${comment.id}`,
            body,
            comment.user?.login ?? "unknown",
            comment.created_at || issue.updated_at,
            "ticket_comment",
            comment.html_url || `${issue.html_url}#issuecomment-${comment.id}`,
          );
        }

        await delay(50);
      } catch (err) {
        if (err instanceof Error && err.message.includes("404")) {
          console.warn(`[scrybe] Forgejo issue '${key}' not found (404) — skipping`);
          continue;
        }
        throw err;
      }
    }
  }
}
