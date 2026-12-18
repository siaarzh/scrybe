//! `scrybe migrate`: rewrites a table from the first chunk-id scheme to the current one, as `runMigrate` in
//! `src/cli.ts` and `migrateTable` in `src/migrations/chunk-id-rehash.ts` do. Only ids and old column names
//! change; content and vectors are kept as stored.
use crate::chunk::chunk_id;
use crate::config::data_dir;
use crate::jsstr::normalize_content;
use crate::registry;
use crate::store::{code_schema, db_path, knowledge_schema, needs_migration, Row, Store, CURRENT_CHUNK_ID_SCHEME};
use arrow_array::{ArrayRef, FixedSizeListArray, Float32Array, Int32Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

const MIGRATING: &str = "1→2-migrating";
const VALIDATION_FAILED: &str = "validation_failed";
const SCHEME_INTRODUCED_IN: &str = "0.31.0";
/// Rows the pre-rewrite check reads.
pub const VALIDATION_SAMPLE: usize = 1000;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Ok(usize),
    Skipped(String),
    Failed(String),
}

#[derive(clap::Args)]
pub struct MigrateArgs {
    #[arg(long = "project-id", value_name = "id")]
    project_id: Option<String>,
    #[arg(long = "source-id", value_name = "id")]
    source_id: Option<String>,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    yes: bool,
}

fn meta_path(table: &str) -> PathBuf {
    db_path().join(format!("{table}-meta.json"))
}

/// `readTableMeta`: `None` for a missing or unreadable sidecar.
fn read_meta(table: &str) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(meta_path(table)).ok()?;
    serde_json::from_str::<Value>(&text).ok()?.as_object().cloned()
}

/// Overwrites the sidecar whole, as the migration does.
fn write_meta(table: &str, meta: Value) {
    let _ = std::fs::create_dir_all(db_path());
    let _ = std::fs::write(meta_path(table), serde_json::to_string_pretty(&meta).unwrap_or_default() + "\n");
}

fn scheme_is(meta: Option<&Map<String, Value>>, want: &str) -> bool {
    meta.and_then(|m| m.get("chunk_id_scheme")).and_then(Value::as_str) == Some(want)
}

fn on_current_scheme(meta: Option<&Map<String, Value>>) -> bool {
    meta.and_then(|m| m.get("chunk_id_scheme")).and_then(Value::as_f64) == Some(CURRENT_CHUNK_ID_SCHEME as f64)
}

/// The scheme-1 id: `project \0 source \0 language \0 content`. Never changes.
fn old_chunk_id(project: &str, source: &str, language: &str, content: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{project}\0{source}\0{language}\0{content}").as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// One `migration.*` record in the server log, stamped with the time.
fn log(record: Value) {
    let mut line = Map::new();
    line.insert("ts".into(), json!(crate::jobs::now_iso()));
    for (k, v) in record.as_object().into_iter().flatten() {
        line.insert(k.clone(), v.clone());
    }
    crate::jobs::append_log(&Value::Object(line).to_string());
}

/// `rewriteTicketPath`: a pre-v0.41 `tickets/N` becomes `issues/N` or `issues/N#note_M`.
fn rewrite_ticket_path(path: &str, url: &str, kind: &str) -> String {
    let Some(n) = path.strip_prefix("tickets/").filter(|n| !n.is_empty()) else { return path.to_string() };
    match kind {
        "ticket" => format!("issues/{n}"),
        "ticket_comment" => {
            let note = regex::Regex::new(r"#note_(\d+)$").expect("a fixed pattern");
            note.captures(url).map_or_else(|| path.to_string(), |c| format!("issues/{n}#note_{}", &c[1]))
        }
        _ => path.to_string(),
    }
}

/// The first of `names` that is present and not null, as `row[a] ?? row[b]` reads.
fn first(row: &Row, names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| row.opt_string(n))
}

/// What the rebuilt knowledge table holds: today's build writes the rows without the ticket metadata columns.
fn migrated_knowledge_schema(dimensions: i32) -> Arc<Schema> {
    const METADATA: [&str; 5] = ["state", "labels", "assignees", "milestone", "confidential"];
    let full = knowledge_schema(dimensions);
    Arc::new(Schema::new(full.fields().iter().filter(|f| !METADATA.contains(&f.name().as_str())).map(|f| f.as_ref().clone()).collect::<Vec<Field>>()))
}

struct NewRow {
    chunk_id: String,
    project_id: String,
    item_path: String,
    content: String,
    vector: Vec<f32>,
    // Knowledge: source_id, item_url, item_type, author, timestamp. Code: language, symbol_name.
    text: [String; 5],
    lines: (i32, i32),
}

fn build_batch(rows: &[&NewRow], knowledge: bool, dimensions: i32) -> anyhow::Result<RecordBatch> {
    let schema = if knowledge { migrated_knowledge_schema(dimensions) } else { code_schema(dimensions) };
    let text = |f: &dyn Fn(&NewRow) -> &str| -> ArrayRef { Arc::new(StringArray::from_iter_values(rows.iter().map(|r| f(r)))) };
    let flat: Vec<f32> = rows.iter().flat_map(|r| r.vector.iter().copied()).collect();
    let vectors = FixedSizeListArray::try_new(Arc::new(Field::new("item", DataType::Float32, false)), dimensions, Arc::new(Float32Array::from(flat)), None)?;
    let columns: Vec<ArrayRef> = if knowledge {
        vec![
            text(&|r| &r.chunk_id),
            text(&|r| &r.project_id),
            text(&|r| &r.text[0]),
            text(&|r| &r.item_path),
            text(&|r| &r.text[1]),
            text(&|r| &r.text[2]),
            text(&|r| &r.text[3]),
            text(&|r| &r.text[4]),
            text(&|r| &r.content),
            Arc::new(vectors),
        ]
    } else {
        vec![
            text(&|r| &r.chunk_id),
            text(&|r| &r.project_id),
            text(&|r| &r.item_path),
            text(&|r| &r.content),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.lines.0))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.lines.1))),
            text(&|r| &r.text[0]),
            text(&|r| &r.text[1]),
            Arc::new(vectors),
        ]
    };
    Ok(RecordBatch::try_new(schema, columns)?)
}

/// `rewriteBranchTags`: points every tag of the source at its row's new id, in one transaction.
fn rewrite_branch_tags(project: &str, source: &str, ids: &[(String, String)]) -> anyhow::Result<usize> {
    let path = data_dir().join("branch-tags.db");
    if ids.is_empty() || !path.exists() {
        return Ok(0);
    }
    let mut conn = rusqlite::Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let tx = conn.transaction()?;
    let mut updated = 0;
    {
        let mut stmt = tx.prepare("UPDATE branch_tags SET chunk_id = ? WHERE project_id = ? AND source_id = ? AND chunk_id = ?")?;
        for (old, new) in ids.iter().filter(|(o, n)| o != n) {
            updated += stmt.execute(rusqlite::params![new, project, source, old])?;
        }
    }
    tx.commit()?;
    Ok(updated)
}

fn js_error(e: &anyhow::Error) -> String {
    format!("{e:#}")
}

/// `migrateTable`. `progress(done, total)` is called once per row rewritten.
pub async fn migrate_table(store: &Store, table: &str, project: &str, source: &str, sample: usize, progress: &mut dyn FnMut(usize, usize)) -> Outcome {
    let ctx = json!({ "tableName": table, "projectId": project, "sourceId": source });
    let event = |name: &str, extra: Value| {
        let mut r = Map::new();
        r.insert("event".into(), json!(name));
        r.extend(ctx.as_object().cloned().unwrap_or_default());
        r.extend(extra.as_object().cloned().unwrap_or_default());
        log(Value::Object(r));
    };
    let meta = read_meta(table);
    if on_current_scheme(meta.as_ref()) {
        return Outcome::Skipped("already on current scheme".into());
    }
    let names = match store.table_names().await {
        Ok(n) => n,
        Err(e) => return Outcome::Failed(format!("Cannot connect to LanceDB: {}", js_error(&e))),
    };
    let exists = names.iter().any(|n| n == table);
    if scheme_is(meta.as_ref(), MIGRATING) && !exists {
        event("migration.recreate_crashed", json!({ "reason": "Table missing after crash between drop and recreate — data lost, reindex required." }));
        return Outcome::Failed("Migration crashed mid-recreate; table data lost. Run reindex --full to recover.".into());
    }
    if !exists {
        return Outcome::Skipped("table does not exist".into());
    }
    let handle = match store.open(table).await {
        Ok(Some(t)) => t,
        Ok(None) => return Outcome::Failed("Cannot open table: Table not found".into()),
        Err(e) => return Outcome::Failed(format!("Cannot open table: {}", js_error(&e))),
    };
    let columns: HashSet<String> = match handle.schema().await {
        Ok(s) => s.fields().iter().map(|f| f.name().clone()).collect(),
        Err(e) => return Outcome::Failed(format!("Cannot open table: {e}")),
    };
    let has = |c: &str| columns.contains(c);
    let knowledge = has("source_path") || (has("item_path") && has("item_type") && !has("language"));
    let profile = if knowledge { "knowledge" } else { "code" };

    if !has("source_path") && !has("file_path") {
        if !on_current_scheme(meta.as_ref()) {
            write_meta(table, json!({ "chunk_id_scheme": CURRENT_CHUNK_ID_SCHEME, "chunk_id_scheme_introduced_in": SCHEME_INTRODUCED_IN }));
        }
        return Outcome::Skipped("table already has new schema".into());
    }
    if scheme_is(meta.as_ref(), VALIDATION_FAILED) {
        event("migration.validation_failed_replay", json!({}));
        return Outcome::Failed("Pre-migration validation previously failed for this table. Run `scrybe doctor --repair` or `scrybe reindex --full` to recover.".into());
    }

    // A marker already set means a run died part-way: its rows may carry either id, so skip the check.
    if scheme_is(meta.as_ref(), MIGRATING) {
        event("migration.restart_detected", json!({}));
    } else {
        event("migration.start", json!({ "profile": profile }));
        write_meta(table, json!({ "chunk_id_scheme": MIGRATING }));
        let checked = match store.scan(&handle, Some(if sample > 0 { sample } else { usize::MAX })).await {
            Ok(rows) => {
                let mut total = 0;
                let mut mismatch = None;
                for row in rows.iter() {
                    total += 1;
                    let stored = row.string_or_empty("chunk_id");
                    let language = if knowledge { String::new() } else { row.string_or_empty("language") };
                    let expected = old_chunk_id(project, source, &language, &row.string_or_empty("content"));
                    if expected != stored {
                        let head = |s: &str| s.chars().take(12).collect::<String>();
                        mismatch = Some(format!("chunk_id mismatch: stored={}… expected={}… (table may have been written by a different scheme)", head(&stored), head(&expected)));
                        break;
                    }
                }
                mismatch.map_or(Ok(sample > 0 && total >= sample), Err)
            }
            Err(e) => Err(format!("Failed to read rows for validation: {}", js_error(&e))),
        };
        match checked {
            Err(reason) => {
                write_meta(table, json!({ "chunk_id_scheme": VALIDATION_FAILED }));
                event("migration.validation_failed", json!({ "reason": reason }));
                return Outcome::Failed(format!("Pre-migration validation failed: {reason}. Run `scrybe doctor --repair` or `scrybe reindex --full` to recover."));
            }
            Ok(true) => event("migration.validation_sampled", json!({ "sample_size": sample })),
            Ok(false) => {}
        }
    }

    let rows = match store.scan(&handle, None).await {
        Ok(r) => r,
        Err(e) => {
            event("migration.failed", json!({ "reason": format!("Error: {}", js_error(&e)), "rows_done": 0 }));
            return Outcome::Failed(format!("Failed to read rows: {}", js_error(&e)));
        }
    };
    let total = rows.iter().count();
    let mut out: Vec<NewRow> = Vec::with_capacity(total);
    // Old id to new, in first-seen order; a repeated old id keeps its place and takes the later value.
    let mut ids: Vec<(String, String)> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut path_rewritten = 0;
    for row in rows.iter() {
        let content = row.string_or_empty("content");
        let (path, url, kind) = if knowledge {
            let mut path = first(&row, &["item_path", "source_path"]).unwrap_or_default();
            let url = first(&row, &["item_url", "source_url"]).unwrap_or_default();
            let kind = first(&row, &["item_type", "source_type"]).unwrap_or_else(|| "ticket".into());
            let rewritten = rewrite_ticket_path(&path, &url, &kind);
            if rewritten != path {
                path_rewritten += 1;
                path = rewritten;
            } else if path.starts_with("tickets/") && kind == "ticket_comment" {
                event("migration.path_rewrite_skipped", json!({ "reason": format!("ticket_comment row has stale tickets/ path but no #note_M in item_url: {url}") }));
            }
            (path, url, kind)
        } else {
            (first(&row, &["item_path", "file_path"]).unwrap_or_default(), String::new(), "code".to_string())
        };
        let old = row.string_or_empty("chunk_id");
        let new = chunk_id(project, source, &path, &url, &kind, &normalize_content(&content));
        if !old.is_empty() && old != new {
            match at.get(&old) {
                Some(&i) => ids[i].1 = new.clone(),
                None => {
                    at.insert(old.clone(), ids.len());
                    ids.push((old, new.clone()));
                }
            }
        }
        let or_empty = |n: &str| row.opt_string(n).unwrap_or_default();
        let text = if knowledge {
            [row.opt_string("source_id").unwrap_or_else(|| source.to_string()), url, kind, or_empty("author"), or_empty("timestamp")]
        } else {
            [or_empty("language"), or_empty("symbol_name"), String::new(), String::new(), String::new()]
        };
        out.push(NewRow {
            chunk_id: new,
            project_id: row.opt_string("project_id").unwrap_or_else(|| project.to_string()),
            item_path: path,
            content,
            vector: row.vector("vector").unwrap_or_default(),
            text,
            lines: (row.number("start_line") as i32, row.number("end_line") as i32),
        });
        progress(out.len(), total);
    }
    let rehashed = out.len();

    // A chunk id held by several rows keeps the first of them.
    let mut seen = HashSet::new();
    let kept: Vec<&NewRow> = out.iter().filter(|r| seen.insert(r.chunk_id.clone())).collect();
    event("migration.pre_drop", json!({
        "rows": total,
        "rows_after_dedup": kept.len(),
        "rows_collapsed": rehashed - kept.len(),
        "rows_path_rewritten": path_rewritten,
        "warning": "Data loss window: crash between drop and recreate requires reindex --full to recover.",
    }));

    if let Err(e) = store.drop_lance_table(table).await {
        event("migration.failed", json!({ "reason": format!("dropTable failed: Error: {}", js_error(&e)) }));
        return Outcome::Failed(format!("Failed to drop old table: {}", js_error(&e)));
    }
    let dir = db_path().join(format!("{table}.lance"));
    if dir.exists() {
        let _ = std::fs::remove_dir_all(dir);
    }
    let dimensions = kept.first().map_or(1536, |r| r.vector.len() as i32);
    let created = match build_batch(&kept, knowledge, dimensions) {
        Ok(batch) => store.create_from(table, batch).await,
        Err(e) => Err(e),
    };
    if let Err(e) = created {
        event("migration.failed", json!({ "reason": format!("createTable failed: Error: {}", js_error(&e)) }));
        return Outcome::Failed(format!("Failed to recreate table: {}", js_error(&e)));
    }

    let tags = match rewrite_branch_tags(project, source, &ids) {
        Ok(n) => n,
        Err(e) => {
            event("migration.branch_tags_failed", json!({ "reason": js_error(&e) }));
            return Outcome::Failed(format!("Table rehash succeeded but branch_tags rewrite failed: {}. Run `scrybe reindex --full` to retag.", js_error(&e)));
        }
    };
    write_meta(table, json!({
        "chunk_id_scheme": CURRENT_CHUNK_ID_SCHEME,
        "chunk_id_scheme_introduced_in": SCHEME_INTRODUCED_IN,
        "dedup_done": true,
        "item_path_rewrite_done": true,
    }));
    event("migration.completed", json!({
        "rows_rehashed": rehashed,
        "rows_path_rewritten": path_rewritten,
        "rows_collapsed": rehashed - kept.len(),
        "branch_tags_updated": tags,
    }));
    Outcome::Ok(rehashed)
}

pub struct Pending {
    pub project: String,
    pub source: String,
    pub table: String,
}

/// Every registered source whose table needs the migration, optionally narrowed to one project and source.
pub fn pending(project: Option<&str>, source: Option<&str>) -> Vec<Pending> {
    let mut out = vec![];
    for p in registry::list_projects() {
        if project.is_some_and(|id| id != p.id) {
            continue;
        }
        for s in &p.sources {
            if source.is_some_and(|id| id != s.source_id) {
                continue;
            }
            let Some(table) = s.table_name.as_deref().filter(|t| !t.is_empty()) else { continue };
            if needs_migration(table) {
                out.push(Pending { project: p.id.clone(), source: s.source_id.clone(), table: table.to_string() });
            }
        }
    }
    out
}

/// `scheme 1`, `scheme 1→2-migrating`, or the note for a table with no sidecar.
fn scheme_note(table: &str) -> String {
    match read_meta(table) {
        None => "no scheme metadata (pre-v0.31)".into(),
        Some(m) => format!("scheme {}", match m.get("chunk_id_scheme") {
            None => "undefined".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
        }),
    }
}

/// `scrybe migrate` (`runMigrate`).
pub async fn run(store: Store, args: MigrateArgs) {
    use std::io::IsTerminal;
    if registry::list_projects().is_empty() {
        println!("No projects registered.");
        return;
    }
    let todo = pending(args.project_id.as_deref(), args.source_id.as_deref());
    if todo.is_empty() {
        println!("All sources are on the current chunk-ID scheme. Nothing to migrate.");
        return;
    }
    let listing: Vec<String> = todo.iter().map(|e| format!("  {}/{}  ({})", e.project, e.source, scheme_note(&e.table))).collect();
    if !args.all && args.source_id.is_none() && todo.len() > 1 {
        println!("{} source(s) need migration. Use --all to migrate all, or --source-id to select one:", todo.len());
        for l in &listing {
            println!("{l}");
        }
        println!("\nRun `scrybe migrate --all` to migrate all, or specify --project-id and --source-id.");
        return;
    }
    println!("\n{} source(s) to migrate:", todo.len());
    for l in &listing {
        println!("{l}");
    }
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            eprintln!("\n[scrybe] Non-interactive input. Use --yes to confirm non-interactively.");
            std::process::exit(1);
        }
        if !crate::ops::confirm(&format!("\nMigrate {} source(s)? [y/N] ", todo.len())).unwrap_or(false) {
            println!("Aborted.");
            return;
        }
    }
    println!("\nMigrating...");
    let mut failed = 0;
    for e in &todo {
        let mut stdout = std::io::stdout();
        let _ = write!(stdout, "  {}/{}...", e.project, e.source);
        let _ = stdout.flush();
        let label = format!("{}/{}", e.project, e.source);
        let mut progress = |done: usize, total: usize| {
            let mut stdout = std::io::stdout();
            let _ = write!(stdout, "\r  {label}... {done}/{total} rows");
            let _ = stdout.flush();
        };
        let result = migrate_table(&store, &e.table, &e.project, &e.source, VALIDATION_SAMPLE, &mut progress).await;
        println!();
        match result {
            Outcome::Ok(n) => println!("    Done: {n} rows rehashed."),
            Outcome::Skipped(reason) => println!("    Skipped: {reason}"),
            Outcome::Failed(reason) => {
                eprintln!("    Failed: {reason}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!("\n{failed} source(s) failed. Run 'scrybe doctor --repair' for recovery options.");
        std::process::exit(1);
    }
    println!("\nMigrated {} source(s). Search will now use the current chunk-ID scheme.", todo.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_id_hashes_language_and_content_only() {
        // node -e "crypto.createHash('sha256').update('p\0s\0typescript\0x').digest('hex')"
        assert_eq!(old_chunk_id("p", "s", "typescript", "x"), "caf10088ea244a8a4b451e59aa45ee6e408a0eac3772c6741fbfd0ada066eb7e");
        assert_ne!(old_chunk_id("p", "s", "", "x"), old_chunk_id("p", "s", "typescript", "x"));
    }

    #[test]
    fn stale_ticket_paths_take_todays_spelling() {
        assert_eq!(rewrite_ticket_path("tickets/7", "https://t/7", "ticket"), "issues/7");
        assert_eq!(rewrite_ticket_path("tickets/7", "https://t/7#note_42", "ticket_comment"), "issues/7#note_42");
        assert_eq!(rewrite_ticket_path("tickets/7", "https://t/7", "ticket_comment"), "tickets/7");
        assert_eq!(rewrite_ticket_path("tickets/", "", "ticket"), "tickets/");
        assert_eq!(rewrite_ticket_path("tickets/7", "", "wiki"), "tickets/7");
        assert_eq!(rewrite_ticket_path("issues/7", "", "ticket"), "issues/7");
    }

    #[test]
    fn a_rebuilt_knowledge_table_has_no_metadata_columns() {
        let names: Vec<String> = migrated_knowledge_schema(4).fields().iter().map(|f| f.name().clone()).collect();
        assert_eq!(names, ["chunk_id", "project_id", "source_id", "item_path", "item_url", "item_type", "author", "timestamp", "content", "vector"]);
    }
}
