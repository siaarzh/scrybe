import { describe, expect, it } from "vitest";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  DEFAULT_BRAKE_CONFIG, HostBrake, ThreadBudget, isHostBrakeEnabled, readHwmonTempC,
  type BrakeDecision, type BrakeReaders,
} from "../src/host-brake.js";

const GB = 1024 * 1024 * 1024;
const STEP = 5_000;

function fake(cores = 4, totalBytes = 16 * GB) {
  const s = { t: 1_000_000, host: 0, proc: 0, free: 8 * GB, temp: undefined as number | undefined, rss: 500 * 1024 * 1024, uptime: 0 };
  const readers: BrakeReaders = {
    nowMs: () => s.t,
    cores: () => cores,
    hostBusyMs: () => s.host,
    processCpuMs: () => s.proc,
    freeBytes: () => s.free,
    totalBytes: () => totalBytes,
    tempC: () => s.temp,
    rssBytes: () => s.rss,
    uptimeMs: () => s.uptime,
  };
  const brake = new HostBrake(readers, DEFAULT_BRAKE_CONFIG);
  /** Run `ms` of clock in 5 s steps with the given CPU use (in cores), checking at each step. */
  const run = (ms: number, others = 0, own = 0): BrakeDecision => {
    let d = brake.check();
    for (let i = 0; i < ms / STEP; i++) {
      s.t += STEP;
      s.uptime += STEP;
      s.host += (others + own) * STEP;
      s.proc += own * STEP;
      d = brake.check();
    }
    return d;
  };
  return { s, brake, run };
}

describe("others' CPU", () => {
  it("does not pause before the 30 s window has filled", () => {
    const { run } = fake();
    expect(run(15_000, 3.5).paused).toBe(false);
  });

  it("pauses once others use more than 60% of all cores for the window", () => {
    const { run } = fake();
    const d = run(35_000, 3);
    expect(d.paused).toBe(true);
    expect(d.reason).toBe("cpu");
    expect(d.othersCores).toBeCloseTo(3, 1);
  });

  it("does not pause at 50%", () => {
    const { run } = fake();
    expect(run(120_000, 2).paused).toBe(false);
  });

  it("subtracts this process's own CPU", () => {
    const { run } = fake();
    expect(run(120_000, 0, 4).paused).toBe(false);
  });

  it("resumes only after others stay under 40% for 60 s", () => {
    const { run } = fake();
    expect(run(40_000, 3).paused).toBe(true);
    // 30 s of low load fills the window; the 60 s hold is counted from there.
    expect(run(60_000, 1).paused).toBe(true);
    expect(run(40_000, 1).paused).toBe(false);
  });

  it("restarts the resume hold when load comes back", () => {
    const { run } = fake();
    run(40_000, 3);
    run(50_000, 0.5);
    run(35_000, 3);
    expect(run(30_000, 0.5).paused).toBe(true);
  });

  it("drops a delta that spans a long gap with no checks", () => {
    const { s, brake } = fake();
    brake.check();
    s.t += 10 * 60_000;
    s.host += 4 * 10 * 60_000;
    expect(brake.check().paused).toBe(false);
  });
});

describe("memory", () => {
  it("pauses below max(1.5 GB, 10% of RAM) and resumes 1 GB above it", () => {
    const { s, run } = fake(4, 16 * GB); // 10% of 16 GB = 1.6 GB
    s.free = 1.7 * GB;
    expect(run(STEP).paused).toBe(false);
    s.free = 1.5 * GB;
    expect(run(STEP)).toMatchObject({ paused: true, reason: "memory" });
    s.free = 2.5 * GB;
    expect(run(60_000).paused).toBe(true);
    s.free = 2.7 * GB;
    expect(run(STEP).paused).toBe(false);
  });

  it("uses the 1.5 GB floor on a small machine", () => {
    const { s, run } = fake(4, 8 * GB);
    s.free = 1.6 * GB;
    expect(run(STEP).paused).toBe(false);
    s.free = 1.4 * GB;
    expect(run(STEP).paused).toBe(true);
  });
});

describe("heat", () => {
  it("pauses at 85 C and resumes at 75 C", () => {
    const { s, run } = fake();
    s.temp = 84;
    expect(run(STEP).paused).toBe(false);
    s.temp = 85;
    expect(run(STEP)).toMatchObject({ paused: true, reason: "heat" });
    s.temp = 80;
    expect(run(60_000).paused).toBe(true);
    s.temp = 75;
    expect(run(STEP).paused).toBe(false);
  });

  it("never pauses where no sensor is readable", () => {
    const { s, run } = fake();
    s.temp = undefined;
    expect(run(120_000).paused).toBe(false);
  });
});

describe("holds and priority", () => {
  it("stays paused for at least 30 s after a brief dip", () => {
    const { s, run } = fake();
    s.free = 1 * GB;
    expect(run(STEP).paused).toBe(true);
    s.free = 8 * GB;
    expect(run(15_000).paused).toBe(true);
    expect(run(20_000).paused).toBe(false);
  });

  it("reports memory over heat over cpu", () => {
    const { s, run } = fake();
    run(40_000, 3);
    s.temp = 90;
    expect(run(STEP, 3).reason).toBe("heat");
    s.free = 1 * GB;
    expect(run(STEP, 3).reason).toBe("memory");
    s.free = 8 * GB;
    run(STEP, 3);
    expect(run(STEP, 3).reason).toBe("heat");
    s.temp = 60;
    expect(run(STEP, 3).reason).toBe("cpu");
  });
});

describe("no starvation", () => {
  it("lets one micro-batch through every 10 minutes while only CPU is the reason", () => {
    const { run } = fake();
    run(40_000, 3.5);
    const crawls: number[] = [];
    for (let m = 0; m < 25 * 60_000; m += STEP) {
      if (run(STEP, 3.5).crawl) crawls.push(m);
    }
    expect(crawls).toHaveLength(2);
    expect(crawls[1]! - crawls[0]!).toBeGreaterThanOrEqual(10 * 60_000 - STEP);
  });

  it("never crawls through a memory or heat pause", () => {
    for (const kind of ["memory", "heat"] as const) {
      const { s, run } = fake();
      if (kind === "memory") s.free = 1 * GB; else s.temp = 90;
      let crawled = false;
      for (let i = 0; i < (30 * 60_000) / STEP; i++) crawled ||= run(STEP, 3.5).crawl;
      expect(crawled).toBe(false);
    }
  });
});

describe("thread budget", () => {
  const at = (n: number) => n * 60_000;

  it("background runs use half the cores, shrinking as others grow (4 cores)", () => {
    const b = new ThreadBudget({ cores: 4, priority: "background" });
    expect(b.initial(0)).toBe(2);
    expect(b.poll(1.5, at(1))).toBeUndefined(); // floor(2.5) = 2 still
    expect(b.poll(3, at(2))).toBeUndefined(); // first sight of the new value
    expect(b.poll(3, at(3))).toBe(1);
  });

  it("scales to a 16-core machine", () => {
    const b = new ThreadBudget({ cores: 16, priority: "background" });
    expect(b.initial(2)).toBe(8);
    expect(b.poll(10, at(1))).toBeUndefined();
    expect(b.poll(10, at(2))).toBe(6);
    expect(b.poll(14.5, at(3))).toBeUndefined();
    expect(b.poll(14.5, at(4))).toBe(1);
  });

  it("changes only after the new value has held for 60 s", () => {
    const b = new ThreadBudget({ cores: 16, priority: "background" });
    b.initial(0);
    expect(b.poll(10, 0)).toBeUndefined();
    expect(b.poll(10, 59_000)).toBeUndefined();
    expect(b.poll(12, 60_000)).toBeUndefined(); // value moved again (4 threads): hold restarts
    expect(b.poll(12, 119_000)).toBeUndefined();
    expect(b.poll(12, 120_000)).toBe(4);
  });

  it("never changes more than once per 60 s", () => {
    const b = new ThreadBudget({ cores: 16, priority: "background" });
    b.initial(0);
    b.poll(10, 0);
    expect(b.poll(10, 60_000)).toBe(6);
    expect(b.poll(14.5, 61_000)).toBeUndefined();
    expect(b.poll(14.5, 119_000)).toBeUndefined();
    expect(b.poll(14.5, 121_000)).toBe(1);
  });

  it("starts an on-demand run at all cores and drops to the background budget once others pass 25%", () => {
    const b = new ThreadBudget({ cores: 4, priority: "on_demand" });
    expect(b.initial(0)).toBe(4);
    expect(b.poll(0.9, 0)).toBeUndefined();
    expect(b.poll(0.9, 120_000)).toBeUndefined(); // 22%: still all cores
    expect(b.poll(1.2, 130_000)).toBeUndefined(); // 30%: demoted, hold starts
    expect(b.poll(1.2, 189_000)).toBeUndefined();
    expect(b.poll(1.2, 190_000)).toBe(2);
    // Stays on the background rule for the rest of the run, even when others go quiet.
    expect(b.poll(0, 400_000)).toBeUndefined();
  });

  it("SCRYBE_INDEX_THREADS fixes the budget", () => {
    const b = new ThreadBudget({ cores: 16, priority: "on_demand", fixedThreads: 3 });
    expect(b.initial(0)).toBe(3);
    expect(b.poll(15, at(1))).toBeUndefined();
    expect(b.poll(15, at(10))).toBeUndefined();
  });
});

describe("off switch", () => {
  it("SCRYBE_HOST_BRAKE=0 disables the brake", () => {
    expect(isHostBrakeEnabled({ SCRYBE_HOST_BRAKE: "0" })).toBe(false);
    expect(isHostBrakeEnabled({})).toBe(true);
    expect(isHostBrakeEnabled({ SCRYBE_HOST_BRAKE: "1" })).toBe(true);
  });
});

describe("hwmon temperature", () => {
  const sensor = (root: string, dir: string, name: string | null, temps: Record<string, string>) => {
    mkdirSync(join(root, dir), { recursive: true });
    if (name !== null) writeFileSync(join(root, dir, "name"), `${name}\n`);
    for (const [f, v] of Object.entries(temps)) writeFileSync(join(root, dir, f), v);
  };

  it.skipIf(process.platform !== "linux")("takes the hottest reading of CPU-like sensors and ignores the rest", () => {
    const root = mkdtempSync(join(tmpdir(), "hwmon-"));
    sensor(root, "hwmon0", "coretemp", { temp1_input: "62000\n", temp2_input: "71000\n" });
    sensor(root, "hwmon1", "nvme", { temp1_input: "90000\n" });
    sensor(root, "hwmon2", "k10temp", { temp1_input: "55000\n" });
    expect(readHwmonTempC(root)).toBe(71);
  });

  it("skips unreadable sensors silently", () => {
    const root = mkdtempSync(join(tmpdir(), "hwmon-"));
    sensor(root, "hwmon0", null, { temp1_input: "99000\n" });
    sensor(root, "hwmon1", "acpitz", { temp1_input: "garbage\n" });
    expect(readHwmonTempC(root)).toBeUndefined();
    expect(readHwmonTempC(join(root, "missing"))).toBeUndefined();
  });
});
