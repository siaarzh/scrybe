import { getDB, listBranches, listFullBuildIncomplete, resolveBranchForPath, resolveBranchForSearch } from "./branch-state.js";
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

const GIT_CACHE_TTL_MS = 5_000;
const _gitCache = new Map<string, { value: string | null; at: number }>();

/** Git answers per source root and ref, reused for a few seconds so a burst of searches does not spawn git each time. */
function cachedGit(key: string, read: () => string | null): string | null {
  const now = Date.now();
  const hit = _gitCache.get(key);
  if (hit && now - hit.at < GIT_CACHE_TTL_MS) return hit.value;
  const value = read();
  _gitCache.set(key, { value, at: now });
  for (const [k, v] of _gitCache) if (now - v.at >= GIT_CACHE_TTL_MS) _gitCache.delete(k);
  return value;
}

/** Only for tests. */
export function _clearCoverageGitCache(): void {
  _gitCache.clear();
}

function headBranch(rootPath: string): string {
  return cachedGit(JSON.stringify(["head", rootPath]), () => resolveBranchForPath(rootPath)) ?? "*";
}

function resolveCodeRef(rootPath: string, branch: string, pinned: Set<string>, head: string): string | null {
  const ref = pinned.has(branch) ? `origin/${branch}` : branch === head ? "HEAD" : branch;
  return cachedGit(JSON.stringify(["sha", rootPath, ref]), () => gitExec(["rev-parse", "--verify", ref], { cwd: rootPath }));
}

type CoverageDb = ReturnType<typeof getDB>;
type CoverageSource = ReturnType<typeof listProjects>[number]["sources"][number];

function coverageEntryFor(
  db: CoverageDb, now: number, projectId: string, source: CoverageSource, branch: string,
  ctx: { code: boolean; rootPath: string; head: string; pinned: Set<string> },
): CoverageEntry {
  const { code, rootPath, head, pinned } = ctx;
  const branchState = db.prepare("SELECT last_indexed_sha, last_indexed_at, full_started_at FROM branch_state WHERE project_id=? AND source_id=? AND branch=?")
    .get(projectId, source.source_id, branch) as CoverageInput["branch_state"];
  const tags = db.prepare("SELECT COUNT(DISTINCT file_path) AS n FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?")
    .get(projectId, source.source_id, branch) as { n: number };
  // A job with no branch indexes the source's HEAD branch, whether it names the source or covers the whole project.
  const job = db.prepare("SELECT * FROM jobs WHERE project_id=? AND type='reindex' AND (source_id IS NULL OR source_id=?) AND (branch=? OR (branch IS NULL AND ?=1)) ORDER BY status IN ('running','paused') DESC, queued_at DESC, rowid DESC LIMIT 1")
    .get(projectId, source.source_id, branch, branch === head ? 1 : 0) as JobRow | undefined;
  const done = code ? undefined : db.prepare("SELECT MAX(finished_at) AS at FROM jobs WHERE project_id=? AND type='reindex' AND status='done' AND (source_id=? OR source_id IS NULL) AND (branch='*' OR branch IS NULL)")
    .get(projectId, source.source_id) as { at: number | null };
  return deriveCoverageState({
    project_id: projectId, source_id: source.source_id, branch, kind: code ? "code" : "ticket",
    job, branch_state: branchState, tag_count: tags.n,
    head_sha: code ? resolveCodeRef(rootPath, branch, pinned, head) : null,
    last_done_at: done?.at, now, ticket_interval: ticketIdleMs(),
  });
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
      const head = code ? headBranch(rootPath) : "*";
      const pinned = new Set(source.pinned_branches ?? []);
      const branches = code
        ? [...new Set([head, ...pinned, ...listBranches(project.id, source.source_id), ...listFullBuildIncomplete(project.id, source.source_id)])].sort()
        : ["*"];
      for (const branch of branches) entries.push(coverageEntryFor(db, now, project.id, source, branch, { code, rootPath, head, pinned }));
    }
  }
  return entries;
}

export function getSearchCoverage(
  projectId: string,
  opts: { kind: "code" | "knowledge"; sourceIds?: string[]; branch?: string },
): CoverageEntry[] {
  const project = listProjects().find((p) => p.id === projectId);
  if (!project) return [];
  const db = getDB();
  const now = Date.now();
  const wanted = opts.kind === "code" ? "code" : "ticket";
  const entries: CoverageEntry[] = [];
  for (const source of project.sources) {
    if (source.source_config.type !== wanted) continue;
    if (opts.sourceIds && opts.sourceIds.length > 0 && !opts.sourceIds.includes(source.source_id)) continue;
    const code = wanted === "code";
    const rootPath = code ? (source.source_config as { root_path: string }).root_path : "";
    const head = code ? headBranch(rootPath) : "*";
    let branch = head;
    if (code && opts.branch) branch = resolveBranchForSearch(project.id, source.source_id, opts.branch) ?? opts.branch;
    if (branch === "*" && code) continue;
    entries.push(coverageEntryFor(db, now, project.id, source, branch, { code, rootPath, head, pinned: new Set(source.pinned_branches ?? []) }));
  }
  return entries;
}

function formatAge(ms: number): string {
  const minutes = Math.max(1, Math.round(ms / 60_000));
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.round(minutes / 60);
  return hours < 24 ? `${hours} h` : `${Math.round(hours / 24)} d`;
}

const PAUSE_TEXT: Record<string, string> = { cpu: "machine busy", memory: "low memory", heat: "machine hot" };

function describeEntry(e: CoverageEntry): string {
  const name = e.kind === "code" ? `${e.project_id}/${e.source_id}@${e.branch}` : `${e.project_id}/${e.source_id}`;
  const pct = e.percent !== undefined ? `${e.percent}%` : undefined;
  const age = e.age_ms != null ? formatAge(e.age_ms) : undefined;
  switch (e.state) {
    case "building": return `${name} is building${pct ? ` (${pct})` : ""}`;
    case "paused": {
      const reason = e.pause_reason ? PAUSE_TEXT[e.pause_reason] ?? e.pause_reason : undefined;
      return `${name} is paused${reason ? ` (${reason})` : ""}${pct ? ` at ${pct}` : ""}`;
    }
    case "interrupted": return `${name} was interrupted mid-rebuild`;
    case "stale":
      return e.kind === "code"
        ? `${name} is behind its branch${age ? ` (indexed ${age} ago)` : ""}`
        : `${name} is stale${age ? ` (last fetch ${age} ago)` : ""}`;
    case "not_indexed": return `${name} is not indexed, so these results are empty for it`;
    default: return "";
  }
}

export function buildIndexNote(entries: CoverageEntry[]): string | undefined {
  const parts = entries.filter((e) => e.state !== "complete").map(describeEntry);
  if (parts.length === 0) return undefined;
  const shown = parts.slice(0, 4);
  if (parts.length > 4) shown.push(`and ${parts.length - 4} more`);
  return `Index note: ${shown.join("; ")}; results may be missing or out of date.`;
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
