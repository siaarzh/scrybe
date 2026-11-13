/**
 * Durable job store — SQLite-backed job lifecycle state.
 * Lives in branch-tags.db alongside branch_tags.
 * Provides cross-process visibility: both daemon and MCP see the same rows.
 * In-memory AbortControllers and per-source task detail stay in jobs.ts.
 */
import { getDB } from "./branch-state.js";
import { listProjectsIfReadable } from "./registry.js";
import type { IndexMode, JobState } from "./types.js";

export type JobOrigin = "daemon" | "mcp" | "cli";
export type PersistentJobStatus =
  | "queued" | "running" | "paused" | "deferred_memory" | "done" | "failed" | "cancelled" | "interrupted";
export type PauseReason = "cpu" | "memory" | "heat";
export type JobType = "reindex" | "gc";

export interface JobRow {
  job_id: string;
  project_id: string;
  source_id: string | null;
  branch: string | null;
  mode: IndexMode;
  status: PersistentJobStatus;
  phase: string | null;
  queued_at: number;
  started_at: number | null;
  finished_at: number | null;
  error_message: string | null;
  origin: JobOrigin;
  type: JobType;
  result: string | null;
  /** Git ref the indexer reads content from, kept so a re-enqueued job reads the same ref. */
  content_ref?: string | null;
  pause_reason?: PauseReason | null;
  paused_at?: number | null;
  files_total?: number | null;
  files_done?: number | null;
  chunks_embedded?: number | null;
  /** How many times the start-up reconcile has re-queued this job's work; null for a first run. */
  requeue_attempt?: number | null;
}

export interface GcResult {
  orphans_deleted: number;
  bytes_freed: number;
  duration_ms: number;
}

type SQLVal = null | number | bigint | string | Uint8Array;

export function insertJob(row: JobRow): void {
  getDB().prepare(`
    INSERT INTO jobs
      (job_id, project_id, source_id, branch, mode, status, phase,
       queued_at, started_at, finished_at, error_message, origin, type, result, content_ref, requeue_attempt)
    VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
  `).run(
    row.job_id,
    row.project_id,
    row.source_id ?? null,
    row.branch ?? null,
    row.mode,
    row.status,
    row.phase ?? null,
    row.queued_at,
    row.started_at ?? null,
    row.finished_at ?? null,
    row.error_message ?? null,
    row.origin,
    row.type ?? "reindex",
    row.result ?? null,
    row.content_ref ?? null,
    row.requeue_attempt ?? null,
  );
}

/**
 * Get the timestamp of the last completed gc job for a project.
 * Returns null if no gc has completed for this project.
 * If `ignoreFailed` is true, only looks at completed (not failed) jobs.
 */
export function getLastGcTime(projectId: string, opts: { ignoreDebounceForFailed?: boolean } = {}): number | null {
  const db = getDB();
  if (opts.ignoreDebounceForFailed) {
    // Check if the last gc for this project FAILED
    const lastGc = db.prepare(`
      SELECT status, finished_at FROM jobs
      WHERE project_id = ? AND type = 'gc'
        AND status IN ('done', 'failed')
      ORDER BY finished_at DESC LIMIT 1
    `).get(projectId) as { status: string; finished_at: number } | undefined;
    if (lastGc?.status === "failed") {
      return null; // treat debounce as elapsed
    }
  }
  const row = db.prepare(`
    SELECT MAX(finished_at) as last_gc FROM jobs
    WHERE project_id = ? AND type = 'gc' AND status = 'done'
  `).get(projectId) as { last_gc: number | null } | undefined;
  return row?.last_gc ?? null;
}

export function updateJobStatus(
  jobId: string,
  updates: Partial<Pick<JobRow, "status" | "phase" | "started_at" | "finished_at" | "error_message" | "result" |
    "pause_reason" | "paused_at" | "files_total" | "files_done" | "chunks_embedded">>,
): void {
  const db = getDB();
  const sets: string[] = [];
  const vals: SQLVal[] = [];

  for (const [k, v] of Object.entries(updates)) {
    sets.push(`${k}=?`);
    vals.push((v ?? null) as SQLVal);
  }
  if (sets.length === 0) return;

  vals.push(jobId);
  db.prepare(`UPDATE jobs SET ${sets.join(",")} WHERE job_id=?`).run(...vals);
}

/** Mark a running job paused. Returns false when the row is not running. */
export function markJobPaused(jobId: string, reason: PauseReason, now = Date.now()): boolean {
  const r = getDB().prepare(
    "UPDATE jobs SET status='paused', pause_reason=?, paused_at=? WHERE job_id=? AND status='running'"
  ).run(reason, now, jobId) as unknown as { changes: number };
  return Number(r.changes) > 0;
}

/** Put a paused job back to running and clear its pause fields. Returns false when the row is not paused. */
export function markJobResumed(jobId: string): boolean {
  const r = getDB().prepare(
    "UPDATE jobs SET status='running', pause_reason=NULL, paused_at=NULL WHERE job_id=? AND status='paused'"
  ).run(jobId) as unknown as { changes: number };
  return Number(r.changes) > 0;
}

/** Park a running or paused job in SQLite so the next daemon start re-enqueues it. */
export function markJobDeferredMemory(jobId: string): boolean {
  const r = getDB().prepare(`
    UPDATE jobs SET status='deferred_memory', pause_reason=NULL, paused_at=NULL, error_message=?
    WHERE job_id=? AND status IN ('running','paused')
  `).run("deferred: daemon memory is high", jobId) as unknown as { changes: number };
  return Number(r.changes) > 0;
}

export function getJobRow(jobId: string): JobRow | null {
  const row = getDB().prepare("SELECT * FROM jobs WHERE job_id=?").get(jobId);
  return (row as unknown as JobRow | undefined) ?? null;
}

export function listJobRows(opts: {
  status?: string;
  projectId?: string;
  type?: JobType;
  limit?: number;
} = {}): JobRow[] {
  const where: string[] = [];
  const vals: SQLVal[] = [];

  if (opts.status) { where.push("status=?"); vals.push(opts.status); }
  if (opts.projectId) { where.push("project_id=?"); vals.push(opts.projectId); }
  if (opts.type) { where.push("type=?"); vals.push(opts.type); }

  const clause = where.length ? `WHERE ${where.join(" AND ")}` : "";
  vals.push(opts.limit ?? 200);

  return getDB()
    .prepare(`SELECT * FROM jobs ${clause} ORDER BY queued_at DESC LIMIT ?`)
    .all(...vals) as unknown as JobRow[];
}

/**
 * Mark pending gc jobs for given project IDs as cancelled (used by manual gc preemption).
 * Returns count of rows cancelled.
 */
export function cancelPendingGcJobs(projectIds: string[]): number {
  if (projectIds.length === 0) return 0;
  const db = getDB();
  const placeholders = projectIds.map(() => "?").join(",");
  const now = Date.now();
  const result = db.prepare(`
    UPDATE jobs SET status='cancelled', finished_at=?
    WHERE type='gc' AND status='queued'
      AND project_id IN (${placeholders})
  `).run(now, ...projectIds);
  return (result as unknown as { changes: number }).changes;
}

/** A job the start-up reconcile closed that should run again. */
export interface RequeueSpec {
  projectId: string;
  sourceId?: string;
  branch?: string;
  contentRef?: string;
  /**
   * The dead job's own mode, except a full run that had started embedding comes back incremental:
   * it had already cleared the branch's file hashes and saved them per file, so an incremental pass resumes it.
   */
  mode: IndexMode;
  /** Stored on the new job's row so the next start can stop re-queueing work that keeps dying. */
  requeueAttempt: number;
}

export interface ReconcileResult {
  interrupted: number;
  cancelled: number;
  sampleJobIds: string[];
  /** One entry per distinct project/source/branch among the closed daemon jobs whose project and source are still registered. */
  requeue?: RequeueSpec[];
  /** Closed jobs not re-queued because their work was already re-queued the maximum number of times. */
  requeueSkipped?: number;
}

const REQUEUE_MESSAGE = "interrupted by daemon restart";
const DEFERRED_REQUEUE_MESSAGE = "deferred for memory; re-queued after daemon restart";
const REQUEUE_LIMIT_MESSAGE = "interrupted by daemon restart; not re-queued after repeated interruptions";
/** Automatic re-runs allowed for one piece of work before the start-up reconcile gives up on it. */
export const MAX_REQUEUE_ATTEMPTS = 2;

/**
 * Close jobs queued before `beforeEpochMs`: `interrupted`, or `cancelled` if the project is gone.
 * `paused` counts as `running`; `deferred_memory` rows are closed as interrupted and handed back for re-queueing.
 */
export function reconcileOrphanedJobs(beforeEpochMs: number): ReconcileResult {
  const db = getDB();
  // An unreadable registry lists nothing; never call every project removed on that basis.
  const projects = listProjectsIfReadable();
  const readable = projects !== null;
  const projectIds = (projects ?? []).map((p) => p.id);
  // "*" is the reindex_all job's project id.
  const ids = [...projectIds, "*"];
  const marks = ids.map(() => "?").join(",");
  const registered = readable ? `project_id IN (${marks})` : "1";
  const removed = readable ? `project_id NOT IN (${marks})` : "0";
  const idParams = readable ? ids : [];
  const pending = "status IN ('queued','running','paused') AND queued_at < ?";
  const deferred = "status='deferred_memory' AND queued_at < ?";

  const sourcesByProject = new Map((projects ?? []).map((p) => [p.id, new Set(p.sources.map((s) => s.source_id))]));
  const now = Date.now();
  let sample: Array<{ job_id: string }>;
  let toRequeue: JobRow[];
  let interrupted: { changes: number };
  let deferredClosed: { changes: number };
  let cancelled: { changes: number };
  let skipped = 0;
  db.exec("BEGIN IMMEDIATE");
  try {
    sample = db.prepare(`SELECT job_id FROM jobs WHERE (${pending}) OR (${deferred}) ORDER BY queued_at LIMIT 5`)
      .all(beforeEpochMs, beforeEpochMs) as Array<{ job_id: string }>;
    // In-process CLI/MCP runs may still be alive in their own process; only daemon jobs are re-run here.
    toRequeue = readable
      ? db.prepare(`
          SELECT * FROM jobs
          WHERE ((${pending}) OR (${deferred})) AND type='reindex' AND origin='daemon' AND project_id!='*' AND ${registered}
          ORDER BY queued_at
        `).all(beforeEpochMs, beforeEpochMs, ...idParams) as unknown as JobRow[]
      : [];
    interrupted = db.prepare(`
      UPDATE jobs SET status='interrupted', error_message=?, finished_at=?
      WHERE ${pending} AND ${registered}
    `).run(REQUEUE_MESSAGE, now, beforeEpochMs, ...idParams) as unknown as { changes: number };
    deferredClosed = db.prepare(`
      UPDATE jobs SET status='interrupted', error_message=?, finished_at=?
      WHERE ${deferred} AND ${registered}
    `).run(DEFERRED_REQUEUE_MESSAGE, now, beforeEpochMs, ...idParams) as unknown as { changes: number };
    cancelled = db.prepare(`
      UPDATE jobs SET status='cancelled', error_message='project no longer exists (zombie cleanup)', finished_at=?
      WHERE ((${pending}) OR (${deferred})) AND ${removed}
    `).run(now, beforeEpochMs, beforeEpochMs, ...idParams) as unknown as { changes: number };
    toRequeue = toRequeue.filter((row) => !row.source_id || sourcesByProject.get(row.project_id)?.has(row.source_id));
    const exhausted = toRequeue.filter((row) => (row.requeue_attempt ?? 0) >= MAX_REQUEUE_ATTEMPTS);
    const markExhausted = db.prepare("UPDATE jobs SET error_message=? WHERE job_id=?");
    for (const row of exhausted) markExhausted.run(REQUEUE_LIMIT_MESSAGE, row.job_id);
    skipped = exhausted.length;
    db.exec("COMMIT");
  } catch (err) {
    db.exec("ROLLBACK");
    throw err;
  }

  const byKey = new Map<string, RequeueSpec>();
  for (const row of toRequeue) {
    const attempt = row.requeue_attempt ?? 0;
    if (attempt >= MAX_REQUEUE_ATTEMPTS) continue;
    const mode: IndexMode = row.mode === "full" && row.files_total == null ? "full" : "incremental";
    const key = JSON.stringify([row.project_id, row.source_id, row.branch]);
    const prev = byKey.get(key);
    if (prev) {
      // Several dead jobs for one branch become one run: full if any needs it, counted as the most-retried one.
      if (mode === "full") prev.mode = "full";
      prev.requeueAttempt = Math.max(prev.requeueAttempt, attempt + 1);
      continue;
    }
    byKey.set(key, {
      projectId: row.project_id,
      ...(row.source_id && { sourceId: row.source_id }),
      ...(row.branch && { branch: row.branch }),
      ...(row.content_ref && { contentRef: row.content_ref }),
      mode,
      requeueAttempt: attempt + 1,
    });
  }

  return {
    interrupted: Number(interrupted.changes) + Number(deferredClosed.changes),
    cancelled: Number(cancelled.changes),
    sampleJobIds: sample.map((r) => r.job_id),
    requeue: [...byKey.values()],
    requeueSkipped: skipped,
  };
}

export function getQueueStatus(projectId?: string): { running: JobRow[]; queued: JobRow[] } {
  const db = getDB();
  const filter = projectId ? "AND project_id=?" : "";
  const vals: SQLVal[] = projectId ? [projectId] : [];

  const running = db
    .prepare(`SELECT * FROM jobs WHERE status IN ('running','paused') ${filter} ORDER BY started_at`)
    .all(...vals) as unknown as JobRow[];
  const queued = db
    .prepare(`SELECT * FROM jobs WHERE status='queued' ${filter} ORDER BY queued_at`)
    .all(...vals) as unknown as JobRow[];

  return { running, queued };
}

/** Retain last 1000 terminal jobs OR last 7 days, whichever is larger. */
export function pruneOldJobs(): void {
  const db = getDB();
  const sevenDaysAgo = Date.now() - 7 * 24 * 60 * 60 * 1000;
  db.prepare(`
    DELETE FROM jobs
    WHERE status IN ('done','failed','cancelled','interrupted')
      AND finished_at < ?
      AND job_id NOT IN (
        SELECT job_id FROM jobs
        WHERE status IN ('done','failed','cancelled','interrupted')
        ORDER BY queued_at DESC LIMIT 1000
      )
  `).run(sevenDaysAgo);
}

/** Convert a SQLite row to JobState (tasks will be empty — use in-memory map for active jobs). */
export function jobRowToState(row: JobRow): JobState {
  return {
    job_id: row.job_id,
    project_id: row.project_id,
    source_id: row.source_id ?? undefined,
    mode: row.mode,
    status: row.status as JobState["status"],
    tasks: [],
    started_at: row.started_at ?? row.queued_at,
    finished_at: row.finished_at ?? null,
    error: row.error_message ?? null,
    pause_reason: row.pause_reason ?? null,
    paused_at: row.paused_at ?? null,
    files_total: row.files_total ?? null,
    files_done: row.files_done ?? null,
    chunks_embedded: row.chunks_embedded ?? null,
    // Surface type and result so the formatter can render gc jobs correctly.
    type: row.type ?? "reindex",
    result: row.result ?? null,
  } as JobState & { type: string; result: string | null };
}
