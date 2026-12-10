//! The server's memory guard. Mirrors `src/daemon/rss-guard.ts` and the sampler it rides on: every sample
//! interval the server records its resident size, and over the soft ceiling with nothing running or queued
//! it restarts itself; over the hard ceiling it restarts whatever is running.
use crate::jsstr::parse_int;
use serde_json::{json, Value};
use std::time::Duration;

const MB: u64 = 1024 * 1024;

/// `SCRYBE_DAEMON_MEM_SAMPLE_MS`: 60 s by default, 0 turns the sampler and the guard off.
pub fn sample_interval(raw: Option<&str>) -> Duration {
    let ms = raw.and_then(parse_int).filter(|v| *v >= 0.0).unwrap_or(60_000.0);
    Duration::from_millis(ms as u64)
}

/// A ceiling in bytes: `0` turns it off, a positive whole number of MB sets it, anything else is the default.
fn ceiling(raw: Option<&str>, default_mb: u64) -> u64 {
    match raw.and_then(parse_int) {
        Some(v) if v == 0.0 => 0,
        Some(v) if v > 0.0 => v as u64 * MB,
        _ => default_mb * MB,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub soft: u64,
    pub hard: u64,
    /// How long after ordering a restart the process may still be alive before it is ended.
    pub watchdog: Duration,
    pub watchdog_max: Duration,
    pub restart_drain: Duration,
}

impl Limits {
    pub fn from(var: impl Fn(&str) -> Option<String>) -> Limits {
        let int = |name: &str| var(name).as_deref().and_then(parse_int);
        let restart_drain = int("SCRYBE_DAEMON_RESTART_DRAIN_MS").map_or(2_000.0, |v| v.max(0.0)) as u64;
        // A healthy restart drains for the longer of its own cap and the 30 s other jobs get, then tears down.
        let healthy = restart_drain.max(30_000) + 15_000;
        let watchdog = int("SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MS").filter(|v| *v > 0.0).map_or(120_000, |v| v as u64).max(healthy * 2);
        let watchdog_max = int("SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MAX_MS").filter(|v| *v > 0.0).map_or(30 * 60_000, |v| v as u64).max(watchdog);
        Limits {
            soft: ceiling(var("SCRYBE_DAEMON_MAX_RSS_MB").as_deref(), 1536),
            hard: ceiling(var("SCRYBE_DAEMON_MAX_RSS_HARD_MB").as_deref(), 3072),
            watchdog: Duration::from_millis(watchdog),
            watchdog_max: Duration::from_millis(watchdog_max),
            restart_drain: Duration::from_millis(restart_drain),
        }
    }

    pub fn from_env() -> Limits {
        Limits::from(|name| std::env::var(name).ok())
    }

    /// `resolveParkRssBytes`: own memory above which a running job is set aside, from `SCRYBE_BRAKE_PARK_RSS_MB` or
    /// halfway between the ceilings, and the record to log when the given level had to move. 0 for never.
    pub fn park_bytes(&self, raw: Option<&str>) -> (u64, Option<Value>) {
        let (soft, hard) = (self.soft, self.hard);
        if soft == 0 || hard == 0 {
            return (0, None);
        }
        let Some(given) = raw.and_then(parse_int).filter(|v| *v > 0.0).map(|v| (v as u64).saturating_mul(MB)) else { return ((soft + hard).div_ceil(2), None) };
        let moved = |event: &str, to: u64, message: &str| (to, Some(json!({ "event": event, "level": "warn", "configuredBytes": given, "parkBytes": to, "message": message })));
        if given >= hard {
            return moved("brake.park-level-lowered", soft.max(hard - MB), "SCRYBE_BRAKE_PARK_RSS_MB is at or above SCRYBE_DAEMON_MAX_RSS_HARD_MB; parking just under the hard ceiling instead");
        }
        if given < soft {
            return moved("brake.park-level-raised", soft, "SCRYBE_BRAKE_PARK_RSS_MB is below SCRYBE_DAEMON_MAX_RSS_MB; parking at the soft ceiling instead");
        }
        (given, None)
    }

    pub fn enabled(&self) -> bool {
        self.soft > 0 || self.hard > 0
    }

    /// The watchdog window after `failures` restarts that never completed: doubling, capped.
    pub fn window(&self, failures: u32) -> Duration {
        let doubled = self.watchdog.as_millis().saturating_mul(1u128 << failures.min(64));
        Duration::from_millis(doubled.min(self.watchdog_max.as_millis()) as u64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    Below,
    DeferredBusy,
    IdleRestart,
    HardCeilingRestart,
}

impl Decision {
    pub fn reason(self) -> &'static str {
        match self {
            Decision::Below => "below-threshold",
            Decision::DeferredBusy => "deferred-busy",
            Decision::IdleRestart => "idle-restart",
            Decision::HardCeilingRestart => "hard-ceiling-restart",
        }
    }

    pub fn restarts(self) -> bool {
        matches!(self, Decision::IdleRestart | Decision::HardCeilingRestart)
    }
}

/// `evaluateRss`: the decision, and the record it logs (none below the soft ceiling).
pub fn evaluate(limits: &Limits, rss: u64, active: usize, pending: usize) -> (Decision, Option<Value>) {
    if limits.hard > 0 && rss > limits.hard {
        let record = json!({ "event": "rss-guard.restart", "level": "warn", "reason": "hard-ceiling-restart", "rssBytes": rss, "thresholdBytes": limits.hard, "softThresholdBytes": limits.soft });
        return (Decision::HardCeilingRestart, Some(record));
    }
    if limits.soft > 0 && rss > limits.soft {
        let idle = active == 0 && pending == 0;
        let decision = if idle { Decision::IdleRestart } else { Decision::DeferredBusy };
        let (event, level) = if idle { ("rss-guard.restart", "warn") } else { ("rss-guard.deferred", "info") };
        let record = json!({ "event": event, "level": level, "reason": decision.reason(), "rssBytes": rss, "thresholdBytes": limits.soft, "hardThresholdBytes": limits.hard, "queueActive": active, "queuePending": pending });
        return (decision, Some(record));
    }
    (Decision::Below, None)
}

/// `emitSample`'s record. There is no JavaScript heap to report, so only the resident size.
pub fn sample_record(rss: u64) -> Value {
    json!({ "event": "mem-sample", "level": "info", "rssBytes": rss })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(vars: &[(&str, &str)]) -> Limits {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Limits::from(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    #[test]
    fn the_defaults_match_todays_build() {
        let l = limits(&[]);
        assert_eq!((l.soft, l.hard), (1536 * MB, 3072 * MB));
        // A healthy restart takes at most 30 s for other jobs plus 15 s of teardown; doubled, 90 s is under the 120 s default.
        assert_eq!((l.watchdog, l.watchdog_max, l.restart_drain), (Duration::from_secs(120), Duration::from_secs(1800), Duration::from_secs(2)));
        assert_eq!(sample_interval(None), Duration::from_secs(60));
        assert_eq!(sample_interval(Some("0")), Duration::ZERO);
        assert_eq!(sample_interval(Some("-5")), Duration::from_secs(60));
    }

    #[test]
    fn a_ceiling_reads_like_parse_int() {
        let l = limits(&[("SCRYBE_DAEMON_MAX_RSS_MB", "0"), ("SCRYBE_DAEMON_MAX_RSS_HARD_MB", "2048mb")]);
        assert_eq!((l.soft, l.hard), (0, 2048 * MB));
        assert!(l.enabled());
        // parseInt("0.5") is 0, which turns the ceiling off; a negative or a word is the default.
        let l = limits(&[("SCRYBE_DAEMON_MAX_RSS_MB", "0.5"), ("SCRYBE_DAEMON_MAX_RSS_HARD_MB", "-1")]);
        assert_eq!((l.soft, l.hard), (0, 3072 * MB));
        assert!(!limits(&[("SCRYBE_DAEMON_MAX_RSS_MB", "0"), ("SCRYBE_DAEMON_MAX_RSS_HARD_MB", "0")]).enabled());
    }

    #[test]
    fn a_job_is_set_aside_between_the_two_ceilings() {
        let l = limits(&[]);
        assert_eq!(l.park_bytes(None), (2304 * MB, None));
        assert_eq!(l.park_bytes(Some("junk")), (2304 * MB, None));
        assert_eq!(l.park_bytes(Some("1536")), (1536 * MB, None));
        let at = |raw| { let (bytes, record) = l.park_bytes(Some(raw)); (bytes / MB, record.unwrap()["event"].as_str().unwrap().to_string()) };
        assert_eq!(at("100"), (1536, "brake.park-level-raised".into()));
        assert_eq!(at("3072"), (3071, "brake.park-level-lowered".into()));
        for off in ["SCRYBE_DAEMON_MAX_RSS_MB", "SCRYBE_DAEMON_MAX_RSS_HARD_MB"] {
            assert_eq!(limits(&[(off, "0")]).park_bytes(Some("2000")), (0, None));
        }
    }

    #[test]
    fn the_watchdog_never_drops_under_a_healthy_restart_and_doubles_to_its_cap() {
        let l = limits(&[("SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MS", "10"), ("SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MAX_MS", "1")]);
        assert_eq!((l.watchdog, l.watchdog_max), (Duration::from_secs(90), Duration::from_secs(90)));
        let l = limits(&[("SCRYBE_DAEMON_RESTART_DRAIN_MS", "60000"), ("SCRYBE_DAEMON_RSS_GUARD_WATCHDOG_MAX_MS", "600000")]);
        assert_eq!(l.watchdog, Duration::from_secs(150));
        assert_eq!([l.window(0), l.window(1), l.window(2), l.window(40)], [150, 300, 600, 600].map(Duration::from_secs));
    }

    #[test]
    fn decisions_follow_the_ceilings_and_the_queue() {
        let l = limits(&[]);
        assert_eq!(evaluate(&l, 1536 * MB, 0, 0), (Decision::Below, None));
        let (d, r) = evaluate(&l, 1536 * MB + 1, 0, 0);
        assert_eq!(d, Decision::IdleRestart);
        assert_eq!(r.unwrap(), json!({ "event": "rss-guard.restart", "level": "warn", "reason": "idle-restart", "rssBytes": 1536 * MB + 1, "thresholdBytes": 1536 * MB, "hardThresholdBytes": 3072 * MB, "queueActive": 0, "queuePending": 0 }));
        for (active, pending) in [(1, 0), (0, 1)] {
            let (d, r) = evaluate(&l, 2000 * MB, active, pending);
            assert_eq!(d, Decision::DeferredBusy);
            assert_eq!(r.unwrap()["event"], "rss-guard.deferred");
        }
        let (d, r) = evaluate(&l, 3072 * MB + 1, 3, 9);
        assert_eq!(d, Decision::HardCeilingRestart);
        assert_eq!(r.unwrap(), json!({ "event": "rss-guard.restart", "level": "warn", "reason": "hard-ceiling-restart", "rssBytes": 3072 * MB + 1, "thresholdBytes": 3072 * MB, "softThresholdBytes": 1536 * MB }));
        let soft_off = limits(&[("SCRYBE_DAEMON_MAX_RSS_MB", "0")]);
        assert_eq!(evaluate(&soft_off, 3000 * MB, 0, 0).0, Decision::Below);
    }
}
