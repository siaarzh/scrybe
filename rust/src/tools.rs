//! Tool handlers and their error envelope. Mirrors `src/tools/search.ts`, `lookup.ts`, `project.ts`
//! and `classifyError` in `src/mcp-server.ts`.
use crate::branches;
use crate::collate::locale_compare;
use crate::coverage;
use crate::index::expected_dimensions;
use crate::registry;
use crate::jsstr::{slice_end, to_uint32};
use crate::search::{self, js_slice, CodeHit, KnowledgeHit};
use crate::store::{escape_sql, needs_migration, Health, Store};
use futures::future::try_join_all;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const BRANCH_FILTER_INLINE_LIMIT: usize = 5000;

#[derive(Debug)]
pub struct ToolError {
    pub message: String,
    pub error_type: Option<&'static str>,
    pub details: Option<Value>,
    /// Safe to show the caller as it is.
    pub caller_facing: bool,
}

impl From<anyhow::Error> for ToolError {
    fn from(e: anyhow::Error) -> Self {
        ToolError { message: format!("{e:#}"), error_type: None, details: None, caller_facing: e.downcast_ref::<crate::registry::CallerFacing>().is_some() }
    }
}

impl ToolError {
    /// Port of `classifyError`.
    pub fn to_json(&self) -> Value {
        if let Some(t) = self.error_type {
            return json!({ "error": self.message, "error_type": t, "details": self.details });
        }
        let m = &self.message;
        let low = m.to_lowercase();
        if m.contains("429") {
            return json!({ "error": "Embedding API rate limit exceeded. The reindex or search cannot proceed right now. Wait a minute and retry, or check your embedding provider's rate limit tier (e.g. Voyage AI requires a payment method on file to unlock standard limits).", "error_type": "rate_limit" });
        }
        if m.contains("401") || low.contains("unauthorized") || low.contains("api key") || low.contains("apikey") || low.contains("api_key") || low.contains("api-key") {
            return json!({ "error": "Embedding API authentication failed. Check that SCRYBE_CODE_EMBEDDING_API_KEY is set correctly.", "error_type": "auth" });
        }
        if dimensions_hint(m) {
            return json!({ "error": m, "error_type": "dimensions_mismatch" });
        }
        if let Some(rest) = m.strip_prefix("NO_CODE_SOURCES") {
            return json!({ "error": rest.trim_start_matches(':').trim_start(), "error_type": "no_code_sources" });
        }
        if let Some(rest) = m.strip_prefix("NO_KNOWLEDGE_SOURCES") {
            return json!({ "error": rest.trim_start_matches(':').trim_start(), "error_type": "no_knowledge_sources" });
        }
        if m.contains("Unknown embedding provider") || m.contains("SCRYBE_CODE_EMBEDDING_MODEL is not set") {
            return json!({ "error": m, "error_type": "unknown_provider" });
        }
        if ["ENOENT", "EACCES", "EPERM", "EISDIR", "ENOTDIR", "No such file", "Permission denied"].iter().any(|s| m.contains(s)) {
            return json!({ "error": m, "error_type": "file_system" });
        }
        if low.contains("corrupt") || low.contains("malformed") || low.contains("unexpected token") || low.find("invalid").is_some_and(|i| low[i..].contains("manifest")) {
            return json!({ "error": m, "error_type": "data_corruption" });
        }
        json!({ "error": m, "error_type": "internal" })
    }
}

type ToolResult<T> = Result<T, ToolError>;

/// `checkProjectHealth`.
async fn check_health(store: &Store, project_id: &str, only: Option<&str>) -> ToolResult<()> {
    let Some(project) = registry::get_project(project_id) else { return Ok(()) };
    for s in &project.sources {
        if only.is_some_and(|o| o != s.source_id) {
            continue;
        }
        let emb = registry::resolve_embedding(s)?;
        let Some(table) = &registry::table_to_read(project_id, s, &emb)? else { continue };
        let health = store.table_health(table, Some(expected_dimensions(&emb, s.profile() == Some("text"))), false).await;
        if needs_migration(table) {
            let cmd = format!("scrybe migrate --source-id {} --project-id {project_id}", s.source_id);
            return Err(ToolError {
                message: format!("Source '{project_id}/{}' uses an old chunk-ID scheme. Run: {cmd}", s.source_id),
                error_type: Some("needs_migration"),
                details: Some(json!({ "project_id": project_id, "source_id": s.source_id, "table_name": table, "migrate_command": cmd })),
                caller_facing: false,
            });
        }
        if let Health::Corrupt(fault) = health {
            let mut details = json!({ "project_id": project_id, "source_id": s.source_id, "reasons": [fault.reason] });
            for (k, v) in &fault.details {
                details[k] = v.clone();
            }
            return Err(ToolError { message: fault.message(project_id, &s.source_id), error_type: Some("table_corrupt"), details: Some(details), caller_facing: false });
        }
    }
    Ok(())
}

/// What a search found, and what its caller should know about the index it read.
pub struct Found<T> {
    pub results: Vec<T>,
    pub note: Option<String>,
}

pub async fn search_code(store: &Store, project_id: &str, query: &str, top_k: f64, branch: Option<&str>) -> ToolResult<Found<CodeHit>> {
    let branch = branch.filter(|b| !b.is_empty());
    check_health(store, project_id, None).await?;
    let results = search::search_code(store, query, project_id, top_k, branch).await?;
    Ok(Found { results, note: coverage::note(project_id, "code", None, branch).await })
}

#[derive(Serialize)]
pub struct ParsedKnowledge {
    pub score: f64,
    pub project_id: String,
    pub source_id: String,
    pub item_path: String,
    pub item_url: String,
    pub item_type: String,
    pub author: String,
    pub timestamp: String,
    pub content: String,
    pub state: Option<String>,
    pub labels: Vec<Value>,
    pub assignees: Vec<Value>,
    pub milestone: Option<Value>,
    pub confidential: bool,
}

fn json_array(raw: &str) -> Vec<Value> {
    let text = if raw.is_empty() { "[]" } else { raw };
    match serde_json::from_str(text) {
        Ok(Value::Array(a)) => a,
        _ => vec![],
    }
}

fn parse_knowledge(h: KnowledgeHit) -> ParsedKnowledge {
    let labels = json_array(&h.labels);
    let assignees = json_array(&h.assignees);
    let milestone = if h.milestone.is_empty() {
        None
    } else {
        serde_json::from_str::<Value>(&h.milestone).ok().filter(|v| v.is_object() || v.is_array())
    };
    ParsedKnowledge {
        score: h.score,
        project_id: h.project_id,
        source_id: h.source_id,
        item_path: h.item_path,
        item_url: h.item_url,
        item_type: h.item_type,
        author: h.author,
        timestamp: h.timestamp,
        content: h.content,
        state: if h.state.is_empty() { None } else { Some(h.state) },
        labels,
        assignees,
        milestone,
        confidential: h.confidential == "true",
    }
}

pub async fn search_knowledge(store: &Store, project_id: &str, query: &str, top_k: f64, source_id: Option<&str>, item_types: Option<&[String]>) -> ToolResult<Found<ParsedKnowledge>> {
    let source_id = source_id.filter(|s| !s.is_empty());
    check_health(store, project_id, source_id).await?;
    let hits = search::search_knowledge(store, query, project_id, top_k, source_id, item_types).await?;
    Ok(Found { results: hits.into_iter().map(parse_knowledge).collect(), note: coverage::note(project_id, "ticket", source_id, None).await })
}

#[derive(Clone, Debug, Serialize)]
pub struct LookupHit {
    pub chunk_id: String,
    pub project_id: String,
    pub source_id: String,
    pub item_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub language: String,
    pub symbol_name: String,
    pub content: String,
    pub branches: Vec<String>,
}

fn symbol_predicate(name: &str, exact: bool, case_sensitive: bool) -> String {
    let e = escape_sql(name);
    match (exact, case_sensitive) {
        (true, true) => format!("symbol_name = '{e}'"),
        (true, false) => format!("LOWER(symbol_name) = LOWER('{e}')"),
        (false, true) => format!("(symbol_name = '{e}' OR symbol_name LIKE '%.{e}')"),
        (false, false) => format!("(LOWER(symbol_name) = LOWER('{e}') OR LOWER(symbol_name) LIKE LOWER('%.{e}'))"),
    }
}

pub struct LookupInput<'a> {
    pub project_id: &'a str,
    pub symbol_name: &'a str,
    pub exact: bool,
    pub branch: Option<&'a str>,
    pub source_id: Option<&'a str>,
    pub case_sensitive: bool,
    pub limit: f64,
}

pub async fn lookup_symbol(store: &Store, input: LookupInput<'_>) -> ToolResult<Vec<LookupHit>> {
    if input.project_id.is_empty() {
        return Err(anyhow::anyhow!("project_id is required").into());
    }
    let trimmed = input.symbol_name.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("symbol_name must be non-empty after trimming").into());
    }
    if input.limit > 200.0 {
        return Err(anyhow::anyhow!("limit must be ≤ 200").into());
    }
    let project_id = input.project_id;
    let Some(project) = registry::get_project(project_id) else {
        return Err(anyhow::anyhow!("Project '{project_id}' not found").into());
    };
    let mut sources = search::code_sources(&project);
    if let Some(sid) = input.source_id.filter(|s| !s.is_empty()) {
        sources.retain(|s| s.source_id == sid);
    }
    let predicate = symbol_predicate(trimmed, input.exact, input.case_sensitive);
    let limit = input.limit;
    let branch = input.branch;
    let per_source = sources.iter().filter(|s| s.table_name.is_some()).map(|source| {
        let predicate = &predicate;
        async move {
            let Some(table) = store.open(source.table_name.as_deref().unwrap()).await? else {
                return Ok::<Vec<LookupHit>, anyhow::Error>(vec![]);
            };
            let mut where_ = format!("symbol_name != '' AND project_id = '{}' AND {predicate}", escape_sql(project_id));
            let mut post: Option<HashSet<String>> = None;
            if let Some(b) = branch {
                let Some((_, ids)) = branches::resolve_for_search(project_id, &source.source_id, b)? else {
                    return Ok(vec![]);
                };
                if ids.len() <= BRANCH_FILTER_INLINE_LIMIT {
                    let list: Vec<String> = ids.iter().map(|id| format!("'{}'", escape_sql(id))).collect();
                    where_ += &format!(" AND chunk_id IN ({})", list.join(", "));
                } else {
                    post = Some(ids.into_iter().collect());
                }
            }
            let rows = store.plain_query(&table, &where_, to_uint32(limit) as usize).await?;
            let mut out: Vec<LookupHit> = rows
                .iter()
                .map(|r| LookupHit {
                    chunk_id: r.string("chunk_id"),
                    project_id: r.string("project_id"),
                    source_id: source.source_id.clone(),
                    item_path: r.string("item_path"),
                    start_line: r.number("start_line") as i64,
                    end_line: r.number("end_line") as i64,
                    language: r.string("language"),
                    symbol_name: r.string("symbol_name"),
                    content: r.string("content"),
                    branches: vec![],
                })
                .collect();
            if let Some(ids) = &post {
                out.retain(|h| ids.contains(&h.chunk_id));
            }
            Ok(out)
        }
    });
    let mut merged: Vec<LookupHit> = try_join_all(per_source).await?.into_iter().flatten().collect();
    merged.sort_by(|a, b| {
        locale_compare(&a.language, &b.language)
            .then_with(|| locale_compare(&a.item_path, &b.item_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    merged.truncate(slice_end(merged.len(), limit));
    let mut by_source: HashMap<String, Vec<String>> = HashMap::new();
    for h in &merged {
        by_source.entry(h.source_id.clone()).or_default().push(h.chunk_id.clone());
    }
    let mut chunk_branches: HashMap<String, Vec<String>> = HashMap::new();
    for (sid, ids) in &by_source {
        chunk_branches.extend(branches::branches_for_chunks(project_id, sid, ids).map_err(ToolError::from)?);
    }
    for h in &mut merged {
        h.branches = chunk_branches.get(&h.chunk_id).cloned().unwrap_or_default();
    }
    Ok(merged)
}

#[derive(Serialize)]
pub struct SourceRow {
    pub source_id: String,
    pub source_type: String,
    pub embedding_profile: String,
    pub last_indexed: Option<String>,
    pub searchable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searchable_reason: Option<String>,
}

#[derive(Serialize)]
pub struct ProjectRow {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub sources: Vec<SourceRow>,
}

pub fn list_projects() -> Vec<ProjectRow> {
    registry::list_projects()
        .into_iter()
        .map(|p| ProjectRow {
            id: p.id,
            description: p.description,
            sources: p
                .sources
                .iter()
                .map(|s| {
                    let (ok, reason) = registry::is_searchable(s);
                    SourceRow {
                        source_id: s.source_id.clone(),
                        source_type: s.kind().to_string(),
                        embedding_profile: s.profile().unwrap_or("unknown").to_string(),
                        last_indexed: s.last_indexed.clone(),
                        searchable: ok,
                        searchable_reason: if ok { None } else { reason },
                    }
                })
                .collect(),
        })
        .collect()
}

// ─── CLI text, byte-compatible with each tool's formatCli ─────────────────────

/// The results on standard output, then the note on the index on standard error.
pub fn print_found<T>(found: &Found<T>, format: impl Fn(&[T]) -> String) {
    crate::cli::say(&format(&found.results));
    if let Some(note) = &found.note {
        eprintln!("{note}");
    }
}

pub fn format_code(hits: &[CodeHit]) -> String {
    hits.iter()
        .map(|r| {
            let sym = if r.symbol_name.is_empty() { String::new() } else { format!(" · {}", r.symbol_name) };
            let br = if r.branches.is_empty() { String::new() } else { format!("\n  Branches: {}", r.branches.join(", ")) };
            format!("\n[{}] {}:{}-{} ({}){sym}{br}\n{}", fixed3(r.score), r.item_path, r.start_line, r.end_line, r.language, js_slice(&r.content, 300))
        })
        .collect()
}

pub fn format_knowledge(hits: &[ParsedKnowledge]) -> String {
    hits.iter()
        .map(|r| {
            let author = if r.author.is_empty() { String::new() } else { format!("\n  Author: {}  {}", r.author, r.timestamp) };
            let mut meta: Vec<String> = vec![];
            if let Some(s) = &r.state {
                meta.push(format!("state:{s}"));
            }
            let join = crate::jsstr::js_join;
            if !r.labels.is_empty() {
                meta.push(format!("labels:[{}]", join(&r.labels)));
            }
            if !r.assignees.is_empty() {
                meta.push(format!("assignees:[{}]", join(&r.assignees)));
            }
            if let Some(m) = &r.milestone {
                meta.push(match m.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    Some(t) => match m.get("due_date").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                        Some(d) => format!("milestone:{t} (due {d})"),
                        None => format!("milestone:{t}"),
                    },
                    None => format!("milestone:{m}"),
                });
            }
            if r.confidential {
                meta.push("confidential".into());
            }
            let meta = if meta.is_empty() { String::new() } else { format!("\n  {}", meta.join("  ")) };
            let head = if r.item_url.is_empty() { &r.item_path } else { &r.item_url };
            format!("\n[{}] {head} ({}){author}{meta}\n{}", fixed3(r.score), r.item_type, js_slice(&r.content, 300))
        })
        .collect()
}

pub fn format_projects(rows: &[ProjectRow]) -> String {
    if rows.is_empty() {
        return "No projects registered.".into();
    }
    let mut not_searchable = vec![];
    let mut out = String::new();
    for p in rows {
        out += &format!("\n{}", p.id);
        if let Some(d) = p.description.as_ref().filter(|d| !d.is_empty()) {
            out += &format!(" — {d}");
        }
        out.push('\n');
        if p.sources.is_empty() {
            out += "  (no sources)";
            continue;
        }
        let lines: Vec<String> = p
            .sources
            .iter()
            .map(|s| {
                let icon = match (&s.last_indexed, s.searchable) {
                    (None, _) => "○",
                    (_, true) => "✓",
                    _ => {
                        not_searchable.push(format!("  {}/{}: {}", p.id, s.source_id, s.searchable_reason.clone().unwrap_or_default()));
                        "✗"
                    }
                };
                let indexed = s.last_indexed.as_ref().map(|t| t.replace('T', " ").chars().take(16).collect::<String>()).unwrap_or_else(|| "never".into());
                format!("  {icon} {:<20} {:<10} {indexed}", s.source_id, s.source_type)
            })
            .collect();
        out += &lines.join("\n");
    }
    if !not_searchable.is_empty() {
        out += &format!("\n\n✗ Not searchable — missing config:\n{}", not_searchable.join("\n"));
    }
    out
}

/// `list_sources`' `formatCli`.
pub fn format_sources(projects: &[registry::Project]) -> String {
    if projects.iter().all(|p| p.sources.is_empty()) {
        return "No sources found.".into();
    }
    projects
        .iter()
        .flat_map(|p| {
            p.sources.iter().map(move |s| {
                let indexed = s.last_indexed.as_ref().map_or_else(|| "never indexed".to_string(), |t| format!("indexed: {t}"));
                let searchable = if registry::is_searchable(s).0 { "searchable" } else { "not searchable" };
                format!("{}  [{}] type={}  {indexed}  {searchable}", p.id, s.source_id, s.kind())
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `/SCRYBE_CODE_EMBEDDING_DIMENSIONS=\d+/`.
fn dimensions_hint(m: &str) -> bool {
    m.match_indices("SCRYBE_CODE_EMBEDDING_DIMENSIONS=").any(|(i, k)| m[i + k.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// `toFixed(3)`: an exact tie rounds away from zero, where `{:.3}` rounds it to even.
pub fn fixed3(x: f64) -> String {
    fixed(x, 3)
}

/// `x.toFixed(digits)`.
pub fn fixed(x: f64, digits: usize) -> String {
    let exact = format!("{:.80}", x.abs());
    let tail = &exact[exact.find('.').map_or(exact.len(), |p| p + 1 + digits)..];
    let tie = tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0');
    let v = if tie { f64::from_bits(x.abs().to_bits() + 1) } else { x.abs() };
    format!("{}{:.digits$}", if x.is_sign_negative() && x != 0.0 { "-" } else { "" }, v)
}

/// `x.toFixed(1)`: JavaScript rounds an exact tie up where Rust rounds it to even.
pub fn fixed1(x: f64) -> String {
    let tie = (x * 4.0).fract() == 0.0 && (x * 2.0).fract() != 0.0;
    format!("{:.1}", if tie { ((x * 10.0).floor() + 1.0) / 10.0 } else { x })
}

/// `list_jobs`' `formatCli`, with `now` in milliseconds for a job still running.
pub fn format_jobs(jobs: &[Value], now: i64) -> String {
    if jobs.is_empty() {
        return "No jobs found.".into();
    }
    jobs.iter()
        .map(|job| {
            let started = job["started_at"].as_i64().unwrap_or(0);
            let elapsed = match job["finished_at"].as_i64().filter(|f| *f != 0) {
                Some(f) => format!("{}s", fixed1((f - started) as f64 / 1000.0)),
                None => format!("{}s (running)", fixed1((now - started) as f64 / 1000.0)),
            };
            let kind = job["type"].as_str().unwrap_or("reindex");
            let summary = job["tasks"].as_array().into_iter().flatten().map(|t| format!("{}:{}", t["source_id"].as_str().unwrap_or(""), t["status"].as_str().unwrap_or(""))).collect::<Vec<_>>().join(", ");
            let mut detail = if summary.is_empty() { job["current_project"].as_str().unwrap_or("").to_string() } else { summary };
            if kind == "gc" {
                if let Some(r) = job["result"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).filter(|r| !r.is_null()) {
                    let orphans = r["orphans_deleted"].as_f64().unwrap_or(0.0);
                    detail = if orphans > 0.0 {
                        let mb = fixed1(r["bytes_freed"].as_f64().unwrap_or(0.0) / 1024.0 / 1024.0);
                        format!("{orphans} orphan{}, {mb} MB", if orphans == 1.0 { "" } else { "s" })
                    } else {
                        "0 orphans".into()
                    };
                }
            }
            let status = match (job["status"].as_str().unwrap_or(""), job["pause_reason"].as_str().filter(|r| !r.is_empty())) {
                ("paused", Some(reason)) => format!("paused ({reason})"),
                (status, _) => status.to_string(),
            };
            let tail = if detail.is_empty() { String::new() } else { format!(" | {detail}") };
            format!("[{}] {} | {kind} | {status} | {elapsed}{tail}", job["job_id"].as_str().unwrap_or(""), job["project_id"].as_str().unwrap_or(""))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_decimals_round_like_javascript() {
        for (x, want) in [(0.0625, "0.063"), (0.3125, "0.313"), (0.0615, "0.061"), (1.0005, "1.000"), (0.0005, "0.001"), (0.0, "0.000"), (-0.3125, "-0.313"), (0.5, "0.500")] {
            assert_eq!(fixed3(x), want, "{x}");
        }
    }

    #[test]
    fn a_dimensions_hint_is_classified_like_today() {
        let e = |m: &str| ToolError { message: m.into(), error_type: None, details: None, caller_facing: false }.to_json()["error_type"].clone();
        assert_eq!(e("set SCRYBE_CODE_EMBEDDING_DIMENSIONS=768 to match"), "dimensions_mismatch");
        assert_eq!(e("SCRYBE_CODE_EMBEDDING_DIMENSIONS= unset"), "internal");
        assert_eq!(e("SCRYBE_CODE_EMBEDDING_MODEL is not set"), "unknown_provider");
        assert_eq!(e("Invalid table manifest"), "data_corruption");
    }

    #[test]
    fn one_decimal_rounds_an_exact_tie_up_like_javascript() {
        assert_eq!(fixed1(1.25), "1.3");
        assert_eq!(fixed1(0.75), "0.8");
        assert_eq!(fixed1(1.24), "1.2");
        assert_eq!(fixed1(2.0), "2.0");
    }

    #[test]
    fn jobs_read_like_the_listing_of_today() {
        assert_eq!(format_jobs(&[], 0), "No jobs found.");
        let done = json!({ "job_id": "ab12", "project_id": "p", "status": "done", "started_at": 1000, "finished_at": 3250, "type": "reindex", "tasks": [{ "source_id": "primary", "status": "done" }] });
        let gc = json!({ "job_id": "cd34", "project_id": "p", "status": "done", "started_at": 0, "finished_at": 500, "type": "gc", "tasks": [], "result": "{\"orphans_deleted\":2,\"bytes_freed\":2097152}" });
        let running = json!({ "job_id": "ef56", "project_id": "p", "status": "running", "started_at": 1000, "finished_at": null, "tasks": [] });
        assert_eq!(
            format_jobs(&[done, gc, running], 4000),
            "[ab12] p | reindex | done | 2.3s | primary:done\n[cd34] p | gc | done | 0.5s | 2 orphans, 2.0 MB\n[ef56] p | reindex | running | 3.0s (running)"
        );
    }
}
