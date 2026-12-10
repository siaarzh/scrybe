//! How much of each source and branch is indexed. Mirrors `src/coverage.ts`: the `coverage` part of `status`,
//! its folder tree, and the note a search carries when what it searched is incomplete.
use crate::branches::{self, resolve_branch_for_path, tag_path};
use crate::collate::locale_compare;
use crate::config::data_dir;
use crate::jobs::now_ms;
use crate::registry::{self, Source};
use crate::{git, scan};
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Paused,
    Building,
    Interrupted,
    NotIndexed,
    Stale,
    Complete,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Paused => "paused",
            State::Building => "building",
            State::Interrupted => "interrupted",
            State::NotIndexed => "not_indexed",
            State::Stale => "stale",
            State::Complete => "complete",
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Job {
    id: String,
    status: String,
    pause_reason: Option<String>,
    files_total: Option<i64>,
    files_done: Option<i64>,
}

#[derive(Clone, Debug, Default)]
struct BranchState {
    sha: String,
    indexed_at: Option<i64>,
    full_started_at: Option<i64>,
}

#[derive(Clone, Debug)]
struct Input {
    project: String,
    source: String,
    branch: String,
    code: bool,
    job: Option<Job>,
    state: Option<BranchState>,
    tagged_files: i64,
    head_sha: Option<String>,
    last_done_at: Option<i64>,
    now: i64,
    ticket_interval: f64,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub project: String,
    pub source: String,
    pub branch: String,
    code: bool,
    pub state: State,
    pub queued: bool,
    indexed_sha: Option<String>,
    head_sha: Option<String>,
    last_indexed_at: Option<i64>,
    age_ms: Option<i64>,
    job_id: Option<String>,
    pub percent: Option<i64>,
    pub pause_reason: Option<String>,
}

impl Entry {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        let mut put = |k: &str, v: Value| m.insert(k.into(), v);
        put("project_id", json!(self.project));
        put("source_id", json!(self.source));
        put("branch", json!(self.branch));
        put("kind", json!(if self.code { "code" } else { "ticket" }));
        put("state", json!(self.state.as_str()));
        if self.queued {
            put("queued", json!(true));
        }
        if self.code {
            put("indexed_sha", json!(self.indexed_sha));
            put("head_sha", json!(self.head_sha));
            put("last_indexed_at", json!(self.last_indexed_at));
        }
        if let Some(age) = self.age_ms {
            put("age_ms", json!(age));
        }
        if let Some(id) = &self.job_id {
            put("job_id", json!(id));
        }
        if let Some(p) = self.percent {
            put("percent", json!(p));
        }
        if let Some(r) = &self.pause_reason {
            put("pause_reason", json!(r));
        }
        Value::Object(m)
    }

    /// What is missing about it, for the note a search carries.
    fn describe(&self) -> String {
        let name = if self.code { format!("{}/{}@{}", self.project, self.source, self.branch) } else { format!("{}/{}", self.project, self.source) };
        let percent = self.percent.map(|p| format!("{p}%"));
        let age = self.age_ms.map(format_age);
        let bracketed = |s: Option<String>| s.map_or(String::new(), |s| format!(" ({s})"));
        match self.state {
            State::Building => format!("{name} is building{}", bracketed(percent)),
            State::Paused => {
                let reason = self.pause_reason.as_deref().map(|r| match r {
                    "cpu" => "machine busy".to_string(),
                    "memory" => "low memory".to_string(),
                    "heat" => "machine hot".to_string(),
                    other => other.to_string(),
                });
                format!("{name} is paused{}{}", bracketed(reason), percent.map_or(String::new(), |p| format!(" at {p}")))
            }
            State::Interrupted => format!("{name} was interrupted mid-rebuild"),
            State::Stale if self.code => format!("{name} is behind its branch{}", bracketed(age.map(|a| format!("indexed {a} ago")))),
            State::Stale => format!("{name} is stale{}", bracketed(age.map(|a| format!("last fetch {a} ago")))),
            State::NotIndexed => format!("{name} is not indexed, so these results are empty for it"),
            State::Complete => String::new(),
        }
    }
}

/// `Math.round`.
fn round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

fn format_age(ms: i64) -> String {
    let minutes = round(ms as f64 / 60_000.0).max(1);
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let hours = round(minutes as f64 / 60.0);
    if hours < 24 { format!("{hours} h") } else { format!("{} d", round(hours as f64 / 24.0)) }
}

/// `deriveCoverageState`.
fn derive(input: Input) -> Entry {
    let state = input.state.unwrap_or_default();
    let indexed_sha = Some(state.sha).filter(|s| !s.is_empty());
    let last_indexed_at = if input.code { state.indexed_at } else { input.last_done_at };
    let status = input.job.as_ref().map(|j| j.status.as_str()).unwrap_or("");
    let mut entry = Entry {
        project: input.project,
        source: input.source,
        branch: input.branch,
        code: input.code,
        state: State::Complete,
        queued: status == "queued",
        indexed_sha,
        head_sha: input.head_sha,
        last_indexed_at,
        age_ms: last_indexed_at.map(|at| input.now - at),
        job_id: None,
        percent: None,
        pause_reason: None,
    };
    if let Some(job) = input.job.as_ref().filter(|j| j.status == "paused" || j.status == "running") {
        let paused = job.status == "paused";
        entry.state = if paused { State::Paused } else { State::Building };
        entry.job_id = Some(job.id.clone());
        entry.percent = job.files_total.filter(|t| *t > 0).map(|t| round(100.0 * job.files_done.unwrap_or(0) as f64 / t as f64));
        entry.pause_reason = job.pause_reason.clone().filter(|r| paused && !r.is_empty());
    } else if state.full_started_at.is_some() {
        entry.state = State::Interrupted;
    } else if input.tagged_files == 0 && if input.code { entry.indexed_sha.is_none() } else { input.last_done_at.is_none() } {
        entry.state = State::NotIndexed;
    } else if input.code {
        if entry.indexed_sha.is_some() && entry.head_sha.is_some() && entry.indexed_sha != entry.head_sha {
            entry.state = State::Stale;
        }
    } else if input.last_done_at.is_none_or(|at| (input.now - at) as f64 > 3.0 * input.ticket_interval) {
        entry.state = State::Stale;
    }
    entry
}

const GIT_CACHE_TTL: Duration = Duration::from_secs(5);

/// Git answers per folder and ref, reused for a few seconds so a burst of searches doesn't start git each time.
fn cached_git(what: &str, root: &str, git_ref: &str, read: impl FnOnce() -> Option<String>) -> Option<String> {
    type Cache = HashMap<(String, String, String), (Option<String>, Instant)>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = || CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let key = (what.to_string(), root.to_string(), git_ref.to_string());
    if let Some((value, _)) = cache().get(&key).filter(|(_, at)| at.elapsed() < GIT_CACHE_TTL) {
        return value.clone();
    }
    let value = read();
    let mut all = cache();
    all.retain(|_, (_, at)| at.elapsed() < GIT_CACHE_TTL);
    all.insert(key, (value.clone(), Instant::now()));
    value
}

fn head_branch(root: &str) -> String {
    cached_git("head", root, "", || Some(resolve_branch_for_path(Path::new(root)))).unwrap_or_else(|| "*".into())
}

fn verify_ref(root: &str, git_ref: &str) -> Option<String> {
    git::trimmed(Path::new(root), &["rev-parse", "--verify", git_ref])
}

/// The database, opened for writing so one from an older version gets the columns read here.
fn db() -> Result<std::sync::MutexGuard<'static, Connection>> {
    static DB: OnceLock<Mutex<Connection>> = OnceLock::new();
    if DB.get().is_none() {
        std::fs::create_dir_all(data_dir())?;
        let conn = branches::open_rw(&data_dir().join("branch-tags.db"))?;
        let _ = DB.set(Mutex::new(conn));
    }
    Ok(DB.get().context("the database is open")?.lock().unwrap_or_else(|e| e.into_inner()))
}

/// A source's folder, the branch checked out in it and its pinned branches.
struct Place<'a> {
    source: &'a Source,
    code: bool,
    root: &'a str,
    head: String,
    pinned: HashSet<&'a str>,
}

impl<'a> Place<'a> {
    /// `None` for a source that is neither code nor tickets.
    fn of(source: &'a Source) -> Option<Self> {
        let code = match source.kind() {
            "code" => true,
            "ticket" => false,
            _ => return None,
        };
        let root = if code { source.root_path().unwrap_or("") } else { "" };
        let head = if code { head_branch(root) } else { "*".into() };
        Some(Place { source, code, root, head, pinned: source.pinned_branches.iter().flatten().map(String::as_str).collect() })
    }

    fn head_sha(&self, branch: &str) -> Option<String> {
        let git_ref = if self.pinned.contains(branch) {
            format!("origin/{branch}")
        } else if branch == self.head {
            "HEAD".into()
        } else {
            branch.to_string()
        };
        cached_git("sha", self.root, &git_ref, || verify_ref(self.root, &git_ref))
    }

    fn entry(&self, project: &str, branch: &str, now: i64) -> Result<Entry> {
        let head_sha = if self.code { self.head_sha(branch) } else { None };
        let source = self.source.source_id.as_str();
        let conn = db()?;
        let state = conn
            .query_row("SELECT last_indexed_sha, last_indexed_at, full_started_at FROM branch_state WHERE project_id=? AND source_id=? AND branch=?", [project, source, branch], |r| {
                Ok(BranchState { sha: r.get(0)?, indexed_at: r.get(1)?, full_started_at: r.get(2)? })
            })
            .optional()?;
        let tagged_files = conn.query_row("SELECT COUNT(DISTINCT file_path) FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?", [project, source, branch], |r| r.get(0))?;
        // A job with no branch indexes the one checked out, whether it names the source or covers the whole project.
        let job = conn
            .query_row(
                "SELECT job_id, status, pause_reason, files_total, files_done FROM jobs WHERE project_id=? AND type='reindex' AND (source_id IS NULL OR source_id=?) AND (branch=? OR (branch IS NULL AND ?=1)) ORDER BY status IN ('running','paused') DESC, queued_at DESC, rowid DESC LIMIT 1",
                params![project, source, branch, i64::from(branch == self.head)],
                |r| Ok(Job { id: r.get(0)?, status: r.get(1)?, pause_reason: r.get(2)?, files_total: r.get(3)?, files_done: r.get(4)? }),
            )
            .optional()?;
        let last_done_at = if self.code {
            None
        } else {
            conn.query_row("SELECT MAX(finished_at) FROM jobs WHERE project_id=? AND type='reindex' AND status='done' AND (source_id=? OR source_id IS NULL) AND (branch='*' OR branch IS NULL)", [project, source], |r| r.get(0))?
        };
        drop(conn);
        Ok(derive(Input {
            project: project.into(),
            source: source.into(),
            branch: branch.into(),
            code: self.code,
            job,
            state,
            tagged_files,
            head_sha,
            last_done_at,
            now,
            ticket_interval: crate::jsstr::env_pos_int("SCRYBE_DAEMON_TICKET_IDLE_MS").unwrap_or(3_600_000.0),
        }))
    }
}

fn names(sql: &str, project: &str, source: &str) -> Result<Vec<String>> {
    let conn = db()?;
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([project, source], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `listFullBuildIncomplete`: branches whose last full run started and hasn't finished well since.
pub fn full_build_incomplete(project: &str, source: &str) -> Result<Vec<String>> {
    names("SELECT branch FROM branch_state WHERE project_id=? AND source_id=? AND full_started_at IS NOT NULL ORDER BY branch", project, source)
}

/// `getCoverage`: every source and branch, or one project's.
pub fn all(project: Option<&str>) -> Result<Vec<Entry>> {
    let now = now_ms();
    let mut out = vec![];
    for p in registry::list_projects() {
        if project.is_some_and(|id| !id.is_empty() && id != p.id) {
            continue;
        }
        for source in &p.sources {
            let Some(place) = Place::of(source) else { continue };
            let mut branches = vec![place.head.clone()];
            if place.code {
                branches.extend(place.pinned.iter().map(|b| b.to_string()));
                branches.extend(names("SELECT DISTINCT branch FROM branch_tags WHERE project_id=? AND source_id=?", &p.id, &source.source_id)?);
                branches.extend(full_build_incomplete(&p.id, &source.source_id)?);
                branches.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                branches.dedup();
            }
            for branch in &branches {
                out.push(place.entry(&p.id, branch, now)?);
            }
        }
    }
    Ok(out)
}

pub fn all_json(project: Option<&str>) -> Result<Value> {
    Ok(Value::Array(all(project)?.iter().map(Entry::to_json).collect()))
}

/// `getSearchCoverage`: the sources and the one branch of each that a search read.
fn searched(project_id: &str, kind: &str, only: Option<&str>, branch: Option<&str>) -> Result<Vec<Entry>> {
    let Some(project) = registry::get_project(project_id) else { return Ok(vec![]) };
    let now = now_ms();
    let mut out = vec![];
    for source in project.sources.iter().filter(|s| s.kind() == kind && only.is_none_or(|o| o == s.source_id)) {
        let Some(place) = Place::of(source) else { continue };
        let read = match branch.filter(|_| place.code) {
            Some(b) => branches::resolve_for_search(project_id, &source.source_id, b)?.map_or_else(|| b.to_string(), |(form, _)| form),
            None => place.head.clone(),
        };
        if !(place.code && read == "*") {
            out.push(place.entry(project_id, &read, now)?);
        }
    }
    Ok(out)
}

fn build_note(entries: &[Entry]) -> Option<String> {
    let parts: Vec<String> = entries.iter().filter(|e| e.state != State::Complete).map(Entry::describe).collect();
    if parts.is_empty() {
        return None;
    }
    let mut shown = parts.iter().take(4).cloned().collect::<Vec<_>>();
    if parts.len() > 4 {
        shown.push(format!("and {} more", parts.len() - 4));
    }
    Some(format!("Index note: {}; results may be missing or out of date.", shown.join("; ")))
}

/// What a search's caller should know about the index it read. Never fails the search.
pub async fn note(project: &str, kind: &'static str, only: Option<&str>, branch: Option<&str>) -> Option<String> {
    let (project, only, branch) = (project.to_string(), only.map(String::from), branch.map(String::from));
    let read = tokio::task::spawn_blocking(move || searched(&project, kind, only.as_deref(), branch.as_deref())).await;
    match read.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(entries) => build_note(&entries),
        Err(e) => {
            eprintln!("[scrybe] index note unavailable: {e:#}");
            None
        }
    }
}

pub struct Folder {
    pub path: String,
    pub indexed: usize,
    pub total: usize,
}

pub struct Tree {
    pub folders: Vec<Folder>,
    pub missing: Vec<String>,
    pub truncated: bool,
}

const MAX_MISSING: usize = 50;

impl Tree {
    pub fn to_json(&self) -> Value {
        let folders: Vec<Value> = self.folders.iter().map(|f| json!({ "path": f.path, "indexed": f.indexed, "total": f.total })).collect();
        let mut out = json!({ "folders": folders, "missing": self.missing });
        if self.truncated {
            out["missing_truncated"] = json!(true);
        }
        out
    }
}

fn build_tree(mut paths: Vec<String>, is_indexed: impl Fn(&str) -> bool, depth: usize) -> Tree {
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut folders: Vec<Folder> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut missing = vec![];
    for path in paths {
        let indexed = is_indexed(&path);
        for (end, _) in path.match_indices('/').take(depth) {
            let i = *at.entry(path[..end].to_string()).or_insert_with(|| {
                folders.push(Folder { path: path[..end].to_string(), indexed: 0, total: 0 });
                folders.len() - 1
            });
            folders[i].total += 1;
            folders[i].indexed += usize::from(indexed);
        }
        if !indexed {
            missing.push(path);
        }
    }
    folders.sort_by(|a, b| locale_compare(&a.path, &b.path));
    let truncated = missing.len() > MAX_MISSING;
    missing.truncate(MAX_MISSING);
    Tree { folders, missing, truncated }
}

/// `getCoverageTree`. `depth` is whatever number the caller gave.
pub fn tree(project: &str, source_id: &str, branch: Option<&str>, depth: Option<f64>) -> Result<Tree> {
    let found = registry::list_projects().into_iter().find(|p| p.id == project).and_then(|p| p.sources.into_iter().find(|s| s.source_id == source_id));
    let Some(source) = found else { bail!("Source '{project}/{source_id}' not found") };
    if source.kind() != "code" {
        bail!("The coverage tree view is for code sources only");
    }
    let depth = depth.unwrap_or(2.0);
    if depth.fract() != 0.0 || !(1.0..=4.0).contains(&depth) {
        bail!("Tree depth must be an integer from 1 to 4");
    }
    let root = source.root_path().unwrap_or("");
    let head = resolve_branch_for_path(Path::new(root));
    let branch = branch.unwrap_or(&head);
    let tagged: HashSet<String> = {
        let conn = db()?;
        let mut stmt = conn.prepare("SELECT DISTINCT file_path FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?")?;
        let rows = stmt.query_map([project, source_id, branch], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let paths: Vec<String> = if branch == head {
        scan::walk_repo_files(Path::new(root), Some(project), Some(source_id)).into_iter().map(|(rel, _)| rel).collect()
    } else {
        let pinned = source.pinned_branches.iter().flatten().any(|b| b == branch);
        let git_ref = if pinned { format!("origin/{branch}") } else { branch.to_string() };
        if verify_ref(root, &git_ref).is_none_or(|sha| sha.is_empty()) {
            bail!("Branch '{branch}' cannot be resolved");
        }
        scan::scan_ref(Path::new(root), &git_ref, Some(project), Some(source_id)).into_iter().map(|(rel, _)| rel).collect()
    };
    Ok(build_tree(paths, |p| tagged.contains(&tag_path(p)), depth as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(code: bool) -> Input {
        Input { project: "p".into(), source: "s".into(), branch: if code { "main".into() } else { "*".into() }, code, job: None, state: None, tagged_files: 0, head_sha: None, last_done_at: None, now: 10_000_000, ticket_interval: 1000.0 }
    }
    fn job(status: &str) -> Option<Job> {
        Some(Job { id: "j".into(), status: status.into(), files_total: Some(8), files_done: Some(1), pause_reason: Some("heat".into()) })
    }
    fn indexed(sha: &str) -> Option<BranchState> {
        Some(BranchState { sha: sha.into(), indexed_at: Some(10_000_000 - 7_200_000), full_started_at: None })
    }

    #[test]
    fn code_states_in_order_of_weight() {
        assert_eq!(derive(input(true)).state, State::NotIndexed);
        let same = Input { state: indexed("a"), head_sha: Some("a".into()), ..input(true) };
        assert_eq!(derive(same.clone()).state, State::Complete);
        let behind = Input { head_sha: Some("b".into()), ..same.clone() };
        assert_eq!(derive(behind.clone()).state, State::Stale);
        let unfinished = Input { state: Some(BranchState { full_started_at: Some(1), ..Default::default() }), ..behind.clone() };
        assert_eq!(derive(unfinished.clone()).state, State::Interrupted);
        assert_eq!(derive(Input { job: job("running"), ..unfinished.clone() }).state, State::Building);
        assert_eq!(derive(Input { job: job("paused"), ..unfinished }).state, State::Paused);
        let waiting = derive(Input { job: job("queued"), ..behind });
        assert_eq!((waiting.state, waiting.queued, waiting.percent), (State::Stale, true, None));
        // Tags with no recorded commit: an index from before commits were recorded.
        assert_eq!(derive(Input { tagged_files: 3, ..input(true) }).state, State::Complete);
    }

    #[test]
    fn tickets_go_by_the_last_good_run() {
        assert_eq!(derive(input(false)).state, State::NotIndexed);
        assert_eq!(derive(Input { last_done_at: Some(10_000_000 - 3000), ..input(false) }).state, State::Complete);
        assert_eq!(derive(Input { last_done_at: Some(10_000_000 - 3001), ..input(false) }).state, State::Stale);
        assert_eq!(derive(Input { tagged_files: 1, ..input(false) }).state, State::Stale);
    }

    #[test]
    fn an_entry_lists_its_fields_in_the_order_clients_see() {
        let e = derive(Input { job: job("paused"), state: indexed("a"), ..input(true) });
        assert_eq!(e.to_json().to_string(), r#"{"project_id":"p","source_id":"s","branch":"main","kind":"code","state":"paused","indexed_sha":"a","head_sha":null,"last_indexed_at":2800000,"age_ms":7200000,"job_id":"j","percent":13,"pause_reason":"heat"}"#);
        assert_eq!(derive(input(false)).to_json().to_string(), r#"{"project_id":"p","source_id":"s","branch":"*","kind":"ticket","state":"not_indexed"}"#);
    }

    #[test]
    fn the_note_names_four_and_counts_the_rest() {
        let complete = derive(Input { tagged_files: 1, ..input(true) });
        assert_eq!(build_note(&[complete.clone()]), None);
        let paused = derive(Input { job: job("paused"), ..input(true) });
        let building = derive(Input { job: job("running"), ..input(true) });
        let behind = derive(Input { state: indexed("a"), head_sha: Some("b".into()), ..input(true) });
        let tickets = derive(Input { last_done_at: Some(10_000_000 - 90_000), ..input(false) });
        assert_eq!(
            build_note(&[complete, paused, building, behind, tickets, derive(input(true)), derive(input(false))]).unwrap(),
            "Index note: p/s@main is paused (machine hot) at 13%; p/s@main is building (13%); p/s@main is behind its branch (indexed 2 h ago); p/s is stale (last fetch 2 min ago); and 2 more; results may be missing or out of date."
        );
        assert_eq!(build_note(&[derive(input(false))]).unwrap(), "Index note: p/s is not indexed, so these results are empty for it; results may be missing or out of date.");
    }

    #[test]
    fn ages_round_like_today() {
        for (ms, want) in [(0, "1 min"), (59 * 60_000, "59 min"), (90 * 60_000, "2 h"), (23 * 3_600_000, "23 h"), (36 * 3_600_000, "2 d")] {
            assert_eq!(format_age(ms), want);
        }
    }

    #[test]
    fn the_tree_counts_folders_to_its_depth_and_lists_fifty_missing() {
        let paths = ["b/x.ts", "a/b/c/d.ts", "a/b/e.ts", "top.ts"].map(String::from).to_vec();
        let t = build_tree(paths, |p| p != "a/b/e.ts", 2);
        assert_eq!(t.to_json().to_string(), r#"{"folders":[{"path":"a","indexed":1,"total":2},{"path":"a/b","indexed":1,"total":2},{"path":"b","indexed":1,"total":1}],"missing":["a/b/e.ts"]}"#);
        let many = build_tree((0..51).map(|i| format!("{i}.ts")).collect(), |_| false, 1);
        assert_eq!((many.missing.len(), many.truncated, many.folders.len()), (50, true, 0));
    }
}
