import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

// An enqueue that never resolves stands for a job that never starts (queue busy or paused).
vi.mock("../src/daemon/queue.js", () => ({
  enqueue: vi.fn(() => new Promise<string>(() => {})),
  initQueue: vi.fn(),
  getQueueStats: vi.fn().mockReturnValue({ active: 0, pending: 0, maxConcurrent: 1 }),
  stopQueue: vi.fn(),
}));

vi.mock("../src/cursors.js", () => ({
  loadCursor: vi.fn().mockReturnValue("2024-01-01T00:00:00Z"),
  saveCursor: vi.fn(),
  deleteCursor: vi.fn(),
}));

vi.mock("../src/daemon/idle-state.js", () => ({
  getState: vi.fn().mockReturnValue("hot"),
  onStateChange: vi.fn(),
  touchActive: vi.fn(),
  getDebounceMs: vi.fn((ms: number) => ms),
  _resetForTests: vi.fn(),
}));

vi.mock("../src/daemon/events.js", () => ({ diagEmit: vi.fn() }));

function project(id: string, host: string) {
  return {
    id, description: "",
    sources: [{
      source_id: "issues",
      source_config: { type: "ticket" as const, provider: "gitlab", base_url: `https://${host}`, project_id: "1", token: "t" },
    }],
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  process.env["SCRYBE_DAEMON_TICKET_ACTIVE_MS"] = "1000";
  process.env["SCRYBE_DAEMON_TICKET_IDLE_MS"] = "5000";
  delete process.env["SCRYBE_DAEMON_NO_TICKET_FETCH"];
  vi.useFakeTimers();
});

afterEach(async () => {
  vi.useRealTimers();
  delete process.env["SCRYBE_DAEMON_TICKET_ACTIVE_MS"];
  delete process.env["SCRYBE_DAEMON_TICKET_IDLE_MS"];
  try {
    const { stopTicketPoller } = await import("../src/daemon/ticket-poller.js");
    stopTicketPoller();
  } catch { /* ignore */ }
});

describe("ticket poller with jobs that never start", () => {
  it("still polls the other projects after two slow enqueues", async () => {
    const { enqueue } = await import("../src/daemon/queue.js");
    const { initTicketPoller, startTicketPoller } = await import("../src/daemon/ticket-poller.js");
    initTicketPoller({ pushEvent: vi.fn() });
    startTicketPoller([project("a", "a.example.com"), project("b", "b.example.com"), project("c", "c.example.com")]);

    await vi.advanceTimersByTimeAsync(1100);
    await vi.advanceTimersByTimeAsync(10_000);

    const polled = new Set(vi.mocked(enqueue).mock.calls.map((c) => c[0].projectId));
    expect(polled).toEqual(new Set(["a", "b", "c"]));
  });

  it("does not log a dropped request as enqueued", async () => {
    const { enqueue } = await import("../src/daemon/queue.js");
    vi.mocked(enqueue).mockImplementation((req) => { req.onDropped?.("quarantined", "gave-up"); return Promise.resolve("gave-up"); });
    const pushEvent = vi.fn();
    const { initTicketPoller, startTicketPoller } = await import("../src/daemon/ticket-poller.js");
    initTicketPoller({ pushEvent });
    startTicketPoller([project("a", "a.example.com")]);
    await vi.advanceTimersByTimeAsync(1100);

    const polls = pushEvent.mock.calls.map((c) => c[0].detail).filter((d) => d?.phase === "ticket-poller" && "enqueued" in d);
    expect(polls.length).toBeGreaterThan(0);
    expect(polls.every((d) => d.enqueued === false && d.dropped === "quarantined")).toBe(true);
    vi.mocked(enqueue).mockImplementation(() => new Promise<string>(() => {}));
  });
});

describe("enqueueDetached", () => {
  it("returns without waiting for a job that never starts", async () => {
    const { enqueueDetached } = await import("../src/daemon/enqueue-detached.js");
    await expect(enqueueDetached({ projectId: "p" }, () => {})).resolves.toBeNull();
  });

  it("reports a request the queue dropped", async () => {
    const { enqueue } = await import("../src/daemon/queue.js");
    vi.mocked(enqueue).mockImplementationOnce((req) => { req.onDropped?.("quarantined", "gave-up"); return Promise.resolve("gave-up"); });
    const { enqueueDetached } = await import("../src/daemon/enqueue-detached.js");
    await expect(enqueueDetached({ projectId: "p" }, () => {})).resolves.toBe("quarantined");
  });

  it("throws a rejection that is already known, such as a full queue", async () => {
    const { enqueue } = await import("../src/daemon/queue.js");
    vi.mocked(enqueue).mockReturnValueOnce(Promise.reject(new Error("Queue at capacity")));
    const { enqueueDetached } = await import("../src/daemon/enqueue-detached.js");
    const late = vi.fn();
    await expect(enqueueDetached({ projectId: "p" }, late)).rejects.toThrow("Queue at capacity");
    await Promise.resolve();
    expect(late).not.toHaveBeenCalled();
  });

  it("hands a later rejection to the callback instead of leaving it unhandled", async () => {
    const { enqueue } = await import("../src/daemon/queue.js");
    let fail!: (e: Error) => void;
    vi.mocked(enqueue).mockReturnValueOnce(new Promise<string>((_, rej) => { fail = rej; }));
    const { enqueueDetached } = await import("../src/daemon/enqueue-detached.js");
    const late = vi.fn();
    await enqueueDetached({ projectId: "p" }, late);
    fail(new Error("Queue stopped"));
    await Promise.resolve();
    await Promise.resolve();
    expect(late).toHaveBeenCalledTimes(1);
    expect(late.mock.calls[0]![0].message).toBe("Queue stopped");
  });
});
