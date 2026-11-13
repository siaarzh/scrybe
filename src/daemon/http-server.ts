/**
 * HTTP API server for the scrybe daemon.
 * Phase 2: port binding, all §7 endpoints, SSE /events stream, pinned-branches CRUD.
 * Later phases (3–6) wire in job queue, watcher health, and fetch-poller state.
 */
import http from "node:http";
import { VERSION, config } from "../config.js";
import { listProjects } from "../registry.js";
import {
  addPinned, removePinned, clearPinned, listPinned,
  InvalidSourceTypeError, ProjectNotFoundError, SourceNotFoundError,
} from "../pinned-branches.js";
import { getQueueStats } from "./queue.js";
import { getWatcherHealth } from "./watcher.js";
import { getGitWatcherHealth, getCachedBranch } from "./git-watcher.js";
import { listJobRows, getJobRow, getQueueStatus } from "../jobs-store.js";
import { cancelJob } from "../jobs.js";
import { handleMcpRoute, sanitizeForLog } from "./mcp-rpc.js";
import { handleMcpHttpRoute, setMcpHttpHeartbeat } from "./mcp-http.js";
import { readPidfile } from "./pidfile.js";
import { diagEmit } from "./events.js";
import { isDegraded } from "./build-integrity.js";
import { checkHostAndOrigin } from "./host-gate.js";

// ─── Public types ──────────────────────────────────────────────────────────

export interface DaemonEvent {
  ts: string;
  level: "info" | "warn" | "error";
  event:
    | "job.started" | "job.completed" | "job.failed" | "job.cancelled" | "job.deferred"
    | "watcher.event" | "state.changed" | "watcher.unhealthy"
    | "pinned.changed"
    | "auto-gc.scheduled" | "auto-gc.completed" | "auto-gc.failed" | "auto-gc.skipped"
    | "vector-index.completed" | "vector-index.failed"
    | "project.removed" | "jobs.reconciled"
    | "health.corrupt" | "health.post-gc-corruption-detected"
    | "ephemeral.swept";
  projectId?: string;
  sourceId?: string;
  branch?: string;
  durationMs?: number;
  error?: { message: string; code?: string };
  detail?: Record<string, unknown>;
}

export type DaemonState = "hot" | "cold" | "paused";

export interface DaemonStatus {
  version: string;
  pid: number;
  port: number;
  uptimeMs: number;
  state: DaemonState;
  startedAt: string;
  dataDir: string;
  projects: Array<{
    projectId: string;
    rootPath: string;
    currentBranch: string | null;
    watcherHealthy: boolean;
    gitWatcherHealthy: boolean;
    lastIndexedAt: string | null;
    lastBranch: string | null;
    queueDepth: number;
  }>;
  queue: {
    active: number;
    pending: number;
    maxConcurrent: number;
  };
  recentEvents: DaemonEvent[];
  lastError: DaemonEvent | null;
  /**
   * True while the daemon is finishing in-flight work before exiting (review
   * G8). `/status` keeps serving throughout, so `scrybe status` must render a
   * draining daemon as running-but-draining rather than as absent.
   */
  draining?: boolean;
  // M-D11: on-demand lifecycle fields
  clientCount?: number;
  mode?: "on-demand" | "always-on";
  gracePeriodRemainingMs?: number | null;
  // Plan 21: running jobs from SQLite
  runningJobs?: Array<{ job_id: string; project_id: string; source_id: string | null; mode: string; started_at: number | null; phase: string | null; status?: string; pause_reason?: string | null }>;
}

export interface KickRequest {
  projectId?: string;
  sourceId?: string;
  branch?: string;
  /**
   * Git ref used to read content (git ls-tree / rev-parse). When present, the indexer
   * reads from this ref while `branch` is the stored label in branch_tags/branch_state.
   */
  contentRef?: string;
  mode?: "full" | "incremental";
  /** on_demand for runs a person asked for (CLI index, MCP reindex tools); anything else is background. */
  priority?: "on_demand" | "background";
  /** False for `scrybe index --no-brake`. */
  brake?: boolean;
  /** True when a person started this run (daemon refresh, ignore wizard, add_source, init): never dropped by the re-queue quarantine. */
  manual?: boolean;
}

export interface KickResponse {
  jobs: Array<{
    jobId: string;
    projectId: string;
    sourceId: string;
    branch: string;
    status?: "queued" | "running" | "rejected";
    queuePosition?: number;
    duplicateOfPending?: boolean;
    /** Rejected because restarts kept interrupting this work; jobId is the job that gave up, not a new one. Absent for a full queue. */
    quarantined?: boolean;
  }>;
}

export interface GcRequest {
  /** Projects to gc. Empty/missing = all registered code projects. */
  scope?: string[];
  /** Limit gc to a single source within each project in scope (omit to gc all code sources). */
  sourceId?: string;
  /** Compaction mode. Manual gc uses "purge"; auto-gc uses "grace". Default: "purge" */
  mode?: "grace" | "purge";
}

export interface GcResponse {
  /** Number of pending auto-gc jobs cancelled (preempted by this manual gc). */
  cancelledPending: number;
  /** Job IDs of newly enqueued user-gc jobs. */
  jobs: Array<{
    jobId: string;
    projectId: string;
    status?: "queued" | "running" | "rejected";
  }>;
}

// ─── Module state ──────────────────────────────────────────────────────────

/**
 * The daemon's preferred HTTP port. Exported so the doctor's reserved-port
 * check (GitHub #100) reads the same value rather than repeating the literal —
 * a duplicated definition is what let the bind fallback drift in the first place.
 */
export const DEFAULT_PORT = 58451;
const RING_SIZE = 100;

/**
 * Bind-error codes that continue the bindSticky fallback chain (GitHub #100).
 * The first is the POSIX/cross-platform "port taken" code. On Windows, a
 * port inside a reserved range comes back with the second instead —
 * verified on a real machine binding 58451. Both must be treated as "try
 * the next candidate", never as fatal, or the fallback chain silently stops
 * early on some platforms.
 */
const RETRYABLE_BIND_ERROR_CODES = new Set(["EADDRINUSE", "EACCES"]);

let _state: DaemonState = "cold";
let _startedAt = new Date();
let _port = 0;
const _ring: DaemonEvent[] = [];
const _sseClients = new Map<number, http.ServerResponse>();
let _sseSeq = 0;
let _server: http.Server | null = null;
let _onShutdown: (() => void) | undefined;
let _onKick: ((r: KickRequest) => Promise<KickResponse>) | undefined;
let _onHeartbeat: ((clientId: string, pid: number) => void) | undefined;
let _onUnregister: ((clientId: string) => void) | undefined;
let _getClientCount: (() => number) | undefined;
let _getMode: (() => "on-demand" | "always-on") | undefined;
let _getGracePeriodRemainingMs: (() => number | null) | undefined;

// ─── Public API ────────────────────────────────────────────────────────────

export function pushEvent(ev: DaemonEvent): void {
  _ring.push(ev);
  if (_ring.length > RING_SIZE) _ring.shift();
  const data = `data: ${JSON.stringify(ev)}\n\n`;
  for (const [id, res] of _sseClients) {
    try {
      res.write(data);
    } catch {
      _sseClients.delete(id);
    }
  }
}

/**
 * Shutdown is TWO phases, not one (review G1).
 *
 * `shutdown()` used to call `stopHttpServer()` as its FIRST act, so for the
 * whole drain — up to `daemonShutdownMaxWaitMs`, 30 min by default — the
 * pidfile still existed and data-dir ownership was still held while nothing
 * answered on the port. The server therefore keeps LISTENING for the whole
 * drain now. `/health` must keep answering **200** — `pidfile.ts` maps any
 * non-2xx to "refused" and then SIGKILLs the pid, so a 503 there would make
 * every caller kill a daemon that is politely finishing a reindex.
 *
 * But a single flag that 503'd EVERY route below `/health` was worse than the
 * problem: `/mcp/rpc` — which every MCP tool call proxies through — sat behind
 * it, so all search traffic hard-failed for up to 30 minutes while `/health`
 * simultaneously suppressed the pidfile SIGKILL → respawn self-heal. And the
 * justification was factually wrong: `stopQueue()` / `closeDB()` run AFTER the
 * drain, so the DB is demonstrably open the whole time.
 *
 *   `_draining` — set at drain start. Only routes that ENQUEUE NEW WORK are
 *                 refused. Reads (`/health`, `/status`, `/jobs`, `/events`,
 *                 `/mcp/rpc` search) keep serving against the still-open DB.
 *   `_closing`  — set immediately before `closeDB()`. Now nothing below
 *                 `/health` is safe, so everything else is refused.
 */
let _draining = false;
let _closing = false;

export function setDraining(v: boolean): void {
  _draining = v;
}

export function setClosing(v: boolean): void {
  _closing = v;
}

/** Routes that accept or mutate work, refused for the duration of the drain. */
function isWorkAcceptingRoute(method: string, path: string): boolean {
  if (method === "POST" && (path === "/kick" || path === "/gc" || path === "/pause" || path === "/resume")) return true;
  if (method === "DELETE" && path.startsWith("/jobs/")) return true;
  // Pinned-branch writes mutate registry state that the drain is winding down.
  if (method !== "GET" && PINNED_RE.test(path)) return true;
  return false;
}

export function setDaemonState(s: DaemonState): void {
  _state = s;
  pushEvent({
    ts: new Date().toISOString(),
    level: "info",
    event: "state.changed",
    detail: { state: s },
  });
}

export function getPort(): number {
  return _port;
}

export async function startHttpServer(opts: {
  startedAt: Date;
  onShutdown?: () => void;
  onKick?: (r: KickRequest) => Promise<KickResponse>;
  onHeartbeat?: (clientId: string, pid: number) => void;
  onUnregister?: (clientId: string) => void;
  getClientCount?: () => number;
  getMode?: () => "on-demand" | "always-on";
  getGracePeriodRemainingMs?: () => number | null;
}): Promise<{ port: number }> {
  _startedAt = opts.startedAt;
  _onShutdown = opts.onShutdown;
  _onKick = opts.onKick;
  _onHeartbeat = opts.onHeartbeat;
  _onUnregister = opts.onUnregister;
  _getClientCount = opts.getClientCount;
  _getMode = opts.getMode;
  _getGracePeriodRemainingMs = opts.getGracePeriodRemainingMs;
  // Same wiring a stdio client's /clients/heartbeat POST uses (#102).
  setMcpHttpHeartbeat((clientId, pid) => _onHeartbeat?.(clientId, pid));
  _state = "cold";
  _draining = false;
  _closing = false;

  _server = http.createServer((req, res) => {
    handle(req, res).catch((err) => {
      if (!res.headersSent) {
        res.writeHead(500, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: String(err) }));
      }
    });
  });

  const portEnv = process.env["SCRYBE_DAEMON_PORT"];
  if (portEnv != null) {
    // SCRYBE_DAEMON_PORT set → exact bind, no pidfile preference (D5)
    const desired = parseInt(portEnv, 10);
    try {
      _port = await bindTo(desired);
    } catch (err) {
      if (err instanceof Error && (err as NodeJS.ErrnoException).code === "EACCES") {
        throw new Error(
          `Port ${desired} (from SCRYBE_DAEMON_PORT) is unavailable to this process. ` +
            "On Windows this usually means another component (Hyper-V, WSL, etc.) has " +
            "reserved it at boot. Run `netsh interface ipv4 show excludedportrange " +
            "protocol=tcp` to see the reserved ranges, or unset SCRYBE_DAEMON_PORT to let " +
            "the daemon pick a free port itself.",
          { cause: err },
        );
      }
      throw err;
    }
  } else {
    // D5: no env override — try stale pidfile port first, then DEFAULT_PORT, then ephemeral
    _port = await bindSticky();
  }
  return { port: _port };
}

export function stopHttpServer(): Promise<void> {
  return new Promise((resolve) => {
    for (const res of _sseClients.values()) {
      try { res.end(); } catch { /* ignore */ }
    }
    _sseClients.clear();

    if (!_server) { resolve(); return; }
    const s = _server;
    _server = null;
    s.close(() => resolve());
  });
}

// ─── Internal ──────────────────────────────────────────────────────────────

function tryBind(port: number): Promise<number> {
  return new Promise((resolve, reject) => {
    const onError = (err: Error) => {
      _server!.removeListener("error", onError);
      reject(err);
    };
    _server!.once("error", onError);
    _server!.listen(port, "127.0.0.1", () => {
      _server!.removeListener("error", onError);
      resolve((_server!.address() as { port: number }).port);
    });
  });
}

async function bindTo(desired: number): Promise<number> {
  return tryBind(desired);
}

/** Default pidfile-port reader used by {@link bindSticky} in production. */
function readPidfilePort(): number | null {
  return readPidfile()?.port ?? null;
}

/**
 * D5 — Sticky port binding (when SCRYBE_DAEMON_PORT is unset).
 * Attempt order: stale pidfile port → DEFAULT_PORT → ephemeral (0).
 * Missing/corrupt pidfile falls through cleanly to DEFAULT_PORT.
 * A retryable bind error (see RETRYABLE_BIND_ERROR_CODES, GitHub #100 — the
 * Windows reserved-port case) on any candidate falls through to the next
 * candidate.
 *
 * `deps` lets tests drive this function directly instead of a hand-copied
 * duplicate — default to the real `tryBind`/pidfile reader used in production.
 */
export async function bindSticky(
  deps: {
    tryBind?: (port: number) => Promise<number>;
    readPidfilePort?: () => number | null;
  } = {}
): Promise<number> {
  const tb = deps.tryBind ?? tryBind;
  const readPort = deps.readPidfilePort ?? readPidfilePort;

  // Read stale pidfile port (the current process hasn't written its own pidfile yet)
  let stalePort: number | null = null;
  try {
    const port = readPort();
    if (port && port > 0 && port !== DEFAULT_PORT) {
      stalePort = port;
    }
  } catch { /* corrupt pidfile — ignore */ }

  // 1. Try stale port (if any and different from DEFAULT_PORT)
  if (stalePort !== null) {
    try {
      return await tb(stalePort);
    } catch (e) {
      const code = e instanceof Error ? (e as NodeJS.ErrnoException).code ?? "" : "";
      if (!RETRYABLE_BIND_ERROR_CODES.has(code)) throw e;
      // Retryable — fall through to DEFAULT_PORT. Silent fallbacks hide a
      // refused preferred port (EACCES off Windows can mean a privileged
      // port, a container, or a security module, not just Hyper-V/WSL
      // reservations) — GitHub issue #100.
      diagEmit({
        level: "warn", event: "daemon.bind.fallback",
        detail: { refusedPort: stalePort, code: code || "unknown", nextPort: DEFAULT_PORT },
      });
    }
  }

  // 2. Try DEFAULT_PORT
  try {
    return await tb(DEFAULT_PORT);
  } catch (e) {
    const code = e instanceof Error ? (e as NodeJS.ErrnoException).code ?? "" : "";
    if (!RETRYABLE_BIND_ERROR_CODES.has(code)) throw e;
    // Retryable — fall through to ephemeral. See the note above — GitHub issue #100.
    diagEmit({
      level: "warn", event: "daemon.bind.fallback",
      detail: { refusedPort: DEFAULT_PORT, code: code || "unknown", nextPort: "ephemeral" },
    });
  }

  // 3. Ephemeral
  try {
    return await tb(0);
  } catch (e) {
    throw new Error(
      `All candidate ports were refused (stale pidfile port, ${DEFAULT_PORT}, and an OS-assigned ` +
        "ephemeral port). On Windows this usually means an unusually large block of ports is " +
        "reserved at boot (Hyper-V, WSL, etc.). Run `netsh interface ipv4 show excludedportrange " +
        "protocol=tcp` to see the reserved ranges.",
      { cause: e },
    );
  }
}

function jsonRes(res: http.ServerResponse, status: number, body: unknown): void {
  const data = JSON.stringify(body);
  res.writeHead(status, {
    "Content-Type": "application/json",
    "Content-Length": Buffer.byteLength(data),
  });
  res.end(data);
}

async function readBody(req: http.IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(chunk as Buffer);
  const raw = Buffer.concat(chunks).toString("utf8");
  if (!raw.trim()) return {};
  return JSON.parse(raw);
}

function buildStatus(): DaemonStatus {
  const projects = listProjects();
  return {
    version: VERSION,
    pid: process.pid,
    port: _port,
    uptimeMs: Date.now() - _startedAt.getTime(),
    state: _state,
    startedAt: _startedAt.toISOString(),
    dataDir: config.dataDir,
    projects: projects.map((p) => {
      const codeSource = p.sources.find((s) => s.source_config.type === "code");
      let rootPath = "";
      if (codeSource && codeSource.source_config.type === "code") {
        rootPath = (codeSource.source_config as { type: "code"; root_path: string }).root_path;
      }
      const fsHealth = getWatcherHealth();
      const gitHealth = getGitWatcherHealth();
      return {
        projectId: p.id,
        rootPath,
        currentBranch: getCachedBranch(p.id),
        watcherHealthy: fsHealth.get(p.id) ?? false,
        gitWatcherHealthy: gitHealth.get(p.id) ?? false,
        lastIndexedAt: codeSource?.last_indexed ?? null,
        lastBranch: getCachedBranch(p.id),
        queueDepth: 0,
      };
    }),
    queue: getQueueStats(),
    recentEvents: _ring.slice(-10),
    lastError: _ring.filter((e) => e.level === "error").at(-1) ?? null,
    draining: _draining,
    clientCount: _getClientCount?.() ?? 0,
    mode: _getMode?.() ?? "on-demand",
    gracePeriodRemainingMs: _getGracePeriodRemainingMs?.() ?? null,
    runningJobs: (() => {
      try {
        return [...listJobRows({ status: "running" }), ...listJobRows({ status: "paused" })].map((r) => ({
          job_id: r.job_id,
          project_id: r.project_id,
          source_id: r.source_id,
          mode: r.mode,
          started_at: r.started_at,
          phase: r.phase,
          ...(r.status === "paused" && { status: r.status, pause_reason: r.pause_reason ?? null }),
        }));
      } catch { return []; }
    })(),
  };
}

const PINNED_RE = /^\/projects\/([^/]+)\/sources\/([^/]+)\/pinned-branches$/;

async function handle(
  req: http.IncomingMessage,
  res: http.ServerResponse
): Promise<void> {
  const url = new URL(req.url ?? "/", "http://localhost");
  const path = url.pathname;

  // Every route: reject unexpected hosts and web origins (#102).
  const hostHeader = Array.isArray(req.headers.host) ? req.headers.host[0] : req.headers.host;
  const originHeader = Array.isArray(req.headers.origin) ? req.headers.origin[0] : req.headers.origin;
  const hostGate = checkHostAndOrigin(hostHeader, originHeader);
  if (!hostGate.allowed) {
    console.log(`[host-gate] rejected reason=${hostGate.reason} path=${sanitizeForLog(path)}`);
    jsonRes(res, 403, { error: "forbidden" });
    return;
  }

  const method = req.method?.toUpperCase() ?? "GET";

  if (method === "OPTIONS") { res.writeHead(204); res.end(); return; }

  // ── GET /health ────────────────────────────────────────────────────────
  if (method === "GET" && path === "/health") {
    // Plan 101 D2: a degraded build-integrity check reports non-2xx, not a
    // truthful `ready:false` at 200 — pidfile.ts:61 maps !res.ok → "refused",
    // which is what drives isDaemonRunning to SIGKILL + respawn. A 200 body
    // saying `ready:false` is inert (ensureRunning never reads it).
    if (isDegraded()) {
      jsonRes(res, 503, {
        ready: false,
        reason: "build-missing",
        version: VERSION,
        uptimeMs: Date.now() - _startedAt.getTime(),
        pid: process.pid,
      });
      return;
    }
    // Past the drain, in the CLOSING phase, the daemon is provably incapable of
    // serving: setClosing() is followed immediately by stopQueue(),
    // cancelAllJobs() and closeDB(), and every route below already 503s. A 200
    // here would suppress pidfile.ts's !res.ok → "refused" → SIGKILL → respawn
    // recovery for the whole teardown tail — and stopHttpServer() has no
    // timeout, so a single hung in-flight request (e.g. an /mcp/rpc call
    // admitted during the drain) leaves a process holding the pidfile and the
    // ownership lock while reporting itself healthy. That is exactly the
    // healthy-looking-but-locked daemon this lock work exists to eliminate.
    // The drain's 200 is still correct and deliberate: during the drain the
    // daemon is genuinely alive and serving reads.
    if (_closing) {
      jsonRes(res, 503, {
        ready: false,
        reason: "closing",
        version: VERSION,
        uptimeMs: Date.now() - _startedAt.getTime(),
        pid: process.pid,
      });
      return;
    }
    jsonRes(res, 200, {
      ready: true,
      // Deliberately 200 even while draining: the daemon IS alive and must not
      // be SIGKILLed by pidfile.ts's !res.ok → "refused" path. `draining` is a
      // diagnostic field, inert to every caller (same shape as Plan 101 D2).
      draining: _draining,
      version: VERSION,
      uptimeMs: Date.now() - _startedAt.getTime(),
      pid: process.pid,
    });
    return;
  }

  // ── Shutdown gate ──────────────────────────────────────────────────────
  // Placed after /health (which must keep answering 200). Two phases — see the
  // `_draining` / `_closing` comment above. During the drain the DB is still
  // open, so only work-accepting routes are refused; reads and /mcp/rpc search
  // traffic keep serving. `draining: true` in the body is what lets the MCP
  // shim treat the 503 as recoverable instead of an opaque hard failure.
  if (_closing) {
    jsonRes(res, 503, { error: "daemon is shutting down", draining: true });
    return;
  }
  if (_draining && isWorkAcceptingRoute(method, path)) {
    jsonRes(res, 503, { error: "daemon is shutting down — not accepting new work", draining: true });
    return;
  }

  // ── GET /status ────────────────────────────────────────────────────────
  if (method === "GET" && path === "/status") {
    jsonRes(res, 200, buildStatus());
    return;
  }

  // ── GET /events (SSE) ──────────────────────────────────────────────────
  if (method === "GET" && path === "/events") {
    const since = url.searchParams.get("since");
    const replay = since ? _ring.filter((e) => e.ts > since) : [];

    res.writeHead(200, {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache",
      "Connection": "keep-alive",
    });

    // Initial comment confirms the connection and unblocks streaming clients
    res.write(": ping\n\n");

    for (const ev of replay) res.write(`data: ${JSON.stringify(ev)}\n\n`);

    const id = ++_sseSeq;
    _sseClients.set(id, res);
    req.on("close", () => _sseClients.delete(id));
    return; // keep connection open
  }

  // ── GET /projects ──────────────────────────────────────────────────────
  if (method === "GET" && path === "/projects") {
    const projects = listProjects().map((p) => {
      const codeSource = p.sources.find((s) => s.source_config.type === "code");
      let rootPath = "";
      if (codeSource && codeSource.source_config.type === "code") {
        rootPath = (codeSource.source_config as { type: "code"; root_path: string }).root_path;
      }
      return {
        id: p.id,
        rootPath,
        branches: codeSource?.pinned_branches ?? [],
        lastIndexed: codeSource?.last_indexed ?? null,
        watcherHealthy: false,
      };
    });
    jsonRes(res, 200, { projects });
    return;
  }

  // ── POST /kick ─────────────────────────────────────────────────────────
  if (method === "POST" && path === "/kick") {
    const body = (await readBody(req)) as KickRequest;
    const result = _onKick ? await _onKick(body) : { jobs: [] };
    jsonRes(res, 200, result);
    return;
  }

  // ── POST /gc ───────────────────────────────────────────────────────────
  // Manual gc preempts pending auto-gc + resets idle timers + enqueues user-gc.
  // All three operations happen in this process (daemon), atomically wrt HTTP.
  if (method === "POST" && path === "/gc") {
    const body = (await readBody(req)) as GcRequest;
    const mode = body.mode ?? "purge";

    // Resolve scope: explicit list, or all registered code-bearing projects
    let scope: string[];
    if (body.scope && body.scope.length > 0) {
      scope = body.scope;
    } else {
      scope = listProjects()
        .filter((p) => p.sources.some((s) => s.source_config.type === "code"))
        .map((p) => p.id);
    }

    // Lazy-import daemon-process modules so SSR-style import issues stay contained
    const { cancelPendingByType, submitToQueue } = await import("./queue.js");
    const { getIdleTracker } = await import("./auto-gc.js");

    // 1. Cancel pending auto-gc in scope (avoid redundancy with the user's gc)
    const cancelledPending = cancelPendingByType("gc", scope);

    // 2. Reset idle trackers so auto-gc doesn't fire immediately after manual completes
    const tracker = getIdleTracker();
    if (tracker) {
      for (const id of scope) tracker.reset(id);
    }

    // 3. Enqueue user-gc jobs for each project in scope
    const jobs = scope.map((projectId) => {
      const submit = submitToQueue({
        projectId,
        sourceId: body.sourceId,
        type: "gc",
        gcOptions: { mode },
        mode: "incremental",
      });
      return { jobId: submit.jobId, projectId, status: submit.status };
    });

    jsonRes(res, 200, { cancelledPending, jobs } satisfies GcResponse);
    return;
  }

  // ── GET /jobs ──────────────────────────────────────────────────────────
  if (method === "GET" && path.startsWith("/jobs")) {
    const url = new URL(`http://x${path}`);
    const jobId = path === "/jobs" ? null : path.slice("/jobs/".length);

    if (jobId) {
      // GET /jobs/:id
      try {
        const row = getJobRow(jobId);
        if (!row) { jsonRes(res, 404, { error: "not_found" }); return; }
        jsonRes(res, 200, row);
      } catch { jsonRes(res, 200, { error: "unavailable" }); }
    } else {
      // GET /jobs?status=X&project_id=Y
      try {
        const rows = listJobRows({
          status: url.searchParams.get("status") ?? undefined,
          projectId: url.searchParams.get("project_id") ?? undefined,
        });
        jsonRes(res, 200, { jobs: rows, count: rows.length });
      } catch { jsonRes(res, 200, { jobs: [], count: 0 }); }
    }
    return;
  }

  // ── DELETE /jobs/:id ───────────────────────────────────────────────────
  if (method === "DELETE" && path.startsWith("/jobs/")) {
    const jobId = path.slice("/jobs/".length);
    const cancelled = cancelJob(jobId);
    jsonRes(res, 200, { job_id: jobId, cancelled });
    return;
  }

  // ── GET /queue-status ─────────────────────────────────────────────────
  if (method === "GET" && path.startsWith("/queue-status")) {
    const url = new URL(`http://x${path}`);
    const projectId = url.searchParams.get("project_id") ?? undefined;
    try {
      const qs = getQueueStatus(projectId);
      // Augment with awaiting_migration from the cold-start scan (Plan 77 Slice 6).
      // Lazy import: module may not be loaded if daemon started without the scan.
      let awaitingMigration: unknown[] = [];
      try {
        const { getAwaitingMigration } = await import("./embedding-migration-scan.js");
        awaitingMigration = getAwaitingMigration(projectId);
      } catch { /* scan module not loaded — non-fatal */ }
      jsonRes(res, 200, { ...qs, awaiting_migration: awaitingMigration });
    } catch { jsonRes(res, 200, { running: [], queued: [], awaiting_migration: [] }); }
    return;
  }

  // ── POST /pause ────────────────────────────────────────────────────────
  if (method === "POST" && path === "/pause") {
    _state = "paused";
    jsonRes(res, 200, { state: "paused" });
    return;
  }

  // ── POST /resume ───────────────────────────────────────────────────────
  if (method === "POST" && path === "/resume") {
    _state = "hot";
    jsonRes(res, 200, { state: "hot" });
    return;
  }

  // ── POST /shutdown ─────────────────────────────────────────────────────
  if (method === "POST" && path === "/shutdown") {
    jsonRes(res, 200, { state: "stopping" });
    setImmediate(() => _onShutdown?.());
    return;
  }

  // ── POST /clients/heartbeat ────────────────────────────────────────────
  if (method === "POST" && path === "/clients/heartbeat") {
    const body = (await readBody(req)) as { clientId?: string; pid?: number };
    if (body.clientId) _onHeartbeat?.(body.clientId, body.pid ?? 0);
    jsonRes(res, 200, { ok: true });
    return;
  }

  // ── POST /clients/unregister ───────────────────────────────────────────
  if (method === "POST" && path === "/clients/unregister") {
    const body = (await readBody(req)) as { clientId?: string };
    if (body.clientId) _onUnregister?.(body.clientId);
    jsonRes(res, 200, { ok: true });
    return;
  }

  // ── Pinned-branches CRUD ───────────────────────────────────────────────
  const pinnedMatch = PINNED_RE.exec(path);
  if (pinnedMatch) {
    const projectId = decodeURIComponent(pinnedMatch[1]);
    const sourceId = decodeURIComponent(pinnedMatch[2]);

    try {
      if (method === "GET") {
        jsonRes(res, 200, { branches: listPinned(projectId, sourceId) });
        return;
      }

      if (method === "POST") {
        const body = (await readBody(req)) as { branches?: string[]; mode?: "add" | "set" };
        const result = addPinned(projectId, sourceId, body.branches ?? [], body.mode);
        pushEvent({
          ts: new Date().toISOString(), level: "info", event: "pinned.changed",
          projectId, sourceId, detail: { action: "add", branches: result.added },
        });
        jsonRes(res, 200, result);
        return;
      }

      if (method === "DELETE") {
        let result: { branches: string[]; removed: string[] };
        if (url.searchParams.get("all") === "true") {
          result = clearPinned(projectId, sourceId);
        } else {
          const body = (await readBody(req)) as { branches?: string[] };
          result = removePinned(projectId, sourceId, body.branches ?? []);
        }
        pushEvent({
          ts: new Date().toISOString(), level: "info", event: "pinned.changed",
          projectId, sourceId, detail: { action: "remove", branches: result.removed },
        });
        jsonRes(res, 200, result);
        return;
      }
    } catch (e) {
      if (e instanceof InvalidSourceTypeError) {
        jsonRes(res, 400, { error: e.message, error_type: "invalid_source_type" });
        return;
      }
      if (e instanceof ProjectNotFoundError) {
        jsonRes(res, 404, { error: e.message, error_type: "project_not_found" });
        return;
      }
      if (e instanceof SourceNotFoundError) {
        jsonRes(res, 404, { error: e.message, error_type: "source_not_found" });
        return;
      }
      throw e;
    }
  }

  // ── MCP-over-HTTP routes ───────────────────────────────────────────────
  if (await handleMcpRoute(req, res)) return;

  // ── Spec MCP transport (#102) ──────────────────────────────────────────
  if (await handleMcpHttpRoute(req, res)) return;

  jsonRes(res, 404, { error: "Not found" });
}
