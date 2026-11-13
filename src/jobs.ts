import { randomBytes } from "crypto";
import { indexProject, indexSource } from "./indexer.js";
import { listProjects, getProject } from "./registry.js";
import {
  insertJob, updateJobStatus, getJobRow, listJobRows, jobRowToState,
  markJobPaused, markJobResumed, markJobDeferredMemory,
} from "./jobs-store.js";
import type { PauseReason } from "./jobs-store.js";
import { createBrakeGate, type BrakeGate } from "./brake-gate.js";
import { getHostBrake, isHostBrakeEnabled, ThreadBudget, type JobPriority } from "./host-brake.js";
import { indexingModelThreads, reloadIndexingModel } from "./embed-worker-client.js";
import { resolveIndexThreads } from "./util/ort-thread-cap.js";
import { classifyLocalLoadError } from "./onboarding/validate-provider.js";
import type { IndexMode, JobState, SourceTask } from "./types.js";

type StoredJob = JobState & {
  controller: AbortController;
  taskControllers: Map<string, AbortController>;
  branch?: string;
  /** Git ref for content reads (e.g. "origin/dev"). When present, passed to indexSource as contentRef. */
  contentRef?: string;
  /** on_demand: a run someone asked for (all cores until others need them); background: everything the daemon starts itself. */
  priority?: JobPriority;
  /** False for --no-brake: this run is never paused or capped. */
  brake?: boolean;
};

export interface JobRunOptions {
  priority?: JobPriority;
  brake?: boolean;
}

/** Set by the daemon queue so a job over the memory park threshold can free its queue slot and wait for the restart. */
let _parkHandler: { park(jobId: string): boolean; thresholdBytes: number } | undefined;
export function setJobParkHandler(h: { park(jobId: string): boolean; thresholdBytes: number } | undefined): void {
  _parkHandler = h;
}

function createJobGate(jobId: string, priority: JobPriority, brakeOn: boolean): BrakeGate | undefined {
  if (!brakeOn || !isHostBrakeEnabled()) return undefined;
  const brake = getHostBrake();
  const fixed = resolveIndexThreads(0);
  return createBrakeGate({
    brake,
    budget: new ThreadBudget({ cores: brake.cores, priority, ...(fixed > 0 && { fixedThreads: fixed }) }),
    parkRssBytes: _parkHandler?.thresholdBytes,
    hooks: {
      pause: (reason) => { pauseJob(jobId, reason); },
      resume: () => { resumeJob(jobId); },
      park: _parkHandler ? () => _parkHandler!.park(jobId) : undefined,
      loadedThreads: indexingModelThreads,
      reloadThreads: reloadIndexingModel,
    },
  });
}

const _jobs = new Map<string, StoredJob>();

function classifyErrorMessage(err: unknown): string {
  const message = err instanceof Error ? err.message : String(err);
  const status = (err as { status?: number })?.status;
  if (status === 429 || /429/.test(message)) {
    return (
      "Embedding API rate limit exceeded. Wait a minute and retry reindex, " +
      "or check your embedding provider's rate limit tier " +
      "(Voyage AI requires a payment method on file to unlock standard limits)."
    );
  }
  // Local model load failure (tagged by getPipeline in local-embedder.ts)
  if ((err as any)?.error_type === "local_model_load") {
    return classifyLocalLoadError(err).message;
  }
  return message;
}

function makePendingTask(sourceId: string, mode: IndexMode): SourceTask {
  return {
    source_id: sourceId,
    mode,
    status: "pending",
    phase: null,
    files_scanned: 0,
    chunks_prepared: 0,
    started_at: null,
    finished_at: null,
    error: null,
  };
}

/** A paused job still holds its project and still counts as running work. */
function isLive(job: { status: string }): boolean {
  return job.status === "running" || job.status === "paused";
}

function findRunningJobForProject(projectId: string): string | undefined {
  for (const [jobId, job] of _jobs) {
    if (job.project_id === projectId && isLive(job)) {
      return jobId;
    }
  }
  return undefined;
}

function finalizeJobStatus(job: StoredJob): void {
  const tasks = job.tasks;
  const anyFailed = tasks.some((t) => t.status === "failed");
  const anyCancelled = tasks.some((t) => t.status === "cancelled");
  if (anyFailed) {
    job.status = "failed";
    // Bubble first task error up to job-level so daemon-routed CLI displays it.
    job.error ??= tasks.find((t) => t.status === "failed" && t.error)?.error ?? null;
  } else if (anyCancelled) {
    job.status = "cancelled";
  } else {
    job.status = "done";
  }
  job.finished_at = Date.now();
  try {
    updateJobStatus(job.job_id, {
      status: job.status,
      finished_at: job.finished_at,
      error_message: job.error ?? null,
      pause_reason: null,
      paused_at: null,
    });
  } catch { /* non-fatal — SQLite write failure doesn't block indexing */ }
}

async function runTasks(jobId: string): Promise<void> {
  const job = _jobs.get(jobId);
  if (!job) return;
  const gate = createJobGate(jobId, job.priority ?? "background", job.brake !== false);

  for (const task of job.tasks) {
    // Check shared abort signal before starting each task
    if (job.controller.signal.aborted) {
      // Mark this task and all remaining as cancelled
      for (const t of job.tasks) {
        if (t.status === "pending" || t.status === "running") {
          t.status = "cancelled";
          t.finished_at = Date.now();
        }
      }
      break;
    }

    if (task.status !== "pending") continue;

    const taskController = job.taskControllers.get(task.source_id)!;

    // Forward shared abort to task abort
    job.controller.signal.addEventListener("abort", () => taskController.abort(), { once: true });

    task.status = "running";
    task.started_at = Date.now();
    task.phase = "scanning";
    try { updateJobStatus(jobId, { phase: "scanning", started_at: task.started_at }); } catch { /* non-fatal */ }

    // Durable progress, at most one write a second except at the start and end of embedding.
    let lastProgressWrite = 0;
    let filesDone = 0;
    const persistProgress = (p: { files_total?: number; files_done: number; chunks_embedded: number }, force: boolean): void => {
      Object.assign(job, p);
      const now = Date.now();
      if (!force && now - lastProgressWrite < 1000) return;
      lastProgressWrite = now;
      try { updateJobStatus(jobId, p); } catch { /* non-fatal */ }
    };

    try {
      const result = await indexSource(job.project_id, task.source_id, task.mode, {
        signal: taskController.signal,
        branch: job.branch,
        contentRef: job.contentRef,
        // Join key for per-phase memory records (phase-log.jsonl) ↔ the job's
        // activity-span in daemon-log.jsonl.
        jobId,
        gate,
        onProgress(report) {
          if (report.phase === "embed_start") {
            filesDone = 0;
            persistProgress({ files_total: report.filesTotal ?? 0, files_done: 0, chunks_embedded: 0 }, true);
          } else if (report.phase === "embed_batch") {
            filesDone = report.filesEmbedded ?? filesDone;
            persistProgress({ files_done: filesDone, chunks_embedded: report.chunksIndexed ?? 0 }, false);
          } else if (report.phase === "embed_done") {
            persistProgress({ files_done: filesDone, chunks_embedded: report.chunksIndexed ?? 0 }, true);
          }
        },
        onDownloadProgress(percent) {
          if (task.phase !== "downloading-model") {
            task.phase = "downloading-model";
            try { updateJobStatus(jobId, { phase: "downloading-model" }); } catch { /* non-fatal */ }
          }
          task.percent = percent;
        },
        onScanProgress(n) {
          task.files_scanned = n;
          task.phase = "scanning";
        },
        onEmbedProgress(n) {
          task.chunks_prepared = n;
          if (task.phase !== "embedding") {
            task.phase = "embedding";
            task.percent = undefined;
            try { updateJobStatus(jobId, { phase: "embedding" }); } catch { /* non-fatal */ }
          }
        },
      });
      task.status = "done";
      task.phase = "done";
      task.files_scanned = result.files_scanned;
      task.chunks_prepared = result.chunks_prepared;
      task.finished_at = Date.now();
    } catch (err: unknown) {
      const message = err instanceof Error ? err.message : String(err);
      if (message === "INDEX_CANCELLED") {
        task.status = "cancelled";
        task.finished_at = Date.now();
      } else {
        task.status = "failed";
        task.error = classifyErrorMessage(err);
        task.finished_at = Date.now();
      }
    }
  }

  const j = _jobs.get(jobId);
  if (j && isLive(j)) {
    finalizeJobStatus(j);
  }
}

/**
 * Submit a background job to reindex one or more sources in a project.
 * - mode "full" requires explicit sourceIds
 * - If a running job for this project exists, returns { error, job_id } instead of throwing
 * - preJobId: if provided, use this as the job_id (for daemon-queue pre-registration)
 */
export function submitJob(
  projectId: string,
  mode: IndexMode,
  sourceIds?: string[],
  branch?: string,
  preJobId?: string,
  contentRef?: string,
  run?: JobRunOptions
): string | { error: "already_running"; job_id: string } {
  if (mode === "full" && !sourceIds?.length) {
    throw new Error("full reindex requires explicit source_ids");
  }

  const existingJobId = findRunningJobForProject(projectId);
  if (existingJobId) {
    return { error: "already_running", job_id: existingJobId };
  }

  // Determine sources to run
  let sources: string[];
  if (sourceIds?.length) {
    sources = sourceIds;
  } else {
    const project = getProject(projectId);
    if (!project) throw new Error(`Project '${projectId}' not found`);
    sources = project.sources.map((s) => s.source_id);
  }

  const controller = new AbortController();
  const taskControllers = new Map<string, AbortController>();
  for (const sid of sources) {
    taskControllers.set(sid, new AbortController());
  }

  const tasks: SourceTask[] = sources.map((sid) => makePendingTask(sid, mode));

  const job: StoredJob = {
    job_id: preJobId ?? randomBytes(4).toString("hex"),
    project_id: projectId,
    mode,
    status: "running",
    tasks,
    started_at: Date.now(),
    finished_at: null,
    error: null,
    controller,
    taskControllers,
    ...(branch && { branch }),
    ...(contentRef && { contentRef }),
    ...(run?.priority && { priority: run.priority }),
    ...(run?.brake === false && { brake: false }),
  };

  _jobs.set(job.job_id, job);
  try {
    if (preJobId) {
      // Already inserted as "queued" by daemon — update to "running"
      updateJobStatus(preJobId, { status: "running", started_at: job.started_at });
    } else {
      insertJob({
        job_id: job.job_id,
        project_id: projectId,
        source_id: sources.length === 1 ? sources[0] : null,
        branch: branch ?? null,
        mode,
        status: "running",
        phase: null,
        queued_at: job.started_at,
        started_at: job.started_at,
        finished_at: null,
        error_message: null,
        origin: "cli",
        type: "reindex",
        result: null,
      });
    }
  } catch { /* non-fatal */ }

  // Fire-and-forget
  runTasks(job.job_id).catch((err: unknown) => {
    const j = _jobs.get(job.job_id);
    if (j && isLive(j)) {
      j.status = "failed";
      j.error = classifyErrorMessage(err);
      j.finished_at = Date.now();
      try {
        updateJobStatus(j.job_id, { status: "failed", finished_at: j.finished_at, error_message: j.error });
      } catch { /* non-fatal */ }
    }
  });

  return job.job_id;
}

/** Submit a background job to reindex a single source. */
export function submitSourceJob(
  projectId: string,
  sourceId: string,
  mode: IndexMode,
  branch?: string,
  preJobId?: string,
  contentRef?: string,
  run?: JobRunOptions
): string | { error: "already_running"; job_id: string } {
  const existingJobId = findRunningJobForProject(projectId);
  if (existingJobId) {
    return { error: "already_running", job_id: existingJobId };
  }

  const controller = new AbortController();
  const taskControllers = new Map<string, AbortController>();
  taskControllers.set(sourceId, new AbortController());

  const job: StoredJob = {
    job_id: preJobId ?? randomBytes(4).toString("hex"),
    project_id: projectId,
    source_id: sourceId,
    mode,
    status: "running",
    tasks: [makePendingTask(sourceId, mode)],
    started_at: Date.now(),
    finished_at: null,
    error: null,
    controller,
    taskControllers,
    ...(branch && { branch }),
    ...(contentRef && { contentRef }),
    ...(run?.priority && { priority: run.priority }),
    ...(run?.brake === false && { brake: false }),
  };

  _jobs.set(job.job_id, job);
  try {
    if (preJobId) {
      updateJobStatus(preJobId, { status: "running", started_at: job.started_at });
    } else {
      insertJob({
        job_id: job.job_id,
        project_id: projectId,
        source_id: sourceId,
        branch: branch ?? null,
        mode,
        status: "running",
        phase: null,
        queued_at: job.started_at,
        started_at: job.started_at,
        finished_at: null,
        error_message: null,
        origin: "cli",
        type: "reindex",
        result: null,
      });
    }
  } catch { /* non-fatal */ }

  runTasks(job.job_id).catch((err: unknown) => {
    const j = _jobs.get(job.job_id);
    if (j && isLive(j)) {
      j.status = "failed";
      j.error = classifyErrorMessage(err);
      j.finished_at = Date.now();
      try {
        updateJobStatus(j.job_id, { status: "failed", finished_at: j.finished_at, error_message: j.error });
      } catch { /* non-fatal */ }
    }
  });

  return job.job_id;
}

/** Submit a background job to incrementally reindex all registered projects. */
export function submitAllJob(run?: JobRunOptions): string {
  const controller = new AbortController();

  const job: StoredJob = {
    job_id: randomBytes(4).toString("hex"),
    project_id: "*",
    mode: "incremental",
    status: "running",
    tasks: [],
    started_at: Date.now(),
    finished_at: null,
    error: null,
    current_project: undefined,
    controller,
    taskControllers: new Map(),
    ...(run?.priority && { priority: run.priority }),
    ...(run?.brake === false && { brake: false }),
  };

  const allGate = createJobGate(job.job_id, run?.priority ?? "background", run?.brake !== false);
  _jobs.set(job.job_id, job);
  try {
    insertJob({
      job_id: job.job_id,
      project_id: "*",
      source_id: null,
      branch: null,
      mode: "incremental",
      status: "running",
      phase: null,
      queued_at: job.started_at,
      started_at: job.started_at,
      finished_at: null,
      error_message: null,
      origin: "cli",
      type: "reindex",
      result: null,
    });
  } catch { /* non-fatal */ }

  (async () => {
    const projects = listProjects();
    const failed: { project: string; error: string }[] = [];

    for (const p of projects) {
      const j = _jobs.get(job.job_id);
      if (!j || j.status !== "running") break;

      j.current_project = p.id;

      try {
        await indexProject(p.id, "incremental", {
          signal: controller.signal,
          gate: allGate,
        });
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        // Cancel = abort everything
        if (msg === "INDEX_CANCELLED") {
          const jj = _jobs.get(job.job_id);
          if (jj) {
            jj.status = "cancelled";
            jj.finished_at = Date.now();
            try { updateJobStatus(jj.job_id, { status: "cancelled", finished_at: jj.finished_at }); } catch { /* non-fatal */ }
          }
          return;
        }
        failed.push({ project: p.id, error: msg });
      }
    }

    const j = _jobs.get(job.job_id);
    if (j && j.status === "running") {
      j.status = failed.length > 0 ? "failed" : "done";
      j.current_project = undefined;
      j.finished_at = Date.now();
      if (failed.length > 0) {
        j.error = `${failed.length} project(s) failed: ${failed.map((f) => `${f.project}: ${f.error}`).join("; ")}`;
      }
      try { updateJobStatus(j.job_id, { status: j.status, finished_at: j.finished_at, error_message: j.error ?? null }); } catch { /* non-fatal */ }
    }
  })().catch((err: unknown) => {
    const j = _jobs.get(job.job_id);
    if (j && isLive(j)) {
      j.status = "failed";
      j.error = classifyErrorMessage(err);
      j.finished_at = Date.now();
      try { updateJobStatus(j.job_id, { status: "failed", finished_at: j.finished_at, error_message: j.error }); } catch { /* non-fatal */ }
    }
  });

  return job.job_id;
}

/** Hold a running job: it stays live (still counted as active work) but is shown as paused with a reason. */
export function pauseJob(jobId: string, reason: PauseReason): boolean {
  const job = _jobs.get(jobId);
  if (!job || job.status !== "running") return false;
  job.status = "paused";
  job.pause_reason = reason;
  job.paused_at = Date.now();
  try { markJobPaused(jobId, reason, job.paused_at); } catch { /* non-fatal */ }
  return true;
}

export function resumeJob(jobId: string): boolean {
  const job = _jobs.get(jobId);
  if (!job || job.status !== "paused") return false;
  job.status = "running";
  job.pause_reason = null;
  job.paused_at = null;
  try { markJobResumed(jobId); } catch { /* non-fatal */ }
  return true;
}

/** Stop a job and park it in SQLite as deferred_memory; the next daemon start re-enqueues it. */
export function deferJobForMemory(jobId: string): boolean {
  const job = _jobs.get(jobId);
  if (!job || !isLive(job)) return false;
  job.status = "deferred_memory";
  job.pause_reason = null;
  job.paused_at = null;
  try { markJobDeferredMemory(jobId); } catch { /* non-fatal */ }
  job.controller.abort();
  for (const tc of job.taskControllers.values()) tc.abort();
  return true;
}

export function getJobStatus(jobId: string): JobState | null {
  const job = _jobs.get(jobId);
  if (job) {
    const { controller: _c, taskControllers: _tc, ...state } = job;
    return state;
  }
  // Fall back to SQLite — cross-process or post-restart
  try {
    const row = getJobRow(jobId);
    return row ? jobRowToState(row) : null;
  } catch {
    return null;
  }
}

export function cancelJob(jobId: string, sourceId?: string): boolean {
  const job = _jobs.get(jobId);
  if (!job || !isLive(job)) return false;

  if (sourceId) {
    const task = job.tasks.find((t) => t.source_id === sourceId);
    if (!task || (task.status !== "pending" && task.status !== "running")) return false;
    const tc = job.taskControllers.get(sourceId);
    if (tc) tc.abort();
    task.status = "cancelled";
    task.finished_at = Date.now();
    return true;
  }

  // Cancel entire job
  job.controller.abort();
  return true;
}

/**
 * Submit a gc job directly (in-process, no daemon queue).
 * Used as the daemon-down fallback in CLI gc command.
 */
export function submitGcJob(
  projectId: string,
  mode: "grace" | "purge",
  sourceId?: string,
  preJobId?: string
): string {
  const jobId = preJobId ?? randomBytes(4).toString("hex");
  const now = Date.now();

  try {
    if (preJobId) {
      updateJobStatus(preJobId, { status: "running", started_at: now });
    } else {
      insertJob({
        job_id: jobId,
        project_id: projectId,
        source_id: sourceId ?? null,
        branch: null,
        mode: "incremental",
        status: "running",
        phase: null,
        queued_at: now,
        started_at: now,
        finished_at: null,
        error_message: null,
        origin: "cli",
        type: "gc",
        result: null,
      });
    }
  } catch { /* non-fatal */ }

  // Fire-and-forget via dynamic import to avoid circular dep
  (async () => {
    try {
      const { runGcJobHandler } = await import("./daemon/gc-handler.js");
      const gcResult = await runGcJobHandler({ projectId, sourceId, mode });
      try {
        updateJobStatus(jobId, {
          status: "done",
          finished_at: Date.now(),
          result: JSON.stringify(gcResult),
        });
      } catch { /* non-fatal */ }
    } catch (err: unknown) {
      const message = err instanceof Error ? err.message : String(err);
      try {
        updateJobStatus(jobId, {
          status: "failed",
          finished_at: Date.now(),
          error_message: message,
        });
      } catch { /* non-fatal */ }
    }
  })();

  return jobId;
}

/**
 * Stop every paused job without closing its row, which stays `paused` so the next daemon start
 * closes it as interrupted and re-queues it. Call on daemon shutdown, before cancelAllJobs.
 */
export function interruptPausedJobs(): number {
  let n = 0;
  for (const job of _jobs.values()) {
    if (job.status !== "paused") continue;
    job.status = "interrupted";
    job.controller.abort();
    for (const tc of job.taskControllers.values()) tc.abort();
    n++;
  }
  return n;
}

/** Abort all currently running jobs. Used by SIGTERM/SIGINT handlers. */
export function cancelAllJobs(): void {
  for (const job of _jobs.values()) {
    if (isLive(job)) {
      job.controller.abort();
      for (const tc of job.taskControllers.values()) {
        tc.abort();
      }
    }
  }
}

/** List all jobs, optionally filtered by status. Reads from SQLite for cross-process visibility. */
export function listJobs(statusFilter?: string): JobState[] {
  try {
    const rows = listJobRows({ status: statusFilter });
    return rows.map((row) => {
      const inMemory = _jobs.get(row.job_id);
      if (inMemory) {
        const { controller: _c, taskControllers: _tc, ...state } = inMemory;
        return state;
      }
      return jobRowToState(row);
    });
  } catch {
    // SQLite unavailable — fall back to in-memory map
    const all: JobState[] = [];
    for (const job of _jobs.values()) {
      const { controller: _c, taskControllers: _tc, ...state } = job;
      all.push(state);
    }
    const filtered = statusFilter ? all.filter((j) => j.status === statusFilter) : all;
    return filtered.sort((a, b) => b.started_at - a.started_at);
  }
}
