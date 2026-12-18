//! Read-only view of `branch-tags.db`. Mirrors the read side of `src/branch-state.ts`.
use crate::collate::locale_compare;
use crate::chunk::Chunk;
use crate::config::data_dir;
use crate::registry::Source;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

static DB: OnceLock<Mutex<Connection>> = OnceLock::new();

fn db() -> Result<&'static Mutex<Connection>> {
    if let Some(c) = DB.get() {
        return Ok(c);
    }
    let path = data_dir().join("branch-tags.db");
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(DB.get_or_init(|| Mutex::new(conn)))
}

pub fn resolve_branch_for_path(repo: &Path) -> String {
    let git = repo.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&git) else { return "*".into() };
    let head_path = if meta.is_dir() {
        git.join("HEAD")
    } else if meta.is_file() {
        let Ok(ptr) = std::fs::read_to_string(&git) else { return "*".into() };
        let Some(dir) = ptr.trim().strip_prefix("gitdir:") else { return "*".into() };
        repo.join(dir.trim()).join("HEAD")
    } else {
        return "*".into();
    };
    let Ok(head) = std::fs::read_to_string(head_path) else { return "*".into() };
    let head = head.trim();
    match head.strip_prefix("ref: ") {
        Some(r) => r.strip_prefix("refs/heads/").unwrap_or(r).to_string(),
        None => head.chars().take(12).collect(),
    }
}

pub fn resolve_branch(source: &Source) -> String {
    match (source.kind(), source.root_path()) {
        ("code", Some(root)) => resolve_branch_for_path(Path::new(root)),
        _ => "*".into(),
    }
}

pub fn chunk_ids_for_branch(project: &str, source: &str, branch: &str) -> Result<Vec<String>> {
    let conn = db()?.lock().unwrap();
    let mut stmt = conn.prepare_cached("SELECT DISTINCT chunk_id FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?")?;
    let rows = stmt.query_map([project, source, branch], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Returns the branch form stored in `branch_tags` plus its chunk ids, or None.
pub fn resolve_for_search(project: &str, source: &str, supplied: &str) -> Result<Option<(String, Vec<String>)>> {
    let ids = chunk_ids_for_branch(project, source, supplied)?;
    if !ids.is_empty() {
        return Ok(Some((supplied.to_string(), ids)));
    }
    let flipped = match supplied.strip_prefix("origin/") {
        Some(s) => s.to_string(),
        None => format!("origin/{supplied}"),
    };
    let ids = chunk_ids_for_branch(project, source, &flipped)?;
    Ok(if ids.is_empty() { None } else { Some((flipped, ids)) })
}

pub fn branches_for_chunks(project: &str, source: &str, chunk_ids: &[String]) -> Result<HashMap<String, Vec<String>>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    if chunk_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = vec!["?"; chunk_ids.len()].join(", ");
    let sql = format!("SELECT chunk_id, branch FROM branch_tags WHERE project_id=? AND source_id=? AND chunk_id IN ({placeholders})");
    let conn = db()?.lock().unwrap();
    let mut stmt = conn.prepare(&sql)?;
    let mut params: Vec<&str> = vec![project, source];
    params.extend(chunk_ids.iter().map(String::as_str));
    let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (cid, branch) = row?;
        map.entry(cid).or_default().push(branch);
    }
    for branches in map.values_mut() {
        branches.sort_by(|a, b| {
            let pa = !(a == "master" || a == "main");
            let pb = !(b == "master" || b == "main");
            pa.cmp(&pb).then_with(|| locale_compare(a, b))
        });
    }
    Ok(map)
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS branch_tags (
      project_id  TEXT NOT NULL,
      source_id   TEXT NOT NULL,
      branch      TEXT NOT NULL,
      file_path   TEXT NOT NULL,
      chunk_id    TEXT NOT NULL,
      start_line  INTEGER NOT NULL,
      end_line    INTEGER NOT NULL,
      PRIMARY KEY (project_id, source_id, branch, file_path, chunk_id)
    );
    CREATE INDEX IF NOT EXISTS idx_branch_tags_chunk ON branch_tags(chunk_id);
    CREATE INDEX IF NOT EXISTS idx_branch_tags_lookup ON branch_tags(project_id, source_id, branch);
    CREATE INDEX IF NOT EXISTS idx_branch_tags_file ON branch_tags(project_id, source_id, branch, file_path);
    CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS jobs (
      job_id        TEXT PRIMARY KEY,
      project_id    TEXT NOT NULL,
      source_id     TEXT,
      branch        TEXT,
      mode          TEXT NOT NULL,
      status        TEXT NOT NULL,
      phase         TEXT,
      queued_at     INTEGER NOT NULL,
      started_at    INTEGER,
      finished_at   INTEGER,
      error_message TEXT,
      origin        TEXT NOT NULL,
      type          TEXT NOT NULL DEFAULT 'reindex',
      result        TEXT,
      content_ref   TEXT,
      pause_reason  TEXT,
      paused_at     INTEGER,
      files_total   INTEGER,
      files_done    INTEGER,
      chunks_embedded INTEGER,
      requeue_attempt INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_jobs_project_status ON jobs(project_id, status);
    CREATE INDEX IF NOT EXISTS idx_jobs_queued_at ON jobs(queued_at);
    CREATE INDEX IF NOT EXISTS idx_jobs_type_project ON jobs(type, project_id);
    CREATE TABLE IF NOT EXISTS branch_state (
      project_id        TEXT NOT NULL,
      source_id         TEXT NOT NULL,
      branch            TEXT NOT NULL,
      last_indexed_sha  TEXT NOT NULL,
      last_indexed_at   INTEGER,
      full_started_at   INTEGER,
      full_wiped_at     INTEGER,
      PRIMARY KEY (project_id, source_id, branch)
    );
    CREATE INDEX IF NOT EXISTS idx_branch_state_lookup ON branch_state(project_id, source_id);
    INSERT OR IGNORE INTO schema_meta(key,value) VALUES('version','1');
";

/// Read-only check, so opening an existing database never waits on another process's write lock.
fn schema_is_complete(conn: &Connection) -> bool {
    let objects: Vec<&str> = SCHEMA.split("IF NOT EXISTS ").skip(1).filter_map(|rest| rest.split([' ', '(']).next()).collect();
    let marks = vec!["?"; objects.len()].join(",");
    let found = conn.query_row(&format!("SELECT count(*) FROM sqlite_master WHERE name IN ({marks})"), rusqlite::params_from_iter(&objects), |r| r.get::<_, i64>(0));
    found.is_ok_and(|n| n == objects.len() as i64) && conn.query_row("SELECT 1 FROM schema_meta WHERE key='version'", [], |_| Ok(())).is_ok()
}

const JOB_COLUMNS: &[(&str, &str)] = &[
    ("content_ref", "TEXT"),
    ("pause_reason", "TEXT"),
    ("paused_at", "INTEGER"),
    ("files_total", "INTEGER"),
    ("files_done", "INTEGER"),
    ("chunks_embedded", "INTEGER"),
    ("requeue_attempt", "INTEGER"),
];
const BRANCH_STATE_COLUMNS: &[(&str, &str)] = &[("full_started_at", "INTEGER"), ("full_wiped_at", "INTEGER")];

/// Adds the columns an older database lacks. Reads first, so one that is up to date never takes the write lock.
fn ensure_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    let have = || -> Result<Vec<String>> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |r| r.get(1))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let before = have()?;
    for (name, kind) in columns.iter().filter(|(n, _)| !before.iter().any(|b| b == n)) {
        if let Err(e) = conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {kind}")) {
            // Another process may have added it since the check.
            if !have()?.iter().any(|b| b == name) {
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// `branch-tags.db` open for writing, its schema created if it isn't there yet.
pub fn open_rw(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.busy_timeout(Duration::from_secs(5))?;
    if !schema_is_complete(&conn) {
        conn.execute_batch(SCHEMA)?;
    }
    ensure_columns(&conn, "jobs", JOB_COLUMNS)?;
    ensure_columns(&conn, "branch_state", BRANCH_STATE_COLUMNS)?;
    Ok(conn)
}

/// `normalizePath`: how a tag spells a path.
pub(crate) fn tag_path(path: &str) -> String {
    let forward = path.replace('\\', "/");
    if cfg!(windows) { forward.to_lowercase() } else { forward }
}

/// A `branch_state` row: indexed commit and when, full run started, full run wiped.
pub struct SavedState(String, Option<i64>, Option<i64>, Option<i64>);

/// Read-write side, used only by the indexer. Same schema and statements as `src/branch-state.ts`.
pub struct Writer {
    conn: Connection,
    project: String,
    source: String,
    branch: String,
}

impl Writer {
    pub fn open(project: &str, source: &str, branch: &str) -> Result<Self> {
        let conn = open_rw(&data_dir().join("branch-tags.db"))?;
        Ok(Writer { conn, project: project.into(), source: source.into(), branch: branch.into() })
    }

    pub fn wipe_branch(&mut self) -> Result<()> {
        let params = [&self.project, &self.source, &self.branch];
        self.conn.execute("DELETE FROM branch_tags WHERE project_id=? AND source_id=? AND branch=?", params)?;
        // The row stays: it carries the full-run marker, which must outlive the wipe.
        self.conn.execute("UPDATE branch_state SET last_indexed_sha='', last_indexed_at=NULL WHERE project_id=? AND source_id=? AND branch=?", params)?;
        Ok(())
    }

    /// Marks a full run of this branch as started and blanks its indexed commit, so nothing takes the branch as up
    /// to date until a run finishes. Returns the row as it was.
    pub fn start_full(&mut self) -> Result<Option<SavedState>> {
        let params = [&self.project, &self.source, &self.branch];
        let was = self
            .conn
            .query_row("SELECT last_indexed_sha, last_indexed_at, full_started_at, full_wiped_at FROM branch_state WHERE project_id=? AND source_id=? AND branch=?", params, |r| Ok(SavedState(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        self.conn.execute(
            "INSERT INTO branch_state (project_id, source_id, branch, last_indexed_sha, last_indexed_at, full_started_at, full_wiped_at) VALUES (?, ?, ?, '', NULL, ?, NULL)
             ON CONFLICT(project_id, source_id, branch) DO UPDATE SET last_indexed_sha='', last_indexed_at=NULL, full_started_at=excluded.full_started_at, full_wiped_at=NULL",
            rusqlite::params![self.project, self.source, self.branch, crate::jobs::now_ms()],
        )?;
        Ok(was)
    }

    /// Takes `start_full` back, for a run that wrote nothing and turns to another branch.
    pub fn undo_start_full(&mut self, was: Option<SavedState>) -> Result<()> {
        self.conn.execute("DELETE FROM branch_state WHERE project_id=? AND source_id=? AND branch=?", [&self.project, &self.source, &self.branch])?;
        if let Some(SavedState(sha, at, started, wiped)) = was {
            self.conn.execute(
                "INSERT INTO branch_state (project_id, source_id, branch, last_indexed_sha, last_indexed_at, full_started_at, full_wiped_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![self.project, self.source, self.branch, sha, at, started, wiped],
            )?;
        }
        Ok(())
    }

    /// Records that the full run has cleared this branch's tags and hashes: an incremental run now resumes it.
    pub fn mark_wiped(&mut self) -> Result<()> {
        self.conn.execute("UPDATE branch_state SET full_wiped_at=? WHERE project_id=? AND source_id=? AND branch=? AND full_started_at IS NOT NULL", rusqlite::params![crate::jobs::now_ms(), self.project, self.source, self.branch])?;
        Ok(())
    }

    /// Clears the marker after any run of this branch that finished well.
    pub fn clear_full(&mut self) -> Result<()> {
        let params = [&self.project, &self.source, &self.branch];
        // A row that only carried the marker goes with it.
        self.conn.execute("DELETE FROM branch_state WHERE project_id=? AND source_id=? AND branch=? AND last_indexed_sha=''", params)?;
        self.conn.execute("UPDATE branch_state SET full_started_at=NULL, full_wiped_at=NULL WHERE project_id=? AND source_id=? AND branch=?", params)?;
        Ok(())
    }

    /// Chunk ids any other branch of the source tags.
    pub fn chunk_ids_on_other_branches(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT chunk_id FROM branch_tags WHERE project_id=? AND source_id=? AND branch<>?")?;
        let rows = stmt.query_map([&self.project, &self.source, &self.branch], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn remove_file(&mut self, path: &str) -> Result<()> {
        self.conn.execute("DELETE FROM branch_tags WHERE project_id=? AND source_id=? AND branch=? AND file_path=?", [&self.project, &self.source, &self.branch, &tag_path(path)])?;
        Ok(())
    }

    pub fn add_tags(&mut self, path: &str, chunks: &[Chunk]) -> Result<()> {
        let path = tag_path(path);
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("INSERT OR IGNORE INTO branch_tags (project_id, source_id, branch, file_path, chunk_id, start_line, end_line) VALUES (?, ?, ?, ?, ?, ?, ?)")?;
            for c in chunks {
                stmt.execute(rusqlite::params![self.project, self.source, self.branch, path, c.chunk_id, c.start_line, c.end_line])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_last_indexed_sha(&mut self, sha: &str) -> Result<()> {
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as i64;
        self.conn.execute(
            "INSERT INTO branch_state (project_id, source_id, branch, last_indexed_sha, last_indexed_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(project_id, source_id, branch) DO UPDATE SET last_indexed_sha=excluded.last_indexed_sha, last_indexed_at=excluded.last_indexed_at",
            rusqlite::params![self.project, self.source, self.branch, sha, at],
        )?;
        Ok(())
    }
}

/// Clears what counts as indexed for a source, on every branch.
pub fn forget_source(project: &str, source: &str) -> Result<()> {
    crate::manage::remove_hash_files(&crate::config::data_dir().join("hashes"), &format!("{project}__{source}__"));
    let conn = open_rw(&crate::config::data_dir().join("branch-tags.db"))?;
    conn.execute("DELETE FROM branch_tags WHERE project_id=? AND source_id=?", [project, source])?;
    conn.execute("DELETE FROM branch_state WHERE project_id=? AND source_id=?", [project, source])?;
    Ok(())
}

pub fn all_chunk_ids_for_source(writer: &Writer, project: &str, source: &str) -> Result<std::collections::HashSet<String>> {
    let mut stmt = writer.conn.prepare("SELECT DISTINCT chunk_id FROM branch_tags WHERE project_id=? AND source_id=?")?;
    let rows = stmt.query_map([project, source], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_spells_its_path_with_slashes() {
        let want = if cfg!(windows) { "src/a/b.ts" } else { "src/a/B.ts" };
        assert_eq!(tag_path("src\\a/B.ts"), want);
    }

    #[test]
    fn an_existing_database_opens_while_another_process_is_writing() {
        let dir = std::env::temp_dir().join(format!("scrybe-branches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("branch-tags.db");
        let first = open_rw(&path).unwrap();
        assert!(schema_is_complete(&first));
        first.execute_batch("BEGIN IMMEDIATE").unwrap();
        let asked = std::time::Instant::now();
        open_rw(&path).unwrap();
        assert!(asked.elapsed() < Duration::from_secs(2), "opening must not wait for the write lock");
        first.execute_batch("ROLLBACK; DROP TABLE branch_state").unwrap();
        assert!(!schema_is_complete(&first));
        assert!(schema_is_complete(&open_rw(&path).unwrap()), "a missing table is made again");
        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_database_from_an_older_version_gets_the_new_columns() {
        let dir = std::env::temp_dir().join(format!("scrybe-columns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("branch-tags.db");
        let old = SCHEMA.replace("result        TEXT,", "result        TEXT").replace("      full_started_at   INTEGER,\n      full_wiped_at     INTEGER,\n", "");
        let old: String = old.lines().filter(|l| !JOB_COLUMNS.iter().any(|(n, _)| l.trim_start().starts_with(n))).collect::<Vec<_>>().join("\n");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&old).unwrap();
        conn.execute("INSERT INTO branch_state VALUES ('p','s','main','abc',5)", []).unwrap();
        drop(conn);
        let conn = open_rw(&path).unwrap();
        let mut w = Writer { conn, project: "p".into(), source: "s".into(), branch: "main".into() };
        let row = |w: &Writer| w.conn.query_row("SELECT last_indexed_sha, last_indexed_at, full_started_at IS NOT NULL, full_wiped_at IS NOT NULL FROM branch_state", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, bool>(2)?, r.get::<_, bool>(3)?))).ok();
        let was = w.start_full().unwrap();
        assert_eq!(row(&w), Some((String::new(), None, true, false)));
        w.undo_start_full(was).unwrap();
        assert_eq!(row(&w), Some(("abc".into(), Some(5), false, false)));
        w.start_full().unwrap();
        w.wipe_branch().unwrap();
        w.mark_wiped().unwrap();
        assert_eq!(row(&w), Some((String::new(), None, true, true)), "the marker outlives the wipe");
        w.set_last_indexed_sha("def").unwrap();
        w.clear_full().unwrap();
        assert!(row(&w).is_some_and(|r| r.0 == "def" && !r.2 && !r.3));
        w.start_full().unwrap();
        w.clear_full().unwrap();
        assert_eq!(row(&w), None, "a row that only carried the marker goes with it");
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
