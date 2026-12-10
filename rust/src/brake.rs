//! Keeps indexing from starving the machine: when a job must wait, and how many threads the local model may use.
//! Mirrors `src/host-brake.ts` and `src/brake-gate.ts`.
use crate::host;
use crate::index::CANCELLED;
use anyhow::{bail, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const SAMPLE_MS: f64 = 5_000.0;
const WINDOW_MS: f64 = 30_000.0;
const CPU_PAUSE: f64 = 0.6;
const CPU_RESUME: f64 = 0.4;
const CPU_RESUME_HOLD_MS: f64 = 60_000.0;
const MEMORY_FLOOR: f64 = 1.5 * GB;
const MEMORY_SHARE: f64 = 0.1;
const MEMORY_MARGIN: f64 = GB;
const HEAT_PAUSE_C: f64 = 85.0;
const HEAT_RESUME_C: f64 = 75.0;
const MIN_PAUSE_MS: f64 = 30_000.0;
const CRAWL_AFTER_MS: f64 = 10.0 * 60_000.0;
/// No job is set aside this soon after the server starts, so every restart gets some work done.
const PARK_MIN_UPTIME_MS: f64 = 10.0 * 60_000.0;
const POLL: Duration = Duration::from_secs(5);

/// What the brake reads of the machine. A reading that can't be had never pauses anything.
pub trait Host {
    fn now_ms(&self) -> f64;
    fn cores(&self) -> usize;
    /// Busy time of all cores and of this process, both since some fixed moment.
    fn cpu_ms(&self) -> Option<(f64, f64)>;
    /// Available and total.
    fn memory(&self) -> Option<(f64, f64)>;
    fn temp_c(&self) -> Option<f64>;
}

#[derive(Debug, PartialEq)]
pub struct Decision {
    /// Why indexing waits: memory before heat before cpu.
    pub paused: Option<&'static str>,
    /// Let one batch through all the same, so a machine that is always busy gets there in the end.
    pub crawl: bool,
}

#[derive(Default)]
pub struct Brake {
    /// When, how long, and the CPU time others used in it.
    samples: VecDeque<(f64, f64, f64)>,
    last: Option<(f64, f64, f64)>,
    memory: bool,
    heat: bool,
    cpu: bool,
    cpu_low_since: Option<f64>,
    paused_at: Option<f64>,
    crawled_at: f64,
    reason: &'static str,
}

impl Brake {
    const fn new() -> Self {
        Brake { samples: VecDeque::new(), last: None, memory: false, heat: false, cpu: false, cpu_low_since: None, paused_at: None, crawled_at: 0.0, reason: "cpu" }
    }

    fn sample(&mut self, host: &dyn Host, now: f64) {
        if self.last.is_some_and(|(t, ..)| now - t < SAMPLE_MS) {
            return;
        }
        let Some((busy, own)) = host.cpu_ms() else { return };
        if let Some((t, last_busy, last_own)) = self.last {
            let dt = now - t;
            // A long gap says nothing about the present.
            if dt > SAMPLE_MS * 3.0 {
                self.samples.clear();
            } else {
                self.samples.push_back((now, dt, (busy - last_busy - (own - last_own)).max(0.0)));
            }
        }
        self.last = Some((now, busy, own));
        self.samples.retain(|(t, ..)| *t > now - WINDOW_MS);
    }

    /// Cores other programs use, over the window, and how much of it has been seen.
    fn others(&self) -> (f64, f64) {
        let (dt, used) = self.samples.iter().fold((0.0, 0.0), |(d, u), (_, dt, used)| (d + dt, u + used));
        (if dt > 0.0 { used / dt } else { 0.0 }, dt)
    }

    pub fn check(&mut self, host: &dyn Host) -> Decision {
        let now = host.now_ms();
        self.sample(host, now);
        let (others, seen) = self.others();
        let cores = host.cores() as f64;

        self.memory = host.memory().is_some_and(|(free, total)| {
            let floor = MEMORY_FLOOR.max(MEMORY_SHARE * total);
            free < if self.memory { floor + MEMORY_MARGIN } else { floor }
        });
        self.heat = host.temp_c().is_some_and(|t| if self.heat { t > HEAT_RESUME_C } else { t >= HEAT_PAUSE_C });
        if !self.cpu {
            // A nearly full window, so a first blip can't pause.
            if seen >= WINDOW_MS * 0.8 && others > CPU_PAUSE * cores {
                self.cpu = true;
                self.cpu_low_since = None;
            }
        } else if others < CPU_RESUME * cores {
            if now - *self.cpu_low_since.get_or_insert(now) >= CPU_RESUME_HOLD_MS {
                self.cpu = false;
                self.cpu_low_since = None;
            }
        } else {
            self.cpu_low_since = None;
        }

        let active = if self.memory { Some("memory") } else if self.heat { Some("heat") } else { self.cpu.then_some("cpu") };
        if let Some(reason) = active {
            if self.paused_at.is_none() {
                self.paused_at = Some(now);
                self.crawled_at = now;
            }
            self.reason = reason;
        } else if self.paused_at.is_some_and(|at| now - at >= MIN_PAUSE_MS) {
            self.paused_at = None;
        }
        let crawl = self.paused_at.is_some() && active == Some("cpu") && now - self.crawled_at >= CRAWL_AFTER_MS;
        if crawl {
            self.crawled_at = now;
        }
        Decision { paused: self.paused_at.map(|_| self.reason), crawl }
    }
}

/// One for the process: every job sees the same machine.
static BRAKE: Mutex<Brake> = Mutex::new(Brake::new());

/// `SCRYBE_HOST_BRAKE=0` turns it off: no pausing and no thread cap.
fn enabled() -> bool {
    std::env::var("SCRYBE_HOST_BRAKE").as_deref() != Ok("0")
}

/// `SCRYBE_INDEX_THREADS`, when it is a positive whole number.
pub fn fixed_threads() -> Option<usize> {
    let raw = std::env::var("SCRYBE_INDEX_THREADS").ok()?;
    let fixed = parse_threads(&raw);
    if fixed.is_none() {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| eprintln!("Invalid SCRYBE_INDEX_THREADS value {}; using default", serde_json::json!(raw)));
    }
    fixed
}

fn parse_threads(raw: &str) -> Option<usize> {
    let digits = raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
    // onnxruntime takes a 32-bit count.
    raw.parse::<i32>().ok().filter(|_| digits).map(|n| n as usize)
}

/// `ThreadBudget`: changed only after the new value has held a minute, and at most once a minute.
struct Budget {
    cores: usize,
    /// Cores this process may use: fewer in a container with a CPU limit, where more threads only get in each other's way.
    allowed: usize,
    on_demand: bool,
    fixed: Option<usize>,
    current: Option<usize>,
    demoted: bool,
    candidate: Option<(usize, f64)>,
    changed_at: f64,
}

impl Budget {
    const HOLD_MS: f64 = 60_000.0;
    /// The share of all cores others may use before a run someone asked for drops to the background budget.
    const DEMOTE: f64 = 0.25;

    fn new(cores: usize, allowed: usize, on_demand: bool, fixed: Option<usize>) -> Self {
        Budget { cores, allowed, on_demand, fixed, current: None, demoted: false, candidate: None, changed_at: f64::NEG_INFINITY }
    }

    fn target(&mut self, others: f64) -> usize {
        if let Some(n) = self.fixed {
            return n;
        }
        let background = (self.cores / 2).max(1).min(((self.cores as f64 - others).floor() as usize).max(1));
        self.demoted |= others > Self::DEMOTE * self.cores as f64;
        self.allowed.min(if self.on_demand && !self.demoted { self.cores } else { background })
    }

    /// The count to change to now; the first call always names one.
    fn poll(&mut self, others: f64, now: f64) -> Option<usize> {
        let want = self.target(others);
        let Some(current) = self.current else {
            self.current = Some(want);
            return self.current;
        };
        if want == current {
            self.candidate = None;
            return None;
        }
        let since = match self.candidate {
            Some((n, since)) if n == want => since,
            _ => {
                self.candidate = Some((want, now));
                now
            }
        };
        if now - since < Self::HOLD_MS || now - self.changed_at < Self::HOLD_MS {
            return None;
        }
        self.current = Some(want);
        self.changed_at = now;
        self.candidate = None;
        Some(want)
    }
}

/// What the gate asks of the job it holds.
pub enum Act {
    Pause(&'static str),
    Resume,
    /// Set the job aside for the next server; answers whether it was.
    Park,
}

/// Held by one job and passed before each batch.
pub struct Gate {
    /// Off for `--no-brake`: no waiting and every core.
    on: bool,
    budget: Mutex<Budget>,
    /// Own memory above which the job is set aside; 0 for never.
    park_bytes: u64,
    act: Box<dyn Fn(Act) -> bool + Send + Sync>,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gate")
    }
}

fn stopped(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::SeqCst))
}

impl Gate {
    pub fn new(on_demand: bool, brake: bool, park_bytes: u64, act: impl Fn(Act) -> bool + Send + Sync + 'static) -> Arc<Self> {
        let on = brake && enabled();
        let cores = host::Machine.cores();
        let allowed = std::thread::available_parallelism().map_or(cores, |n| n.get());
        let fixed = fixed_threads().or((!on).then_some(cores.min(allowed)));
        Arc::new(Gate { on, budget: Mutex::new(Budget::new(cores, allowed, on_demand, fixed)), park_bytes, act: Box::new(act) })
    }

    /// Threads to load the model with.
    pub fn threads(&self) -> Option<usize> {
        self.budget.lock().unwrap_or_else(|e| e.into_inner()).current
    }

    fn park_if_heavy(&self) -> Result<()> {
        let heavy = self.park_bytes > 0 && host::uptime_ms() >= PARK_MIN_UPTIME_MS && host::rss_bytes().is_some_and(|rss| rss > self.park_bytes as f64);
        if heavy && (self.act)(Act::Park) {
            bail!(CANCELLED);
        }
        Ok(())
    }

    /// Returns when the next batch may run, with the thread count when the model should change it.
    pub async fn pass(&self, cancel: Option<&AtomicBool>) -> Result<Option<usize>> {
        if stopped(cancel) {
            bail!(CANCELLED);
        }
        if self.on {
            self.park_if_heavy()?;
            let mut paused = false;
            let waited = self.wait(cancel, &mut paused).await;
            // A cancelled job is closed as it stands.
            if paused && !stopped(cancel) {
                (self.act)(Act::Resume);
            }
            waited?;
        }
        let others = BRAKE.lock().unwrap_or_else(|e| e.into_inner()).others().0;
        Ok(self.budget.lock().unwrap_or_else(|e| e.into_inner()).poll(others, host::Machine.now_ms()))
    }

    async fn wait(&self, cancel: Option<&AtomicBool>, paused: &mut bool) -> Result<()> {
        loop {
            let d = BRAKE.lock().unwrap_or_else(|e| e.into_inner()).check(&host::Machine);
            let Some(reason) = d.paused.filter(|_| !d.crawl) else { return Ok(()) };
            if !*paused {
                (self.act)(Act::Pause(reason));
                *paused = true;
            }
            let until = tokio::time::Instant::now() + POLL;
            while tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if stopped(cancel) {
                    bail!(CANCELLED);
                }
            }
            self.park_if_heavy()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Four cores and 16 GB, with `others` cores busy besides this process.
    struct Fake {
        now: Cell<f64>,
        busy: Cell<f64>,
        free: Cell<f64>,
        temp: Cell<Option<f64>>,
    }

    impl Host for Fake {
        fn now_ms(&self) -> f64 {
            self.now.get()
        }
        fn cores(&self) -> usize {
            4
        }
        fn cpu_ms(&self) -> Option<(f64, f64)> {
            // This process keeps one core busy throughout.
            Some((self.busy.get() + self.now.get(), self.now.get()))
        }
        fn memory(&self) -> Option<(f64, f64)> {
            Some((self.free.get(), 16.0 * GB))
        }
        fn temp_c(&self) -> Option<f64> {
            self.temp.get()
        }
    }

    fn fake() -> Fake {
        Fake { now: Cell::new(0.0), busy: Cell::new(0.0), free: Cell::new(8.0 * GB), temp: Cell::new(None) }
    }

    /// Checks every 5 s for `secs`, and returns the last decision and how many batches crawled through.
    fn go(b: &mut Brake, f: &Fake, secs: usize, others: f64) -> (Option<&'static str>, usize) {
        let (mut paused, mut crawled) = (None, 0);
        for _ in 0..secs / 5 {
            f.now.set(f.now.get() + 5_000.0);
            f.busy.set(f.busy.get() + others * 5_000.0);
            let d = b.check(f);
            paused = d.paused;
            crawled += d.crawl as usize;
        }
        (paused, crawled)
    }

    #[test]
    fn memory_pauses_below_the_floor_and_resumes_a_margin_above_it() {
        let (mut b, f) = (Brake::new(), fake());
        f.free.set(1.61 * GB);
        assert_eq!(go(&mut b, &f, 5, 0.0).0, None);
        f.free.set(1.59 * GB);
        assert_eq!(go(&mut b, &f, 5, 0.0).0, Some("memory"), "a tenth of 16 GB");
        f.free.set(2.5 * GB);
        assert_eq!(go(&mut b, &f, 60, 0.0).0, Some("memory"));
        f.free.set(2.7 * GB);
        assert_eq!(go(&mut b, &f, 5, 0.0).0, None);
    }

    #[test]
    fn heat_pauses_at_85_until_75_and_for_half_a_minute_at_least() {
        let (mut b, f) = (Brake::new(), fake());
        f.temp.set(Some(85.0));
        assert_eq!(go(&mut b, &f, 5, 0.0).0, Some("heat"));
        f.temp.set(Some(75.0));
        assert_eq!(go(&mut b, &f, 25, 0.0).0, Some("heat"), "25 s in");
        assert_eq!(go(&mut b, &f, 5, 0.0).0, None);
        f.temp.set(Some(90.0));
        go(&mut b, &f, 60, 0.0);
        f.temp.set(Some(76.0));
        assert_eq!(go(&mut b, &f, 60, 0.0).0, Some("heat"));
        f.temp.set(None);
        assert_eq!(go(&mut b, &f, 5, 0.0).0, None, "no sensor, no heat");
    }

    #[test]
    fn other_programs_pause_it_after_a_full_window_and_own_work_never_does() {
        let (mut b, f) = (Brake::new(), fake());
        assert_eq!(go(&mut b, &f, 120, 2.3).0, None, "under 60% of four cores");
        let (mut b, f) = (Brake::new(), fake());
        assert_eq!(go(&mut b, &f, 25, 3.0).0, None);
        assert_eq!(go(&mut b, &f, 5, 3.0).0, Some("cpu"));
        // The window has to empty, then stay under 40% for a minute.
        assert_eq!(go(&mut b, &f, 60, 0.0).0, Some("cpu"));
        assert_eq!(go(&mut b, &f, 30, 0.0).0, None);
    }

    #[test]
    fn a_machine_that_is_always_busy_lets_one_batch_through_every_ten_minutes() {
        let (mut b, f) = (Brake::new(), fake());
        assert_eq!(go(&mut b, &f, 30, 4.0), (Some("cpu"), 0));
        assert_eq!(go(&mut b, &f, 595, 4.0).1, 0);
        assert_eq!(go(&mut b, &f, 605, 4.0).1, 2);
        f.temp.set(Some(95.0));
        assert_eq!(go(&mut b, &f, 1300, 4.0), (Some("heat"), 0), "only when nothing but the CPU is short");
    }

    #[test]
    fn a_gap_in_the_readings_starts_the_window_over() {
        let (mut b, f) = (Brake::new(), fake());
        go(&mut b, &f, 25, 4.0);
        f.now.set(f.now.get() + 600_000.0);
        f.busy.set(f.busy.get() + 2_400_000.0);
        assert_eq!(b.check(&f).paused, None);
        assert_eq!(b.others(), (0.0, 0.0));
    }

    #[test]
    fn background_work_gets_half_the_cores_and_less_when_others_need_them() {
        let mut b = Budget::new(8, 8, false, None);
        assert_eq!(b.poll(0.0, 0.0), Some(4));
        assert_eq!(b.poll(6.5, 1_000.0), None);
        assert_eq!(b.poll(6.5, 60_000.0), None, "held 59 s");
        assert_eq!(b.poll(6.5, 61_000.0), Some(1));
        assert_eq!(b.poll(0.0, 62_000.0), None);
        assert_eq!(b.poll(0.0, 122_000.0), Some(4));
        assert_eq!(Budget::new(1, 1, false, None).poll(9.0, 0.0), Some(1));
    }

    #[test]
    fn a_run_someone_asked_for_gets_every_core_until_others_need_them() {
        let mut b = Budget::new(4, 4, true, None);
        assert_eq!(b.poll(1.0, 0.0), Some(4), "a quarter is not over a quarter");
        assert_eq!(b.poll(1.1, 1_000.0), None);
        assert_eq!(b.poll(0.0, 61_000.0), Some(2), "and it stays down");
        assert_eq!(b.poll(0.0, 600_000.0), None);
        assert_eq!(Budget::new(8, 2, true, None).poll(0.0, 0.0), Some(2), "a limit of two cores");
        let mut b = Budget::new(4, 2, true, Some(3));
        assert_eq!((b.poll(4.0, 0.0), b.poll(0.0, 999_000.0)), (Some(3), None));
    }

    #[test]
    fn a_thread_count_is_a_positive_whole_number() {
        assert_eq!(["1", "12"].map(parse_threads), [Some(1), Some(12)]);
        assert_eq!(["0", "", "-1", "+2", "2.5", "02", " 2", "two", "99999999999"].map(parse_threads), [None; 9]);
    }
}
