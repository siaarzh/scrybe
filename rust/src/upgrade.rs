//! Finds sources a local model indexed before its vectors changed, once when the server starts. Small ones are indexed
//! again; large ones wait to be asked for. Mirrors `src/daemon/embedding-migration-scan.ts`.
use crate::jobs::{append_log, now_iso, Queue, Request};
use crate::{presets, registry};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const CURRENT: f64 = 2.0;
/// A source with this many chunks is never indexed again unasked.
const LARGE: usize = 50_000;

static AWAITING: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// The large sources still to be asked for, of one project if one is named.
pub fn awaiting(project: Option<&str>) -> Vec<Value> {
    AWAITING.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|e| project.is_none_or(|p| e["project_id"] == p)).cloned().collect()
}

/// `isLocalPreset`: false too when there is no config to tell from.
fn is_local(cfg: Option<&Value>, kind: &str) -> bool {
    let slot = if matches!(kind, "ticket" | "webpage" | "message") { "text_preset" } else { "code_preset" };
    cfg.is_some_and(|c| registry::assigned(c, slot).is_some_and(|name| c["embedding_presets"][name]["provider"] == "local"))
}

fn has_full_job(queue: &Queue, project: &str, source: &str) -> bool {
    let (running, queued) = queue.rows.queue_status(Some(project)).unwrap_or_default();
    running.iter().chain(&queued).any(|j| j["mode"] == "full" && (j["source_id"].is_null() || j["source_id"] == source))
}

pub async fn scan(queue: Arc<Queue>) {
    let cfg = presets::read_scrybe_config().ok().flatten();
    let mut large = vec![];
    for project in registry::list_projects() {
        let raw = registry::raw_project(&project.id).unwrap_or_default();
        for source in &project.sources {
            let id = &source.source_id;
            let stored = raw["sources"].as_array().into_iter().flatten().find(|s| s["source_id"] == id.as_str()).map(|s| s["embedding_schema_version"].clone());
            let from = stored.filter(|v| !v.is_null()).unwrap_or(json!(1));
            let mut chunks = None;
            let decision = if from.as_f64().is_some_and(|v| v >= CURRENT) {
                "skipped_already_migrated"
            } else if !is_local(cfg.as_ref(), source.source_config["type"].as_str().unwrap_or("code")) {
                "skipped_non_local"
            } else if has_full_job(&queue, &project.id, id) {
                "skipped_duplicate_job"
            } else {
                let n = match &source.table_name {
                    Some(t) => queue.count_rows(t).await,
                    None => 0,
                };
                chunks = Some(n);
                if n >= LARGE {
                    large.push(json!({ "project_id": project.id, "source_id": id, "chunk_count": n, "reason": format!("local preset vectors outdated (schema v{from} < v{CURRENT}); {n} chunks exceeds auto-reindex threshold ({LARGE}) — call mcp__scrybe__reindex_source to opt in") }));
                    eprintln!("[scrybe] embedding migration: {}/{id} has {n} chunks — too large for auto-reindex. Call mcp__scrybe__reindex_source to opt in.", project.id);
                    "awaiting_user_confirm"
                } else {
                    queue.submit(Request { project: project.id.clone(), source: Some(id.clone()), full: true, ..Default::default() });
                    eprintln!("[scrybe] embedding migration: auto-enqueuing full reindex for {}/{id} ({n} chunks, schema v{from} → v{CURRENT})", project.id);
                    "auto_enqueued"
                }
            };
            let mut line = json!({ "ts": now_iso(), "evt": "embedding_migration_scan", "project": project.id, "source": id, "decision": decision, "from_version": from, "to_version": 2 });
            if let Some(n) = chunks {
                line["chunks"] = json!(n);
            }
            append_log(&line.to_string());
        }
    }
    if !large.is_empty() {
        crate::daemon_log::line(&format!("[scrybe daemon] embedding migration scan: {} large source(s) need manual reindex (call mcp__scrybe__reindex_source for each)", large.len()));
    }
    *AWAITING.lock().unwrap_or_else(|e| e.into_inner()) = large;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_local_preset_counts() {
        let cfg = json!({ "embedding_presets": { "l": { "provider": "local" }, "v": { "provider": "voyage" } }, "assignments": { "code_preset": "v", "text_preset": "l" } });
        assert!(is_local(Some(&cfg), "ticket") && !is_local(Some(&cfg), "code"));
        assert!(!is_local(None, "ticket") && !is_local(Some(&json!({})), "ticket"));
    }
}
