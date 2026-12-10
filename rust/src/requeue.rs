//! Jobs an earlier server left behind: closed when the next one starts, and run again unless restarts keep
//! killing them. Mirrors `reconcileOrphanedJobs`, `findRequeueQuarantine` and `pruneOldJobs` in `src/jobs-store.ts`.
use crate::branches::resolve_branch;
use crate::jobs::{now_ms, Rows};
use crate::registry::{Project, Source};
use anyhow::Result;
use rusqlite::{params, OptionalExtension, ToSql};

const RESTART: &str = "interrupted by daemon restart";
const DEFERRED: &str = "deferred for memory; re-queued after daemon restart";
const GAVE_UP: &str = "interrupted by daemon restart; not re-queued after repeated interruptions";
/// Automatic re-runs of one piece of work before it is given up on.
const MAX_ATTEMPTS: i64 = 2;
/// How long background requests for work that was given up on are dropped, unless a run of it finishes.
const QUARANTINE_MS: i64 = 6 * 60 * 60 * 1000;

/// A closed job's work, to run again.
#[derive(Clone, Debug, PartialEq)]
pub struct Again {
    pub project: String,
    pub source: Option<String>,
    pub branch: Option<String>,
    pub content_ref: Option<String>,
    pub full: bool,
    pub attempt: i64,
}

impl Again {
    fn same_work(&self, o: &Again) -> bool {
        (&self.project, &self.source, &self.branch, &self.content_ref) == (&o.project, &o.source, &o.branch, &o.content_ref)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Reconciled {
    pub interrupted: usize,
    pub cancelled: usize,
    pub sample: Vec<String>,
    pub again: Vec<Again>,
    /// Closed jobs whose work had already run again the most times allowed.
    pub gave_up: usize,
}

struct Dead {
    id: String,
    project: String,
    source: Option<String>,
    branch: Option<String>,
    content_ref: Option<String>,
    full: bool,
    deferred: bool,
    started_at: Option<i64>,
    attempt: i64,
}

impl Dead {
    fn same_work(&self, o: &Dead) -> bool {
        (&self.project, &self.source, &self.branch, &self.content_ref) == (&o.project, &o.source, &o.branch, &o.content_ref)
    }
}

/// The most re-runs among jobs a restart cut off; -1 when every one was set aside for memory.
fn counted(rows: &[Dead]) -> i64 {
    rows.iter().filter(|r| !r.deferred).map(|r| r.attempt).max().unwrap_or(-1)
}

fn given(v: &Option<String>) -> Option<String> {
    v.clone().filter(|s| !s.is_empty())
}

/// Closes jobs queued before `before`: `interrupted`, or `cancelled` if the project is gone. With no project list
/// to go by, nothing counts as gone and nothing runs again.
pub fn reconcile(rows: &Rows, before: i64, projects: Option<&[Project]>) -> Result<Reconciled> {
    const PENDING: &str = "status IN ('queued','running','paused') AND queued_at < ?";
    const SET_ASIDE: &str = "status='deferred_memory' AND queued_at < ?";
    let (registered, removed, ids) = match projects {
        Some(p) => {
            // "*" is the project of a job over every project.
            let ids: Vec<&str> = p.iter().map(|p| p.id.as_str()).chain(["*"]).collect();
            let marks = vec!["?"; ids.len()].join(",");
            (format!("project_id IN ({marks})"), format!("project_id NOT IN ({marks})"), ids)
        }
        None => ("1".into(), "0".into(), vec![]),
    };
    let now = now_ms();
    let mut out = Reconciled::default();
    let mut groups: Vec<Vec<Dead>> = vec![];
    {
        let mut conn = rows.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let with_ids = |head: &[&dyn ToSql], sql: &str| -> Result<usize> {
            let vals: Vec<&dyn ToSql> = head.iter().copied().chain(ids.iter().map(|id| id as &dyn ToSql)).collect();
            Ok(tx.execute(sql, &vals[..])?)
        };
        out.sample = {
            let mut stmt = tx.prepare(&format!("SELECT job_id FROM jobs WHERE ({PENDING}) OR ({SET_ASIDE}) ORDER BY queued_at LIMIT 5"))?;
            let found = stmt.query_map([before, before], |r| r.get(0))?;
            found.collect::<rusqlite::Result<_>>()?
        };
        let dead: Vec<Dead> = if projects.is_some() {
            // A run inside another process may still be alive there, so only a server's own jobs run again.
            let mut stmt = tx.prepare(&format!(
                "SELECT job_id, project_id, source_id, branch, content_ref, mode, status, started_at, requeue_attempt FROM jobs
                 WHERE (({PENDING}) OR ({SET_ASIDE})) AND type='reindex' AND origin='daemon' AND project_id!='*' AND {registered} ORDER BY queued_at"
            ))?;
            let vals: Vec<&dyn ToSql> = [&before as &dyn ToSql, &before].into_iter().chain(ids.iter().map(|id| id as &dyn ToSql)).collect();
            let found = stmt.query_map(&vals[..], |r| {
                Ok(Dead {
                    id: r.get(0)?,
                    project: r.get(1)?,
                    source: r.get(2)?,
                    branch: r.get(3)?,
                    content_ref: r.get(4)?,
                    full: r.get::<_, String>(5)? == "full",
                    deferred: r.get::<_, String>(6)? == "deferred_memory",
                    started_at: r.get(7)?,
                    attempt: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                })
            })?;
            found.collect::<rusqlite::Result<_>>()?
        } else {
            vec![]
        };
        let close = |message: &str, which: &str| with_ids(&[&message, &now, &before], &format!("UPDATE jobs SET status='interrupted', error_message=?, finished_at=? WHERE {which} AND {registered}"));
        out.interrupted = close(RESTART, PENDING)? + close(DEFERRED, SET_ASIDE)?;
        out.cancelled = with_ids(&[&now, &before, &before], &format!("UPDATE jobs SET status='cancelled', error_message='project no longer exists (zombie cleanup)', finished_at=? WHERE (({PENDING}) OR ({SET_ASIDE})) AND {removed}"))?;
        for row in dead {
            let wanted = match given(&row.source) {
                // A full run of a whole project that never started was refused, so it is only closed.
                None => !(row.full && row.started_at.is_none()),
                Some(s) => projects.into_iter().flatten().any(|p| p.id == row.project && p.sources.iter().any(|x| x.source_id == s)),
            };
            if !wanted {
                continue;
            }
            match groups.iter_mut().find(|g| g[0].same_work(&row)) {
                Some(g) => g.push(row),
                None => groups.push(vec![row]),
            }
        }
        // The limit is per piece of work: one job over it stops its siblings too.
        for group in groups.extract_if(.., |g| counted(g) >= MAX_ATTEMPTS) {
            for row in &group {
                tx.execute("UPDATE jobs SET error_message=? WHERE job_id=?", [GAVE_UP, &row.id])?;
            }
            out.gave_up += group.len();
        }
        tx.commit()?;
    }
    for group in &groups {
        let first = &group[0];
        // Being set aside for memory is how a large build finishes across restarts, so it doesn't count as a failure.
        let carried = group.iter().filter(|r| r.deferred).map(|r| r.attempt).max().unwrap_or(0);
        let base = Again { project: first.project.clone(), source: given(&first.source), branch: given(&first.branch), content_ref: given(&first.content_ref), full: false, attempt: (counted(group) + 1).max(carried).max(0) };
        let full: Vec<&Dead> = group.iter().filter(|r| r.full).collect();
        if full.is_empty() {
            add(&mut out.again, base);
            continue;
        }
        // Finished in the dead run means finished after the latest full request started.
        let started = full.iter().map(|r| r.started_at).collect::<Option<Vec<_>>>().and_then(|s| s.into_iter().max());
        let sources = projects.into_iter().flatten().filter(|p| p.id == first.project).flat_map(|p| &p.sources);
        for source in sources.filter(|s| base.source.as_ref().is_none_or(|want| *want == s.source_id)) {
            let mode = resume_full(rows, &first.project, source, first.branch.as_deref(), started)?.or((group.len() > full.len()).then_some(false));
            if let Some(full) = mode {
                add(&mut out.again, Again { source: Some(source.source_id.clone()), full, ..base.clone() });
            }
        }
    }
    Ok(out)
}

/// Several dead jobs for one piece of work become one run: full if any needs it.
fn add(all: &mut Vec<Again>, one: Again) {
    match all.iter_mut().find(|a| a.same_work(&one)) {
        Some(a) => {
            a.full |= one.full;
            a.attempt = a.attempt.max(one.attempt);
        }
        None => all.push(one),
    }
}

/// Whether a source of a dead full run needs a full run again (`true`) or an incremental one resumes it, as its hashes
/// are saved file by file. `None` when it had finished.
fn resume_full(rows: &Rows, project: &str, source: &Source, branch: Option<&str>, started: Option<i64>) -> Result<Option<bool>> {
    let branch = match branch {
        Some(b) if source.kind() == "code" => b.to_string(),
        _ => resolve_branch(source),
    };
    let state: Option<(Option<i64>, Option<i64>, Option<i64>)> = rows
        .lock()
        .query_row("SELECT full_started_at, full_wiped_at, last_indexed_at FROM branch_state WHERE project_id=? AND source_id=? AND branch=?", [project, &source.source_id, &branch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(match (state, started) {
        // An older version can leave a wipe from a run before this one.
        (Some((Some(began), wiped, _)), _) => Some(!wiped.is_some_and(|w| w >= began)),
        (Some((None, _, Some(indexed))), Some(started)) if indexed >= started => None,
        _ => Some(true),
    })
}

/// The job that gave up on this work in the last six hours, unless a later run of it finished.
pub fn quarantined_by(rows: &Rows, project: &str, source: Option<&str>, branch: Option<&str>, content_ref: Option<&str>, now: i64) -> Option<String> {
    let conn = rows.lock();
    let (job, at): (String, Option<i64>) = conn
        .query_row(
            "SELECT job_id, finished_at FROM jobs WHERE project_id=? AND source_id IS ? AND branch IS ? AND content_ref IS ? AND type='reindex' AND status='interrupted' AND error_message=? ORDER BY finished_at DESC LIMIT 1",
            params![project, source, branch, content_ref, GAVE_UP],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    let at = at.filter(|at| now - at < QUARANTINE_MS)?;
    let done = conn.query_row("SELECT 1 FROM jobs WHERE project_id=? AND source_id IS ? AND branch IS ? AND type='reindex' AND status='done' AND finished_at >= ? LIMIT 1", params![project, source, branch, at], |_| Ok(())).optional().ok()?;
    done.is_none().then_some(job)
}

/// Keeps the last 1000 finished jobs, and every one from the last seven days.
pub fn prune(rows: &Rows) -> Result<()> {
    const ENDED: &str = "status IN ('done','failed','cancelled','interrupted')";
    let week_ago = now_ms() - 7 * 24 * 60 * 60 * 1000;
    rows.lock().execute(&format!("DELETE FROM jobs WHERE {ENDED} AND finished_at < ? AND job_id NOT IN (SELECT job_id FROM jobs WHERE {ENDED} ORDER BY queued_at DESC LIMIT 1000)"), [week_ago])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch(Rows, std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    fn scratch() -> Scratch {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("scrybe-requeue-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(Rows::at(&dir.join("branch-tags.db")).unwrap(), dir)
    }

    fn put(s: &Scratch, id: &str, project: &str, source: Option<&str>, mode: &str, status: &str, queued: i64, started: Option<i64>, attempt: Option<i64>) {
        s.0.lock()
            .execute("INSERT INTO jobs (job_id, project_id, source_id, mode, status, queued_at, started_at, requeue_attempt, origin) VALUES (?,?,?,?,?,?,?,?,'daemon')", params![id, project, source, mode, status, queued, started, attempt])
            .unwrap();
    }

    fn live() -> Vec<Project> {
        let source = |id: &str| Source { source_id: id.into(), source_config: json!({ "type": "ticket" }), table_name: None, last_indexed: None, pinned_branches: None };
        vec![Project { id: "live".into(), description: None, sources: vec![source("a"), source("b")] }]
    }

    fn again(source: Option<&str>, full: bool, attempt: i64) -> Again {
        Again { project: "live".into(), source: source.map(String::from), branch: None, content_ref: None, full, attempt }
    }

    fn row(s: &Scratch, id: &str) -> (String, Option<String>) {
        s.0.lock().query_row("SELECT status, error_message FROM jobs WHERE job_id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    #[test]
    fn jobs_an_earlier_server_left_are_closed_and_later_ones_kept() {
        let s = scratch();
        for (id, project, status, queued) in [("live-run", "live", "running", 90), ("live-q", "live", "queued", 80), ("gone-run", "gone", "paused", 70), ("gone-q", "gone", "deferred_memory", 60), ("all-run", "*", "running", 50), ("live-new", "live", "running", 110), ("gone-new", "gone", "queued", 120)] {
            put(&s, id, project, None, "incremental", status, queued, None, None);
        }
        let done = reconcile(&s.0, 100, Some(&live())).unwrap();
        assert_eq!(done, Reconciled { interrupted: 3, cancelled: 2, sample: ["all-run", "gone-q", "gone-run", "live-q", "live-run"].map(String::from).to_vec(), again: vec![again(None, false, 1)], gave_up: 0 });
        assert_eq!(row(&s, "all-run"), ("interrupted".into(), Some(RESTART.into())));
        assert_eq!(row(&s, "gone-q"), ("cancelled".into(), Some("project no longer exists (zombie cleanup)".into())));
        assert_eq!((row(&s, "live-new").0.as_str(), row(&s, "gone-new").0.as_str()), ("running", "queued"));
        assert_eq!(reconcile(&s.0, 100, Some(&live())).unwrap(), Reconciled::default());
    }

    #[test]
    fn an_unreadable_project_list_cancels_nothing_and_an_empty_one_cancels_all() {
        let s = scratch();
        put(&s, "a", "live", None, "incremental", "running", 1, None, None);
        let r = reconcile(&s.0, 100, None).unwrap();
        assert_eq!((r.interrupted, r.again.len()), (1, 0));
        put(&s, "b", "live", None, "incremental", "queued", 1, None, None);
        assert_eq!(reconcile(&s.0, 100, Some(&[])).unwrap().cancelled, 1);
    }

    #[test]
    fn work_that_keeps_dying_is_given_up_on_and_memory_does_not_count() {
        let s = scratch();
        put(&s, "twice", "live", Some("a"), "incremental", "running", 1, None, Some(2));
        put(&s, "sibling", "live", Some("a"), "incremental", "queued", 2, None, None);
        put(&s, "memory", "live", Some("b"), "incremental", "deferred_memory", 3, None, Some(2));
        put(&s, "no-source", "live", Some("gone"), "incremental", "queued", 4, None, None);
        let r = reconcile(&s.0, 100, Some(&live())).unwrap();
        assert_eq!((r.again, r.gave_up, r.interrupted), (vec![again(Some("b"), false, 2)], 2, 4));
        assert_eq!(row(&s, "sibling").1.as_deref(), Some(GAVE_UP));
        assert_eq!(row(&s, "memory").1.as_deref(), Some(DEFERRED));
        let held = |source, now| quarantined_by(&s.0, "live", Some(source), None, None, now);
        let now = now_ms();
        assert!(held("a", now).is_some());
        assert_eq!((held("b", now), held("a", now + QUARANTINE_MS)), (None, None));
        assert_eq!(quarantined_by(&s.0, "live", Some("a"), Some("x"), None, now), None);
        s.0.lock().execute("INSERT INTO jobs (job_id, project_id, source_id, mode, status, queued_at, finished_at, origin) VALUES ('ok','live','a','full','done',1,?,'daemon')", [now + 1]).unwrap();
        assert_eq!(held("a", now + 2), None, "a run that finished lifts it");
    }

    #[test]
    fn a_dead_full_run_is_resumed_where_it_had_got_to() {
        let state = |s: &Scratch, source: &str, began: Option<i64>, wiped: Option<i64>, indexed: Option<i64>| {
            s.0.lock().execute("INSERT OR REPLACE INTO branch_state VALUES ('live',?,'*','',?,?,?)", params![source, indexed, began, wiped]).unwrap();
        };
        let run = |s: &Scratch| {
            put(s, "x", "live", Some("a"), "full", "running", 1, Some(50), None);
            let r = reconcile(&s.0, 100, Some(&live())).unwrap().again;
            s.0.lock().execute("DELETE FROM jobs", []).unwrap();
            r
        };
        let s = scratch();
        assert_eq!(run(&s), [again(Some("a"), true, 1)]);
        state(&s, "a", Some(50), None, None);
        assert_eq!(run(&s), [again(Some("a"), true, 1)], "nothing was wiped yet");
        state(&s, "a", Some(50), Some(60), None);
        assert_eq!(run(&s), [again(Some("a"), false, 1)]);
        state(&s, "a", Some(50), Some(40), None);
        assert_eq!(run(&s), [again(Some("a"), true, 1)], "a wipe from an earlier run");
        state(&s, "a", None, None, Some(70));
        assert_eq!(run(&s), [], "it had finished");
        put(&s, "y", "live", Some("a"), "incremental", "queued", 2, None, None);
        assert_eq!(run(&s), [again(Some("a"), false, 1)], "and something was asked for after it");
        put(&s, "never", "live", None, "full", "queued", 1, None, None);
        assert_eq!(reconcile(&s.0, 100, Some(&live())).unwrap().again, []);
    }

    #[test]
    fn old_finished_jobs_go_past_the_last_thousand() {
        let s = scratch();
        for i in 0..1003 {
            s.0.lock().execute("INSERT INTO jobs (job_id, project_id, mode, status, queued_at, finished_at, origin) VALUES (?,'p','full','done',?,?,'daemon')", params![format!("j{i}"), i, if i == 1 { now_ms() } else { i }]).unwrap();
        }
        put(&s, "open", "p", None, "full", "queued", -1, None, None);
        prune(&s.0).unwrap();
        let left: i64 = s.0.lock().query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 1000 + 1 + 1, "the newest thousand, a recent one and the open one");
    }
}
