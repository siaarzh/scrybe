/**
 * Daemon job queue — Phase 3.
 * Wraps jobs.ts with:
 *   - Cross-project concurrency cap (max cpu/2)
 *   - Per-project serialization (no two jobs for the same project run simultaneously)
 *   - JSONL durable log with 10 MB rotation (daemon-log.jsonl)
 *   - SSE / ring-buffer event emission via injected pushEvent
 *
 * pushEvent is injected rather than imported to avoid a circular dependency with
 * http-server.ts (which imports queue.ts for getQueueStats).
 */
import { randomBytes } from "node:crypto";
import { cpus } from "node:os";
import { appendFileSync, existsSync, renameSync, statSync } from "node:fs";
import { join } from "node:path";
import { config } from "../config.js";
import { submitJob, submitSourceJob, getJobStatus, deferJobForMemory } from "../jobs.js";
import type { JobPriority } from "../host-brake.js";
import { insertJob, updateJobStatus, cancelPendingGcJobs, findRequeueQuarantine } from "../jobs-store.js";
import { getProject, getSource, resolveEmbeddingConfig } from "../registry.js";
import { diagEmit } from "./events.js";
import { sampleNow, createSpanRssTracker } from "./mem-sampler.js";
import type { DaemonEvent } from "./http-server.js";
import type { IndexMode } from "../types.js";
import type { JobType } from "../jobs-store.js";

// ─── Config ───────────────────────────────────────────────────────────────

const MAX_CONCURRENT = (() => {
  const env = parseInt(process.env["SCRYBE_DAEMON_MAX_CONCURRENT"] ?? "", 10);
  return env > 0 ? env : Math.max(1, Math.floor(cpus().length / 2));
})();

const MAX_QUEUE_DEPTH = (() => {
  const env = parseInt(process.env["SCRYBE_DAEMON_MAX_QUEUE_DEPTH"] ?? "", 10);
  return env > 0 ? env : 1000; // default 1000 pending jobs; 0 = disabled
})();

const MAX_LOG_BYTES = 10 * 1024 * 1024; // 10 MB

// ─── Types ────────────────────────────────────────────────────────────────

export interface QueueRequest {
  projectId: string;
  sourceId?: string;
  branch?: string;
  /**
   * Git ref used to read content (git ls-tree / rev-parse).
   * When present, the indexer reads from this ref while `branch` is the stored label.
   * Set to `origin/<branch>` for pinned branches so upstream is always the content source.
   */
  contentRef?: string;
  mode?: IndexMode;
  type?: JobType;
  gcOptions?: { mode: "grace" | "purge" };
  /** Defaults to background. on_demand runs start at all cores until other programs need them. */
  priority?: JobPriority;
  /** False for --no-brake: never pause or cap this run. */
  brake?: boolean;
  /** Set when the start-up reconcile re-queues a dead job; stored on the new row. */
  requeueAttempt?: number;
  /** A person started this run (daemon refresh, ignore wizard, add_source, init); the re-queue quarantine never drops it. */
  manual?: boolean;
  /** Drop the request while a job for the same project, source and branch is running or paused here. */
  skipIfActive?: boolean;
  /** Called synchronously when `enqueue` drops the request; `jobId` is the job that caused the drop. */
  onDropped?: (reason: DropReason, jobId: string) => void;
}

/** Why `enqueue` dropped a request instead of queueing it. */
export type DropReason = "quarantined" | "active";

interface PendingItem extends QueueRequest {
  jobId: string;
  resolve: (jobId: string) => void;
  reject: (err: Error) => void;
}

interface ActiveEntry extends QueueRequest {
  jobId: string;
  startedAt: string;
  timer: ReturnType<typeof setInterval>;
  /** RSS at the moment the job was dequeued (for activity-span peakRssBytes). */
  startRssBytes?: number;
  /** Active embedding provider type for this job's primary source. */
  providerType?: "local" | "api";
}

// ─── Module state ─────────────────────────────────────────────────────────

let _pushEvent: ((ev: DaemonEvent) => void) | null = null;
let _pending: PendingItem[] = [];
let _active = new Map<string, ActiveEntry>(); // jobId → entry

/** Job lifecycle event hook — fired for any projectId on submit, complete, or fail. */
export type QueueJobEventType = "submitted" | "completed" | "failed" | "cancelled";
export type QueueJobEventCallback = (projectId: string, jobId: string, eventType: QueueJobEventType, req: QueueRequest) => void;
let _jobEventCallbacks: QueueJobEventCallback[] = [];

// ─── Public API ───────────────────────────────────────────────────────────

/** Wire in the SSE emitter. Must be called before enqueue(). */
export function initQueue(opts: { pushEvent: (ev: DaemonEvent) => void }): void {
  _pushEvent = opts.pushEvent;
}

/** Register a callback for job lifecycle events (submitted/completed/failed/cancelled). */
export function onQueueJobEvent(cb: QueueJobEventCallback): void {
  _jobEventCallbacks.push(cb);
}

/**
 * Cancel pending (not-yet-started) jobs of a given type, optionally scoped to project IDs.
 * Does NOT cancel active (running) jobs — they finish cleanly.
 * Returns count of items removed from the in-memory pending queue.
 */
export function cancelPendingByType(type: JobType, projectIds?: string[]): number {
  const before = _pending.length;
  const cancelledJobIds: string[] = [];

  _pending = _pending.filter((item) => {
    const typeMatch = (item.type ?? "reindex") === type;
    const scopeMatch = !projectIds || projectIds.includes(item.projectId);
    if (typeMatch && scopeMatch) {
      cancelledJobIds.push(item.jobId);
      item.reject(new Error("Cancelled by manual gc"));
      return false;
    }
    return true;
  });

  // Also mark them cancelled in SQLite
  if (cancelledJobIds.length > 0 && projectIds) {
    try { cancelPendingGcJobs(projectIds); } catch { /* non-fatal */ }
  } else if (cancelledJobIds.length > 0) {
    // No scope — cancel all pending gc in SQLite
    try { cancelPendingGcJobs(cancelledJobIds.map(() => "*")); } catch { /* non-fatal */ }
  }

  return before - _pending.length;
}

/** Returns current queue depth and concurrency cap. Used by /status. */
export function getQueueStats(): { active: number; pending: number; maxConcurrent: number } {
  return { active: _active.size, pending: _pending.length, maxConcurrent: MAX_CONCURRENT };
}

/**
 * Returns the count of currently active jobs whose type is "reindex".
 * gc and other job types are explicitly excluded.
 * Used by LifecycleManager to veto idle-shutdown while a reindex is in flight.
 */
export function getActiveReindexCount(): number {
  let count = 0;
  for (const entry of _active.values()) {
    if ((entry.type ?? "reindex") === "reindex") count++;
  }
  return count;
}

export interface SubmitResult {
  jobId: string;
  status: "queued" | "running" | "rejected";
  queuePosition?: number;
  duplicateOfPending: boolean;
  backpressured?: boolean; // true if rejected due to queue depth cap
  /** True when a background request was dropped because restarts kept interrupting this work; jobId is the job that gave up. */
  quarantined?: boolean;
}

/**
 * Submit a job to the queue immediately — returns without waiting for the job to start.
 * Use this from HTTP handlers so /kick never hangs.
 *
 * Returns status "rejected" if the queue depth cap is exceeded.
 */
export function submitToQueue(req: QueueRequest): SubmitResult {
  const covering = findCoveringJob(req);
  if (covering) {
    return {
      jobId: covering.jobId,
      status: covering.status,
      queuePosition: covering.status === "queued" ? _pending.findIndex((p) => p.jobId === covering.jobId) : undefined,
      duplicateOfPending: true,
    };
  }
  const quarantinedBy = findQuarantine(req);
  if (quarantinedBy) return { jobId: quarantinedBy, status: "rejected", duplicateOfPending: false, quarantined: true };

  // Check queue depth cap before accepting
  if (MAX_QUEUE_DEPTH > 0 && _pending.length >= MAX_QUEUE_DEPTH) {
    diagEmit({
      event: "queue.backpressure",
      level: "warn",
      detail: {
        currentDepth: _pending.length,
        maxDepth: MAX_QUEUE_DEPTH,
        projectId: req.projectId,
        sourceId: req.sourceId ?? null,
        type: req.type ?? "reindex",
      },
    });
    const rejectJobId = randomBytes(4).toString("hex");
    return { jobId: rejectJobId, status: "rejected", duplicateOfPending: false, backpressured: true };
  }

  const jobId = randomBytes(4).toString("hex");
  const now = Date.now();

  // Write to SQLite as "queued" so it's visible to list_jobs immediately
  try {
    insertJob({
      job_id: jobId,
      project_id: req.projectId,
      source_id: req.sourceId ?? null,
      branch: req.branch ?? null,
      mode: req.mode ?? "incremental",
      status: "queued",
      phase: null,
      queued_at: now,
      started_at: null,
      finished_at: null,
      error_message: null,
      origin: "daemon",
      type: req.type ?? "reindex",
      result: null,
      content_ref: req.contentRef ?? null,
      requeue_attempt: req.requeueAttempt ?? null,
    });
  } catch { /* non-fatal */ }

  const item: PendingItem = { ...req, jobId, resolve: () => {}, reject: () => {} };
  _pending.push(item);
  fireJobEventCallbacks(req.projectId, jobId, "submitted", req);
  drain();

  if (_active.has(jobId)) {
    return { jobId, status: "running", duplicateOfPending: false };
  }
  const queuePosition = _pending.findIndex((p) => p.jobId === jobId);
  return { jobId, status: "queued", queuePosition: queuePosition >= 0 ? queuePosition : undefined, duplicateOfPending: false };
}

/**
 * Submit a job through the queue.
 * Resolves with the job_id once the job STARTS (not when it completes).
 * If the project is currently busy or MAX_CONCURRENT is reached, the request
 * waits in the pending list until a slot opens.
 *
 * Rejects with an error if the queue depth cap is exceeded.
 */
export function enqueue(req: QueueRequest): Promise<string> {
  const covering = findCoveringJob(req);
  if (covering) return Promise.resolve(covering.jobId);
  const activeId = req.skipIfActive ? findActiveJob(req) : null;
  if (activeId) {
    req.onDropped?.("active", activeId);
    return Promise.resolve(activeId);
  }
  const quarantinedBy = findQuarantine(req);
  if (quarantinedBy) {
    req.onDropped?.("quarantined", quarantinedBy);
    return Promise.resolve(quarantinedBy);
  }

  // Check queue depth cap before accepting
  if (MAX_QUEUE_DEPTH > 0 && _pending.length >= MAX_QUEUE_DEPTH) {
    diagEmit({
      event: "queue.backpressure",
      level: "warn",
      detail: {
        currentDepth: _pending.length,
        maxDepth: MAX_QUEUE_DEPTH,
        projectId: req.projectId,
        sourceId: req.sourceId ?? null,
        type: req.type ?? "reindex",
      },
    });
    return Promise.reject(new Error(`Queue at capacity (${_pending.length}/${MAX_QUEUE_DEPTH})`));
  }

  const jobId = randomBytes(4).toString("hex");
  // The row makes the job durable, so a crash or a pause can find and re-enqueue it.
  try {
    insertJob({
      job_id: jobId,
      project_id: req.projectId,
      source_id: req.sourceId ?? null,
      branch: req.branch ?? null,
      mode: req.mode ?? "incremental",
      status: "queued",
      phase: null,
      queued_at: Date.now(),
      started_at: null,
      finished_at: null,
      error_message: null,
      origin: "daemon",
      type: req.type ?? "reindex",
      result: null,
      content_ref: req.contentRef ?? null,
      requeue_attempt: req.requeueAttempt ?? null,
    });
  } catch { /* non-fatal */ }
  return new Promise<string>((resolve, reject) => {
    _pending.push({ ...req, jobId, resolve, reject });
    fireJobEventCallbacks(req.projectId, jobId, "submitted", req);
    drain();
  });
}

/**
 * An already queued reindex for the same project, source, branch and content ref that makes the request redundant.
 * An incremental request is covered by any queued run; a full request only by a queued full.
 * A running job never covers a request: it may already have passed files that changed since it started.
 */
function findCoveringJob(req: QueueRequest): { jobId: string; status: "queued" } | null {
  if ((req.type ?? "reindex") !== "reindex") return null;
  const wantFull = (req.mode ?? "incremental") === "full";
  const same = (x: QueueRequest): boolean =>
    (x.type ?? "reindex") === "reindex" &&
    x.projectId === req.projectId &&
    x.sourceId === req.sourceId &&
    x.branch === req.branch &&
    (x.contentRef ?? null) === (req.contentRef ?? null);

  for (const p of _pending) {
    if (same(p) && (!wantFull || p.mode === "full")) {
      // A request someone asked for upgrades the queued run it folds into.
      if (req.priority === "on_demand") p.priority = "on_demand";
      if (req.brake === false) p.brake = false;
      return { jobId: p.jobId, status: "queued" };
    }
  }
  return null;
}

/** A running or paused reindex here for the same project, source and branch, whatever git ref it reads. */
function findActiveJob(req: QueueRequest): string | null {
  if ((req.type ?? "reindex") !== "reindex") return null;
  for (const e of _active.values()) {
    if ((e.type ?? "reindex") === "reindex" && e.projectId === req.projectId && e.sourceId === req.sourceId && e.branch === req.branch) {
      return e.jobId;
    }
  }
  return null;
}

/** Quarantines already logged, one entry per job that gave up and piece of work. */
let _quarantineWarned = new Set<string>();

/**
 * For a background reindex request whose work the start-up reconcile recently gave up on, the job id that gave up.
 * On-demand and person-started requests and the reconcile's own re-queues are never dropped.
 */
function findQuarantine(req: QueueRequest): string | null {
  if ((req.type ?? "reindex") !== "reindex" || req.priority === "on_demand" || req.manual || req.requeueAttempt !== undefined) return null;
  let jobId: string | null;
  try {
    jobId = findRequeueQuarantine(req);
  } catch {
    return null;
  }
  if (!jobId) return null;
  const warnKey = JSON.stringify([jobId, req.projectId, req.sourceId ?? null, req.branch ?? null, req.contentRef ?? null]);
  if (_quarantineWarned.has(warnKey)) return jobId;
  _quarantineWarned.add(warnKey);
  emit({
    ts: new Date().toISOString(),
    level: "warn",
    event: "watcher.event",
    projectId: req.projectId,
    sourceId: req.sourceId,
    branch: req.branch,
    detail: {
      phase: "queue", dropped: true, contentRef: req.contentRef ?? null, quarantinedBy: jobId,
      reason: "daemon restarts kept interrupting this work; background runs resume after a successful run or in 6 hours",
    },
  });
  return jobId;
}

/**
 * Stop an active job and park it in SQLite as deferred_memory, freeing its queue slot so the
 * pending count can reach zero. The next daemon start re-enqueues it. Returns false for an unknown job.
 */
export function deferActiveJobForMemory(jobId: string): boolean {
  const entry = _active.get(jobId);
  if (!entry || !deferJobForMemory(jobId)) return false;
  clearInterval(entry.timer);
  _active.delete(jobId);
  emit({
    ts: new Date().toISOString(),
    level: "warn",
    event: "job.deferred",
    projectId: entry.projectId,
    sourceId: entry.sourceId,
    branch: entry.branch,
    detail: { jobId, reason: "memory" },
  });
  drain();
  return true;
}

/** Return pending jobs (queued but not yet started). Used by /status and queue_status. */
export function getPending(): Array<{ jobId: string; projectId: string; sourceId?: string; mode: IndexMode; queuedAt?: number }> {
  return _pending.map((p) => ({
    jobId: p.jobId,
    projectId: p.projectId,
    sourceId: p.sourceId,
    mode: p.mode ?? "incremental",
  }));
}

/**
 * Active jobs the shutdown drain waits for: everything active except paused reindex jobs,
 * which the next start re-queues anyway.
 */
export function getDrainBlockingCounts(): { active: number; reindex: number } {
  let active = 0;
  let reindex = 0;
  for (const entry of _active.values()) {
    const isReindex = (entry.type ?? "reindex") === "reindex";
    if (isReindex && getJobStatus(entry.jobId)?.status === "paused") continue;
    active++;
    if (isReindex) reindex++;
  }
  return { active, reindex };
}

/** Drain all pending items and stop all watch timers. Call on daemon shutdown. */
export function stopQueue(): void {
  for (const entry of _active.values()) clearInterval(entry.timer);
  _active.clear();

  for (const item of _pending) item.reject(new Error("Queue stopped"));
  _pending = [];
  _quarantineWarned = new Set();
}

/** Only for tests — resets module-level state so each test starts clean. */
export function _resetForTests(): void {
  stopQueue();
  _pushEvent = null;
  _jobEventCallbacks = [];
}

// ─── Internal ─────────────────────────────────────────────────────────────

function activeProjectIds(): Set<string> {
  const ids = new Set<string>();
  for (const e of _active.values()) ids.add(e.projectId);
  return ids;
}

function drain(): void {
  while (_active.size < MAX_CONCURRENT && _pending.length > 0) {
    const busy = activeProjectIds();
    const idx = _pending.findIndex((r) => !busy.has(r.projectId));
    if (idx === -1) break;

    const item = _pending.splice(idx, 1)[0];
    const startedAt = new Date().toISOString();
    const jobType = item.type ?? "reindex";

    // A3: Fail-fast on phantom project — project may have been removed between
    // submitToQueue and drain. Defense-in-depth for edge cases A1/A2 miss.
    // Only check if projects.json exists (skip on fresh install / test env without registry).
    try {
      const registryPath = join(config.dataDir, "projects.json");
      if (existsSync(registryPath) && !getProject(item.projectId)) {
        try {
          updateJobStatus(item.jobId, {
            status: "failed",
            finished_at: Date.now(),
            error_message: "project no longer exists",
          });
        } catch { /* non-fatal */ }
        emit({
          ts: startedAt,
          level: "warn",
          event: "job.failed",
          projectId: item.projectId,
          detail: { jobId: item.jobId, type: jobType, skippedOrphan: true, reason: "project no longer exists" },
        });
        item.resolve(item.jobId); // resolve so callers don't hang
        fireJobEventCallbacks(item.projectId, item.jobId, "failed", item);
        continue;
      }
    } catch { /* registry read failure — proceed normally */ }

    if (jobType === "gc") {
      // GC jobs are dispatched to the gc handler asynchronously;
      // we track them ourselves in _active.
      const gcJobId = item.jobId;
      item.resolve(gcJobId);

      // Update SQLite row to "running"
      try {
        updateJobStatus(gcJobId, { status: "running", started_at: Date.now() });
      } catch { /* non-fatal */ }

      emit({
        ts: startedAt, level: "info", event: "job.started",
        projectId: item.projectId, sourceId: item.sourceId,
        detail: { jobId: gcJobId, type: "gc", gcMode: item.gcOptions?.mode ?? "grace" },
      });

      const timer = setInterval(() => {
        // GC jobs use a flag stored in _active — we resolve when the async work sets it
        const entry = _active.get(gcJobId);
        if (!entry || !(entry as any)._gcDone) return;

        clearInterval(timer);
        _active.delete(gcJobId);
        drain();
      }, 200);

      const entry: ActiveEntry = {
        ...item,
        jobId: gcJobId,
        startedAt,
        timer,
      };
      _active.set(gcJobId, entry);

      // Run the gc handler asynchronously
      runGcJob(item, gcJobId, startedAt);
      continue;
    }

    // Reindex job — delegate to jobs.ts

    // Capture start RSS and embedding provider for the activity-span telemetry.
    const startSample = sampleNow();
    const providerType = resolveReindexProvider(item.projectId, item.sourceId);
    // Per-span high-water-mark tracker (Plan 109 Phase 2) — sampled on every
    // status-poll tick below (200ms cadence) so the eventual peakRssBytes
    // reflects the span's interior instead of just start/end.
    const rssTracker = createSpanRssTracker(startSample.rssBytes);

    const runOptions = { priority: item.priority ?? "background", ...(item.brake === false && { brake: false }) };
    const result = item.sourceId
      ? submitSourceJob(item.projectId, item.sourceId, item.mode ?? "incremental", item.branch, item.jobId, item.contentRef, runOptions)
      : submitJob(item.projectId, item.mode ?? "incremental", undefined, item.branch, item.jobId, item.contentRef, runOptions);

    if (typeof result !== "string") {
      // jobs.ts says already_running — project added to active via an out-of-band submitJob call;
      // re-queue and wait for it to finish before retrying
      _pending.unshift({ ...item });
      break;
    }

    const jobId = result;
    item.resolve(jobId);

    emit({
      ts: startedAt, level: "info", event: "job.started",
      projectId: item.projectId, sourceId: item.sourceId, branch: item.branch,
      detail: { jobId, mode: item.mode ?? "incremental" },
    });

    const timer = setInterval(() => {
      // Sample every tick (not just at completion) so the tracker actually
      // observes the span's interior — a spike that rises and subsides
      // between polls would otherwise go unrecorded.
      rssTracker.sample();

      const status = getJobStatus(jobId);
      if (!status || status.status === "running" || status.status === "paused") return;

      clearInterval(timer);
      _active.delete(jobId);

      const durationMs =
        status.finished_at != null && status.started_at != null
          ? status.finished_at - status.started_at
          : undefined;

      const eventName: DaemonEvent["event"] =
        status.status === "done" ? "job.completed"
        : status.status === "cancelled" ? "job.cancelled"
        : "job.failed";

      const reqCopy = item;
      fireJobEventCallbacks(
        item.projectId, jobId,
        status.status === "done" ? "completed" : status.status === "failed" ? "failed" : "cancelled",
        reqCopy
      );

      emit({
        ts: new Date().toISOString(),
        level: status.status === "failed" ? "error" : "info",
        event: eventName,
        projectId: item.projectId,
        sourceId: item.sourceId,
        branch: item.branch,
        durationMs,
        ...(status.error ? { error: { message: status.error } } : {}),
        detail: { jobId },
      });

      // Emit reindex activity span for memory telemetry (Plan 92 Phase 1).
      // peakRssBytes (Plan 109 Phase 2) is a true intra-span high-water mark —
      // rssTracker.sample() below folds in one last reading taken right at
      // completion, on top of every 200ms poll tick sampled above.
      rssTracker.sample();
      const endSample = sampleNow();
      const activeEntry = _active.get(jobId); // may already be deleted above
      const spanStartRss = activeEntry?.startRssBytes ?? startSample.rssBytes;
      diagEmit({
        event: "activity-span",
        level: "info",
        spanType: "reindex",
        projectId: item.projectId,
        sourceId: item.sourceId ?? null,
        jobId,
        mode: item.mode ?? "incremental",
        durationMs,
        outcome: status.status === "done" ? "ok" : status.status === "cancelled" ? "cancelled" : "error",
        startRssBytes: spanStartRss,
        peakRssBytes: rssTracker.peakRssBytes(),
        endRssBytes: endSample.rssBytes,
        provider: activeEntry?.providerType ?? providerType ?? null,
      });

      drain();
    }, 200);

    _active.set(jobId, {
      ...item,
      jobId,
      startedAt,
      timer,
      startRssBytes: startSample.rssBytes,
      providerType,
    });
  }
}

async function runGcJob(item: PendingItem, gcJobId: string, _startedAt: string): Promise<void> {
  const { runGcJobHandler } = await import("./gc-handler.js");
  const gcMode = item.gcOptions?.mode ?? "grace";
  // "grace" mode = auto-triggered gc; "purge" = user-explicit
  const isAutoTrigger = gcMode === "grace";

  try {
    const gcResult = await runGcJobHandler({
      projectId: item.projectId,
      sourceId: item.sourceId,
      mode: gcMode,
    });

    // Post-gc health probe — instrumentation only, no auto-repair.
    // If corruption is detected here it means gc itself introduced it, which is
    // the forensic signal Plan 40 needs. Log loudly but don't interfere.
    void (async () => {
      try {
        const { getProject } = await import("../registry.js");
        const { getTableHealth, invalidateHealthCache } = await import("../vector-store.js");
        const { getExpectedDimensions } = await import("../health-probe.js");
        const { resolveEmbeddingConfig, assignTableName } = await import("../registry.js");
        const { getPlugin } = await import("../plugins/index.js");
        const project = getProject(item.projectId);
        if (!project) return;
        const sourcesToCheck = item.sourceId
          ? project.sources.filter((s) => s.source_id === item.sourceId)
          : project.sources;
        for (const sourceRaw of sourcesToCheck) {
          const source = assignTableName(item.projectId, sourceRaw);
          const tableName = source.table_name;
          if (!tableName) continue;
          const embConfig = resolveEmbeddingConfig(source);
          let pluginProfile: "code" | "knowledge" = "code";
          try { const pl = getPlugin(source.source_config.type); pluginProfile = pl.embeddingProfile === "code" ? "code" : "knowledge"; } catch { /* unknown */ }
          const expDims = getExpectedDimensions(pluginProfile) ?? embConfig.dimensions;
          invalidateHealthCache(tableName);
          const health = await getTableHealth(tableName, { force: true, expectedDimensions: expDims });
          if (health.state === "corrupt") {
            emit({
              ts: new Date().toISOString(), level: "error", event: "health.post-gc-corruption-detected",
              projectId: item.projectId, sourceId: source.source_id,
              detail: {
                tableName,
                reasons: health.reasons,
                details: health.details,
                gcJobId,
                gcMode,
              },
            });
          }
        }
      } catch { /* non-fatal — probe must not crash daemon */ }
    })();

    try {
      updateJobStatus(gcJobId, {
        status: "done",
        finished_at: Date.now(),
        result: JSON.stringify(gcResult),
      });
    } catch { /* non-fatal */ }

    fireJobEventCallbacks(item.projectId, gcJobId, "completed", item);

    emit({
      ts: new Date().toISOString(), level: "info", event: "job.completed",
      projectId: item.projectId, sourceId: item.sourceId,
      durationMs: gcResult.duration_ms,
      detail: {
        jobId: gcJobId,
        type: "gc",
        orphans_deleted: gcResult.orphans_deleted,
        bytes_freed: gcResult.bytes_freed,
      },
    });

    if (isAutoTrigger) {
      emit({
        ts: new Date().toISOString(), level: "info", event: "auto-gc.completed",
        projectId: item.projectId,
        durationMs: gcResult.duration_ms,
        detail: {
          orphans_deleted: gcResult.orphans_deleted,
          bytes_freed: gcResult.bytes_freed,
          duration_ms: gcResult.duration_ms,
        },
      });
    }
  } catch (err: unknown) {
    const message = err instanceof Error ? err.message : String(err);

    try {
      updateJobStatus(gcJobId, {
        status: "failed",
        finished_at: Date.now(),
        error_message: message,
      });
    } catch { /* non-fatal */ }

    fireJobEventCallbacks(item.projectId, gcJobId, "failed", item);

    emit({
      ts: new Date().toISOString(), level: "error", event: "job.failed",
      projectId: item.projectId, sourceId: item.sourceId,
      error: { message },
      detail: { jobId: gcJobId, type: "gc" },
    });

    if (isAutoTrigger) {
      emit({
        ts: new Date().toISOString(), level: "error", event: "auto-gc.failed",
        projectId: item.projectId,
        error: { message },
        detail: { error: message },
      });
    }
  }

  // Signal the polling timer that gc is done
  const entry = _active.get(gcJobId);
  if (entry) { (entry as any)._gcDone = true; }
}

function fireJobEventCallbacks(
  projectId: string, jobId: string, eventType: QueueJobEventType, req: QueueRequest
): void {
  for (const cb of _jobEventCallbacks) {
    try { cb(projectId, jobId, eventType, req); } catch { /* non-fatal */ }
  }
}

/**
 * Resolve the embedding provider type for a reindex job's primary source.
 * Returns "local" | "api" | undefined (undefined = could not determine, e.g. project gone).
 * Best-effort — must never throw.
 */
function resolveReindexProvider(projectId: string, sourceId?: string): "local" | "api" | undefined {
  try {
    // Use the first source if no sourceId is specified.
    const sourceIdToUse = sourceId ?? (() => {
      const proj = getProject(projectId);
      return proj?.sources[0]?.source_id;
    })();
    if (!sourceIdToUse) return undefined;
    const src = getSource(projectId, sourceIdToUse);
    if (!src) return undefined;
    const emb = resolveEmbeddingConfig(src);
    return emb.provider_type === "local" ? "local" : "api";
  } catch {
    return undefined;
  }
}

function emit(ev: DaemonEvent): void {
  _pushEvent?.(ev);
  appendLog(ev);
}

function logFilePath(): string {
  return process.env["SCRYBE_DAEMON_LOG_PATH"] ?? join(config.dataDir, "daemon-log.jsonl");
}

function appendLog(ev: DaemonEvent): void {
  const path = logFilePath();
  try {
    if (existsSync(path) && statSync(path).size >= MAX_LOG_BYTES) rotate(path);
    appendFileSync(path, JSON.stringify(ev) + "\n", "utf8");
  } catch { /* non-fatal — log I/O must not crash the daemon */ }
}

function rotate(path: string): void {
  const arc2 = `${path}.2`;
  const arc1 = `${path}.1`;
  try { if (existsSync(arc1)) renameSync(arc1, arc2); } catch { /* ignore */ }
  try { renameSync(path, arc1); } catch { /* ignore */ }
}
