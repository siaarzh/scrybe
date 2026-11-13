/**
 * Host brake: decides when indexing should pause so it never starves the machine,
 * and how many threads the local model may use. Pure logic over injectable readers;
 * it imports nothing from the daemon so it can run inside a worker thread too.
 */
import { cpus as osCpus, freemem, totalmem } from "node:os";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

export type BrakeReason = "cpu" | "memory" | "heat";
export type JobPriority = "on_demand" | "background";

const GB = 1024 * 1024 * 1024;

export interface BrakeReaders {
  nowMs(): number;
  cores(): number;
  /** Cumulative busy time of all cores, in ms. */
  hostBusyMs(): number;
  /** Cumulative CPU time of this process, in ms. */
  processCpuMs(): number;
  freeBytes(): number;
  totalBytes(): number;
  /** Hottest CPU sensor in degrees C, or undefined where none is readable. */
  tempC(): number | undefined;
  rssBytes(): number;
  uptimeMs(): number;
}

export interface BrakeConfig {
  sampleIntervalMs: number;
  windowMs: number;
  cpuPauseFraction: number;
  cpuResumeFraction: number;
  cpuResumeHoldMs: number;
  memPauseFloorBytes: number;
  memPauseFraction: number;
  memResumeMarginBytes: number;
  heatPauseC: number;
  heatResumeC: number;
  minPauseMs: number;
  crawlAfterMs: number;
}

export const DEFAULT_BRAKE_CONFIG: BrakeConfig = {
  sampleIntervalMs: 5_000,
  windowMs: 30_000,
  cpuPauseFraction: 0.6,
  cpuResumeFraction: 0.4,
  cpuResumeHoldMs: 60_000,
  memPauseFloorBytes: 1.5 * GB,
  memPauseFraction: 0.1,
  memResumeMarginBytes: 1 * GB,
  heatPauseC: 85,
  heatResumeC: 75,
  minPauseMs: 30_000,
  crawlAfterMs: 10 * 60_000,
};

export interface BrakeDecision {
  paused: boolean;
  /** First active of memory, heat, cpu. */
  reason?: BrakeReason;
  /** Let exactly one micro-batch through even though paused (CPU-only starvation guard). */
  crawl: boolean;
  othersCores: number;
}

interface Sample {
  t: number;
  dtMs: number;
  othersMs: number;
}

/** SCRYBE_HOST_BRAKE=0 turns the brake off entirely (no pausing, no thread cap). */
export function isHostBrakeEnabled(env: NodeJS.ProcessEnv = process.env): boolean {
  return env["SCRYBE_HOST_BRAKE"] !== "0";
}

const SENSOR_NAME = /coretemp|k10temp|cpu_thermal|acpitz|zenpower/;

export function readHwmonTempC(root = "/sys/class/hwmon"): number | undefined {
  if (process.platform !== "linux") return undefined;
  let max: number | undefined;
  let dirs: string[];
  try { dirs = readdirSync(root); } catch { return undefined; }
  for (const dir of dirs) {
    if (!dir.startsWith("hwmon")) continue;
    try {
      const name = readFileSync(join(root, dir, "name"), "utf8").trim();
      if (!SENSOR_NAME.test(name)) continue;
      for (const f of readdirSync(join(root, dir))) {
        if (!/^temp\d+_input$/.test(f)) continue;
        const v = Number(readFileSync(join(root, dir, f), "utf8").trim()) / 1000;
        if (Number.isFinite(v) && v > 0 && (max === undefined || v > max)) max = v;
      }
    } catch { /* unreadable sensor: skip silently */ }
  }
  return max;
}

export function defaultReaders(): BrakeReaders {
  // SCRYBE_HOST_BRAKE_TEST_SIGNALS: path to a JSON file {freeBytes?, tempC?, rssBytes?, uptimeMs?} that overrides those readings (tests only).
  const override = (): { freeBytes?: number; tempC?: number; rssBytes?: number; uptimeMs?: number } => {
    const path = process.env["SCRYBE_HOST_BRAKE_TEST_SIGNALS"];
    if (!path) return {};
    try { return JSON.parse(readFileSync(path, "utf8")); } catch { return {}; }
  };
  return {
    nowMs: () => Date.now(),
    cores: () => Math.max(1, osCpus().length),
    hostBusyMs: () => {
      let busy = 0;
      for (const c of osCpus()) busy += c.times.user + c.times.nice + c.times.sys + c.times.irq;
      return busy;
    },
    processCpuMs: () => {
      const u = process.cpuUsage();
      return (u.user + u.system) / 1000;
    },
    freeBytes: () => override().freeBytes ?? freemem(),
    totalBytes: () => totalmem(),
    tempC: () => override().tempC ?? readHwmonTempC(),
    rssBytes: () => override().rssBytes ?? process.memoryUsage().rss,
    uptimeMs: () => override().uptimeMs ?? process.uptime() * 1000,
  };
}

export class HostBrake {
  private ring: Sample[] = [];
  private last: { t: number; host: number; proc: number } | undefined;
  private paused = false;
  private pausedAt = 0;
  private memActive = false;
  private heatActive = false;
  private cpuActive = false;
  private cpuLowSince: number | undefined;
  private crawlClock = 0;
  private lastReason: BrakeReason | undefined;

  constructor(
    readonly readers: BrakeReaders = defaultReaders(),
    readonly cfg: BrakeConfig = DEFAULT_BRAKE_CONFIG,
  ) {}

  get cores(): number { return this.readers.cores(); }

  private sample(now: number): void {
    if (this.last && now - this.last.t < this.cfg.sampleIntervalMs) return;
    const host = this.readers.hostBusyMs();
    const proc = this.readers.processCpuMs();
    if (this.last) {
      const dtMs = now - this.last.t;
      // A long gap (nothing was checking) says nothing about the present; start the delta over.
      if (dtMs > this.cfg.sampleIntervalMs * 3) {
        this.ring = [];
      } else if (dtMs > 0) {
        this.ring.push({ t: now, dtMs, othersMs: Math.max(0, host - this.last.host - (proc - this.last.proc)) });
      }
    }
    this.last = { t: now, host, proc };
    const cutoff = now - this.cfg.windowMs;
    this.ring = this.ring.filter((s) => s.t > cutoff);
  }

  private windowStats(): { cores: number; coverageMs: number } {
    let ms = 0;
    let dt = 0;
    for (const s of this.ring) { ms += s.othersMs; dt += s.dtMs; }
    return { cores: dt > 0 ? ms / dt : 0, coverageMs: dt };
  }

  /** Others' CPU in cores, averaged over the window (0 until a sample exists). */
  othersCores(): number {
    return this.windowStats().cores;
  }

  /** Sample if due, then decide. Cheap to call as often as every micro-batch. */
  check(): BrakeDecision {
    const r = this.readers;
    const now = r.nowMs();
    this.sample(now);
    const cfg = this.cfg;
    const { cores: others, coverageMs } = this.windowStats();
    const hostCores = r.cores();

    const free = r.freeBytes();
    const pauseFree = Math.max(cfg.memPauseFloorBytes, cfg.memPauseFraction * r.totalBytes());
    if (!this.memActive && free < pauseFree) this.memActive = true;
    else if (this.memActive && free >= pauseFree + cfg.memResumeMarginBytes) this.memActive = false;

    const temp = r.tempC();
    if (temp === undefined) this.heatActive = false;
    else if (!this.heatActive && temp >= cfg.heatPauseC) this.heatActive = true;
    else if (this.heatActive && temp <= cfg.heatResumeC) this.heatActive = false;

    if (!this.cpuActive) {
      // The window itself is the 30 s hold; require it to be nearly full so a first blip cannot pause.
      if (coverageMs >= cfg.windowMs * 0.8 && others > cfg.cpuPauseFraction * hostCores) {
        this.cpuActive = true;
        this.cpuLowSince = undefined;
      }
    } else if (others < cfg.cpuResumeFraction * hostCores) {
      this.cpuLowSince ??= now;
      if (now - this.cpuLowSince >= cfg.cpuResumeHoldMs) { this.cpuActive = false; this.cpuLowSince = undefined; }
    } else {
      this.cpuLowSince = undefined;
    }

    const active: BrakeReason | undefined = this.memActive ? "memory" : this.heatActive ? "heat" : this.cpuActive ? "cpu" : undefined;
    let crawl = false;
    if (active) {
      if (!this.paused) { this.paused = true; this.pausedAt = now; this.crawlClock = now; }
      this.lastReason = active;
    } else if (this.paused && now - this.pausedAt >= cfg.minPauseMs) {
      this.paused = false;
      this.lastReason = undefined;
    }
    if (this.paused) {
      const cpuOnly = this.cpuActive && !this.memActive && !this.heatActive;
      if (cpuOnly && now - this.crawlClock >= cfg.crawlAfterMs) {
        crawl = true;
        this.crawlClock = now;
      }
    }
    return { paused: this.paused, reason: this.paused ? (active ?? this.lastReason) : undefined, crawl, othersCores: others };
  }
}

let shared: HostBrake | undefined;

/** One brake per process: all jobs see the same host. */
export function getHostBrake(): HostBrake {
  shared ??= new HostBrake();
  return shared;
}

/** Test hook: drop the shared brake. */
export function _resetHostBrakeForTests(): void {
  shared = undefined;
}

export interface ThreadBudgetOptions {
  cores: number;
  priority: JobPriority;
  /** SCRYBE_INDEX_THREADS: fixes the budget, no adaptation. */
  fixedThreads?: number;
  holdMs?: number;
  /** Others' CPU (fraction of all cores) above which an on-demand run falls back to the background budget. */
  demoteFraction?: number;
}

/** Thread count for one run of the local model, changed only after the new value has held and at most once per hold period. */
export class ThreadBudget {
  private current: number | undefined;
  private demoted = false;
  private candidate: number | undefined;
  private candidateSince = 0;
  private lastChangeAt = -Infinity;
  private readonly holdMs: number;
  private readonly demoteFraction: number;

  constructor(private readonly o: ThreadBudgetOptions) {
    this.holdMs = o.holdMs ?? 60_000;
    this.demoteFraction = o.demoteFraction ?? 0.25;
  }

  get nominal(): number { return Math.max(1, Math.floor(this.o.cores / 2)); }

  private target(others: number): number {
    if (this.o.fixedThreads) return this.o.fixedThreads;
    const background = Math.min(this.nominal, Math.max(1, Math.floor(this.o.cores - others)));
    if (this.o.priority === "background") return background;
    if (others > this.demoteFraction * this.o.cores) this.demoted = true;
    return this.demoted ? background : this.o.cores;
  }

  /** Thread count to load the model with when nothing is loaded yet. */
  initial(others = 0): number {
    this.current ??= this.target(others);
    return this.current;
  }

  /** The new thread count to apply now, or undefined to keep the current one. */
  poll(others: number, nowMs: number): number | undefined {
    const want = this.target(others);
    if (this.current === undefined) { this.current = want; return want; }
    if (want === this.current) { this.candidate = undefined; return undefined; }
    if (this.candidate !== want) { this.candidate = want; this.candidateSince = nowMs; }
    if (nowMs - this.candidateSince >= this.holdMs && nowMs - this.lastChangeAt >= this.holdMs) {
      this.current = want;
      this.lastChangeAt = nowMs;
      this.candidate = undefined;
      return want;
    }
    return undefined;
  }
}
