import { getDB, listBranches, listFullBuildIncomplete, resolveBranchForPath } from "./branch-state.js";
import { listProjects } from "./registry.js";
import { gitExec } from "./util/git-exec.js";
import { walkRepoFiles } from "./chunker.js";
import { scanRef } from "./plugins/code.js";
import type { JobRow } from "./jobs-store.js";

export type CoverageState = "paused" | "building" | "interrupted" | "not_indexed" | "stale" | "complete";

export interface CoverageEntry {
  project_id: string;
  source_id: string;
  branch: string;
  kind: "code" | "ticket";
  state: CoverageState;
  queued?: boolean;
  percent?: number;
  pause_reason?: string;
  indexed_sha?: string | null;
  head_sha?: string | null;
  last_indexed_at?: number | null;
  age_ms?: number | null;
  job_id?: string;
}

export interface CoverageInput {
  project_id: string;
  source_id: string;
  branch: string;
  kind: "code" | "ticket";
  job?: Pick<JobRow, "job_id" | "status" | "pause_reason" | "files_total" | "files_done"> | null;
  branch_state?: { last_indexed_sha: string; last_indexed_at: number | null; full_started_at: number | null } | null;
  tag_count: number;
  head_sha: string | null;
  last_done_at?: number | null;
  now: number;
  ticket_interval: number;
}

export function deriveCoverageState(input: CoverageInput): CoverageEntry {
  const { job, branch_state: branchState } = input;
  const indexedSha = branchState?.last_indexed_sha || null;
  const lastIndexedAt = input.kind === "code" ? branchState?.last_indexed_at ?? null : input.last_done_at ?? null;
  const entry: CoverageEntry = {
    project_id: input.project_id,
    source_id: input.source_id,
    branch: input.branch,
    kind: input.kind,
    state: "complete",
    ...(job?.status === "queued" && { queued: true }),
    ...(input.kind === "code" && { indexed_sha: indexedSha, head_sha: input.head_sha, last_indexed_at: lastIndexedAt }),
    ...(lastIndexedAt !== null && { age_ms: input.now - lastIndexedAt }),
  };
  if (job?.status === "paused" || job?.status === "running") {
    entry.state = job.status === "paused" ? "paused" : "building";
    entry.job_id = job.job_id;
    if (job.files_total && job.files_total > 0) entry.percent = Math.round(100 * (job.files_done ?? 0) / job.files_total);
    if (job.status === "paused" && job.pause_reason) entry.pause_reason = job.pause_reason;
  } else if (branchState?.full_started_at != null) {
    entry.state = "interrupted";
  } else if (input.tag_count === 0 && (input.kind === "code" ? !indexedSha : input.last_done_at == null)) {
    entry.state = "not_indexed";
  } else if (input.kind === "code") {
    if (indexedSha && input.head_sha && indexedSha !== input.head_sha) entry.state = "stale";
  } else if (input.last_done_at == null || input.now - input.last_done_at > 3 * input.ticket_interval) {
    entry.state = "stale";
  }
  return entry;
}

function ticketIdleMs(): number {
  const value = parseInt(process.env["SCRYBE_DAEMON_TICKET_IDLE_MS"] ?? "", 10);
  return value > 0 ? value : 60 * 60_000;
}

function resolveCodeRef(rootPath: string, branch: string, pinned: Set<string>, head: string): string | null {
  const ref = pinned.has(branch) ? `origin/${branch}` : branch === head ? "HEAD" : branch;
  return gitExec(["rev-parse", "--verify", ref], { cwd: rootPath });
}

export function getCoverage(projectId?: string): CoverageEntry[] {
  const db = getDB();
  const now = Date.now();
  const entries: CoverageEntry[] = [];
  for (const project of listProjects()) {
    if (projectId && project.id !== projectId) continue;
    for (const source of project.sources) {
      if (source.source_config.type !== "code" && source.source_config.type !== "ticket") continue;
      const code = source.source_config.type === "code";
      const rootPath = code ? (source.source_config as { root_path: string }).root_path : "";
      const head = code ? resolveBranchForPath(rootPath) : "*";
      const pinned = new Set(source.pinned_branches ?? []);
      const branches = code
        ? [...new Set([head, ...pinned, ...listBranches(project.id, source.source_id), ...listFullBuildIncomplete(project.id, source.source_id)])].sort()
        : ["*"];
      for (const branch of branches) {
        const branchState = db.prepare("SELECT last_indexed_sha, last_indexed_at, full_started_at FROM branch_state WHERE project_id=? AND source_id=? AND branch=?")
          .get(project.id, source.source_id, branch) as CoverageInput["branch_state"];
        const tags = db.prepare("SELECT COUNT(DISTINCT file_path) AS n FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?")
          .get(project.id, source.source_id, branch) as { n: number };
        const job = db.prepare("SELECT * FROM jobs WHERE project_id=? AND type='reindex' AND (source_id IS NULL OR (source_id=? AND (branch=? OR (branch IS NULL AND ?=1)))) ORDER BY status IN ('running','paused') DESC, queued_at DESC, rowid DESC LIMIT 1")
          .get(project.id, source.source_id, branch, branch === head ? 1 : 0) as JobRow | undefined;
        const done = code ? undefined : db.prepare("SELECT MAX(finished_at) AS at FROM jobs WHERE project_id=? AND type='reindex' AND status='done' AND (source_id=? OR source_id IS NULL) AND (branch='*' OR branch IS NULL)")
          .get(project.id, source.source_id) as { at: number | null };
        entries.push(deriveCoverageState({
          project_id: project.id, source_id: source.source_id, branch, kind: code ? "code" : "ticket",
          job, branch_state: branchState, tag_count: tags.n,
          head_sha: code ? resolveCodeRef(rootPath, branch, pinned, head) : null,
          last_done_at: done?.at, now, ticket_interval: ticketIdleMs(),
        }));
      }
    }
  }
  return entries;
}

export interface CoverageTree {
  folders: Array<{ path: string; indexed: number; total: number }>;
  missing: string[];
  missing_truncated?: boolean;
}

export async function getCoverageTree(input: { project_id: string; source_id: string; branch?: string; depth?: number }): Promise<CoverageTree> {
  const source = listProjects().find((p) => p.id === input.project_id)?.sources.find((s) => s.source_id === input.source_id);
  if (!source) throw new Error(`Source '${input.project_id}/${input.source_id}' not found`);
  if (source.source_config.type !== "code") throw new Error("The coverage tree view is for code sources only");
  const depth = input.depth ?? 2;
  if (!Number.isInteger(depth) || depth < 1 || depth > 4) throw new Error("Tree depth must be an integer from 1 to 4");
  const rootPath = (source.source_config as { root_path: string }).root_path;
  const head = resolveBranchForPath(rootPath);
  const branch = input.branch ?? head;
  const tagged = new Set((getDB().prepare("SELECT DISTINCT file_path FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?")
    .all(input.project_id, input.source_id, branch) as Array<{ file_path: string }>).map((row) => row.file_path));
  const paths: string[] = [];
  if (branch === head) {
    for (const file of walkRepoFiles(rootPath, input.project_id, input.source_id)) paths.push(file.relPath);
  } else {
    const pinned = new Set(source.pinned_branches ?? []);
    const ref = pinned.has(branch) ? `origin/${branch}` : branch;
    if (!gitExec(["rev-parse", "--verify", ref], { cwd: rootPath })) throw new Error(`Branch '${branch}' cannot be resolved`);
    for await (const file of scanRef(rootPath, ref, input.project_id, input.source_id)) paths.push(file.relPath);
  }
  const folders = new Map<string, { path: string; indexed: number; total: number }>();
  const missing: string[] = [];
  let missingCount = 0;
  for (const path of paths.sort()) {
    const indexed = tagged.has(path);
    if (!indexed) { missingCount++; if (missing.length < 50) missing.push(path); }
    const parts = path.split("/");
    for (let i = 1; i < parts.length && i <= depth; i++) {
      const folderPath = parts.slice(0, i).join("/");
      const folder = folders.get(folderPath) ?? { path: folderPath, indexed: 0, total: 0 };
      folder.total++;
      if (indexed) folder.indexed++;
      folders.set(folderPath, folder);
    }
  }
  return { folders: [...folders.values()].sort((a, b) => a.path.localeCompare(b.path)), missing, ...(missingCount > 50 && { missing_truncated: true }) };
}
