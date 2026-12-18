//! Indexes one ticket source. Mirrors the non-code path of `indexSource` in `src/indexer.ts`, with the
//! GitLab or GitHub plugin behind it. Not yet: the ticket poller.
use crate::branches::{self, Writer};
use crate::chunk::Sizes;
use crate::config::Settings;
use crate::embed;
use crate::embed_api::{self, Entry, Halving};
use crate::{forgejo_issues, github_issues};
use crate::gitlab_issues::{self, KnowledgeChunk};
use crate::jsstr::env_int;
use crate::index::{check_cancel, cursor_path, hashes_path, now_iso, repair_if_corrupt, Mode, Options, Progress, Records};
use crate::phase::{self, Outcome, Phase};
use crate::registry::{self, EmbedConfig, Source};
use crate::store::Store;
use crate::vecindex;
use anyhow::Result;
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A JS object of strings: it keeps the order keys were first added, which decides the order issues are fetched.
#[derive(Clone, Default)]
struct Ordered(Vec<(String, String)>);

impl Ordered {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    fn set(&mut self, key: &str, value: &str) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = value.to_string(),
            None => self.0.push((key.to_string(), value.to_string())),
        }
    }
    fn remove(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }
}

impl Serialize for Ordered {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map of strings")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Ordered, A::Error> {
                let mut out = Ordered::default();
                while let Some((k, v)) = m.next_entry::<String, String>()? {
                    out.set(&k, &v);
                }
                Ok(out)
            }
        }
        d.deserialize_map(V)
    }
}

fn load_hashes(path: &Path) -> Ordered {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_hashes(path: &Path, hashes: &Ordered) -> Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(hashes)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn load_cursor(project: &str, source: &str) -> Option<String> {
    let text = std::fs::read_to_string(cursor_path(project, source)).ok()?;
    serde_json::from_str::<Value>(&text).ok()?["updated_after"].as_str().map(String::from)
}

struct Run<'a> {
    store: &'a Store,
    table: String,
    embedding: EmbedConfig,
    max_chars: usize,
    hashes: Ordered,
    hash_path: PathBuf,
    known: HashSet<String>,
    merged: Ordered,
    batch_size: usize,
    delay_ms: u64,
    halving: Option<Halving>,
    prepared: usize,
    persisted: usize,
    files_reindexed: usize,
    seen_files: HashSet<String>,
    /// Written and waiting for their hash.
    unhashed: Vec<String>,
    bytes_embedded: u64,
    phase: Phase,
    records: Records,
    options: &'a Options,
}

impl Run<'_> {
    async fn embed(&mut self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        match &mut self.halving {
            Some(session) => embed_api::embed_batched(&self.embedding, &texts, self.delay_ms, session, self.options).await,
            None => embed::embed_passages(&self.embedding.model, &self.embedding.passage_prefix, texts, self.max_chars, self.batch_size, self.options).await,
        }
    }

    /// `flushBatch`: embed what's new, write it, then checkpoint the hashes. Ticket chunks carry no branch tags. The
    /// issue with chunks still to come (`open`) gets its hash with the last of them.
    async fn flush(&mut self, batches: &mut Vec<(String, Vec<KnowledgeChunk>)>, open: Option<&str>) -> Result<()> {
        if batches.is_empty() {
            return Ok(());
        }
        let batch_started = std::time::Instant::now();
        let chunk_count: usize = batches.iter().map(|(_, chunks)| chunks.len()).sum();
        let persisted_before = self.persisted;
        let to_embed: Vec<&KnowledgeChunk> = batches.iter().flat_map(|(_, chunks)| chunks.iter()).filter(|c| !self.known.contains(&c.chunk_id)).collect();
        let embedded = to_embed.len();
        let batch_bytes: u64 = to_embed.iter().map(|c| c.content.len() as u64).sum();
        if embedded > 0 {
            let texts: Vec<String> = to_embed.iter().map(|c| c.content.clone()).collect();
            let owners: Vec<KnowledgeChunk> = to_embed.iter().map(|c| (*c).clone()).collect();
            let vectors = self.embed(texts).await?;
            self.phase.sample();
            // Same-id chunks share the last vector, then the first row wins.
            let by_id: HashMap<String, Vec<f32>> = owners.iter().map(|c| c.chunk_id.clone()).zip(vectors.iter().cloned()).collect();
            self.files_reindexed += batches.iter().filter(|(_, chunks)| chunks.iter().any(|c| by_id.contains_key(&c.chunk_id))).count();
            let mut seen = HashSet::new();
            let rows: Vec<(KnowledgeChunk, Vec<f32>)> = batches
                .iter()
                .flat_map(|(_, chunks)| chunks.iter())
                .filter(|c| by_id.contains_key(&c.chunk_id) && seen.insert(c.chunk_id.clone()))
                .map(|c| (c.clone(), by_id[&c.chunk_id].clone()))
                .collect();
            self.records.deduplicated(owners.len() - rows.len());
            let before = self.store.count_rows(&self.table).await.unwrap_or(0);
            self.store.upsert_knowledge(&self.table, &rows).await?;
            let after = self.store.count_rows(&self.table).await.unwrap_or(0);
            let added = after.saturating_sub(before);
            self.persisted += added;
            vecindex::record_upsert(&self.table, added, after);
            self.records.written(rows.len(), added, self.persisted);
            self.phase.sample();
        }
        for (key, chunks) in batches.iter() {
            self.unhashed.push(key.clone());
            self.seen_files.insert(key.clone());
            self.prepared += chunks.len();
        }
        for key in self.unhashed.extract_if(.., |k| open != Some(k.as_str())) {
            // A comment's path has no entry in the scan, so it never gets a hash.
            if let Some(hash) = self.merged.get(&key).map(String::from) {
                self.hashes.set(&key, &hash);
            }
        }
        self.options.report(Progress::Embed(self.prepared));
        // Knowledge sources have no size total, so no time estimate, as today's.
        self.options.report(Progress::Batch { files: self.seen_files.len(), chunks: self.prepared, bytes: 0, batch_bytes: 0, batch_ms: 0 });
        save_hashes(&self.hash_path, &self.hashes)?;
        self.bytes_embedded += batch_bytes;
        self.records.embedded(chunk_count, batch_started.elapsed(), self.prepared);
        self.phase.add_work(&[
            ("batches", 1),
            ("chunks_prepared", chunk_count as u64),
            ("chunks_embedded", embedded as u64),
            ("chunks_persisted", (self.persisted - persisted_before) as u64),
            ("bytes_embedded", batch_bytes),
            ("files_checkpointed", batches.len() as u64),
        ]);
        self.phase.set_work(json!({
            "cumulative_chunks_prepared": self.prepared,
            "cumulative_chunks_persisted": self.persisted,
            "cumulative_bytes_embedded": self.bytes_embedded,
            "cumulative_files_seen": self.seen_files.len(),
        }));
        self.phase.maybe_roll();
        batches.clear();
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Tracker {
    GitLab,
    GitHub,
    Forgejo,
}

pub async fn index_ticket_source(store: &Store, project_id: &str, source: &Source, mode: Mode, options: &Options) -> Result<Value> {
    let source_id = source.source_id.as_str();
    // "github" and "forgejo" have their own plugins; anything else goes to the GitLab one.
    let tracker = match source.source_config.get("provider").and_then(Value::as_str) {
        Some("github") => Tracker::GitHub,
        Some("forgejo") => Tracker::Forgejo,
        _ => Tracker::GitLab,
    };
    let embedding = registry::resolve_embedding(source)?;
    let table = registry::assign_table(project_id, source, &embedding)?;
    let max_chars = embedding.char_cap();
    let sizes = Sizes::from_env();
    let settings = Settings::from_env();
    // Ticket sources always use the "*" branch.
    let branch = "*";

    let ctx = phase::Ctx { project_id: project_id.to_string(), source_id: source_id.to_string(), job_id: options.job_id.clone(), branch: branch.to_string(), mode: if mode == Mode::Full { "full" } else { "incremental" } };
    let records = Records::new(project_id, source_id, branch, mode);
    phase::emit_job_intent(&ctx, "started", json!({ "is_code": false }));
    let provider = if embedding.local { "local" } else { "api" };

    check_cancel(options)?;
    if mode == Mode::Full {
        embed_api::require_key(&embedding)?;
        let mut phase = Phase::begin(&ctx, "preflight_health");
        phase.set_work(json!({ "table_state": "unknown", "repaired": "none" }));
        let (table_state, repaired) = repair_if_corrupt(store, &table, project_id, source_id, &embedding, true).await;
        phase.set_work(json!({ "table_state": table_state, "repaired": repaired }));
        phase.end(Outcome::Ok);
    }

    let hash_path = hashes_path(project_id, source_id, branch);
    let mut writer = Writer::open(project_id, source_id, branch)?;
    if mode == Mode::Full {
        writer.start_full()?;
    }
    let old_hashes = if mode == Mode::Full { Ordered::default() } else { load_hashes(&hash_path) };
    if mode == Mode::Full {
        let _ = std::fs::remove_file(cursor_path(project_id, source_id));
    }
    let cursor = if mode == Mode::Full { None } else { load_cursor(project_id, source_id) };

    let mut scan_phase = Phase::begin(&ctx, "scan");
    let scan = match tracker {
        Tracker::GitHub => github_issues::scan_sources(project_id, source, cursor.as_deref()).await,
        Tracker::Forgejo => forgejo_issues::scan_sources(project_id, source, cursor.as_deref()).await,
        Tracker::GitLab => gitlab_issues::scan_sources(project_id, source, cursor.as_deref()).await,
    };
    let scanned = match scan {
        Ok(s) => Ordered(s),
        Err(e) => {
            scan_phase.end(Outcome::of(&e));
            return Err(e);
        }
    };
    scan_phase.set_work(json!({ "scan_kind": "plugin-fetch", "sources_found": scanned.0.len(), "cursor_used": cursor.is_some() }));
    scan_phase.end(Outcome::Ok);

    // With a cursor the scan is only what changed, so nothing is ever removed.
    let effective_cursor = cursor.as_deref().is_some_and(|c| !c.is_empty());
    let mut merged = if effective_cursor { old_hashes.clone() } else { Ordered::default() };
    for (k, v) in &scanned.0 {
        merged.set(k, v);
    }

    let mut diff_phase = Phase::begin(&ctx, "diff");
    for n in 0..=merged.0.len() {
        if let Err(e) = check_cancel(options) {
            diff_phase.end(Outcome::of(&e));
            return Err(e);
        }
        if n > 0 {
            options.report(Progress::Scan(n));
        }
    }
    let to_remove: Vec<String> = if effective_cursor { vec![] } else { old_hashes.0.iter().filter(|(p, _)| scanned.get(p).is_none()).map(|(p, _)| p.clone()).collect() };
    let mut to_index: Vec<String> = merged.0.iter().filter(|(p, h)| old_hashes.get(p) != Some(h.as_str())).map(|(p, _)| p.clone()).collect();
    diff_phase.sample();
    diff_phase.set_work(json!({ "files_total": merged.0.len(), "prior_hashes": old_hashes.0.len(), "files_to_reindex": to_index.len(), "files_to_remove": to_remove.len() }));
    diff_phase.end(Outcome::Ok);
    records.scanned(merged.0.len(), to_index.len(), &to_remove, old_hashes.0.len(), scanned.0.len());
    phase::emit_job_intent(&ctx, "planned", json!({
        "files_total": merged.0.len(),
        "files_to_reindex": if mode == Mode::Full { scanned.0.len() } else { to_index.len() },
        "files_to_remove": to_remove.len(),
        "is_non_head_branch": false,
        "provider": provider,
    }));

    let mut stale_phase = Phase::begin(&ctx, "stale_apply");
    let mut known = HashSet::new();
    let mut hashes = old_hashes.clone();
    if mode == Mode::Full {
        hashes = Ordered::default();
        save_hashes(&hash_path, &hashes)?;
        writer.wipe_branch()?;
        writer.mark_wiped()?;
        store.delete_project_rows(&table, project_id).await?;
        for (k, _) in &scanned.0 {
            if !to_index.contains(k) {
                to_index.push(k.clone());
            }
        }
    } else {
        known = branches::all_chunk_ids_for_source(&writer, project_id, source_id)?;
        for p in &to_remove {
            writer.remove_file(p)?;
            hashes.remove(p);
            stale_phase.sample();
            records.removed(p);
        }
        for p in &to_index {
            writer.remove_file(p)?;
            stale_phase.sample();
        }
        if !to_remove.is_empty() {
            save_hashes(&hash_path, &hashes)?;
        }
    }
    stale_phase.set_work(json!({ "files_to_reindex": to_index.len(), "files_to_remove": to_remove.len(), "known_chunk_ids": known.len(), "bytes_to_read": 0 }));
    stale_phase.end(Outcome::Ok);
    options.report(Progress::Start { files: to_index.len(), bytes: 0 });

    let ceiling = env_int("SCRYBE_EMBED_BATCH_SIZE").map_or(100, |n| n as usize);
    let delay_ms = env_int("SCRYBE_EMBED_BATCH_DELAY_MS").map_or(0, |n| n as u64);
    let state_key = format!("{project_id}:{source_id}:{}:{}", if embedding.base_url.is_empty() { "local" } else { &embedding.base_url }, embedding.model);
    let state = (!embedding.local).then(|| embed_api::read_entry(&state_key)).flatten();
    let batch_size = if embedding.local { ceiling } else { embed_api::probe_size(state, ceiling) };
    let halving = (!embedding.local).then_some(Halving { effective: batch_size, max_failed: state.map(|s| s.max_failed), halved: false });

    let mut phase = Phase::begin(&ctx, "chunk_embed");
    phase.set_work(json!({ "batch_size": batch_size, "provider": provider }));
    let mut run = Run { store, table: table.clone(), embedding, max_chars, hashes, hash_path, known, merged, batch_size, delay_ms, halving, prepared: 0, persisted: 0, files_reindexed: 0, seen_files: HashSet::new(), unhashed: vec![], bytes_embedded: 0, phase, records, options };
    let mut batches: Vec<(String, Vec<KnowledgeChunk>)> = vec![];
    let mut pending = 0;
    let mut chunks_seen = 0usize;
    let streamed: Result<()> = async {
        for key in &to_index {
            check_cancel(options)?;
            let fetched = match tracker {
                Tracker::GitHub => github_issues::fetch_issue_chunks(project_id, source, key, sizes).await?,
                Tracker::Forgejo => forgejo_issues::fetch_issue_chunks(project_id, source, key, sizes).await?,
                Tracker::GitLab => gitlab_issues::fetch_issue_chunks(project_id, source, key, sizes).await?,
            };
            let Some(chunks) = fetched else { continue };
            let mut left = chunks.len();
            for c in chunks {
                left -= 1;
                match batches.last_mut() {
                    Some((k, list)) if *k == c.item_path => list.push(c),
                    _ => batches.push((c.item_path.clone(), vec![c])),
                }
                pending += 1;
                chunks_seen += 1;
                if chunks_seen & 0x3f == 0 {
                    run.phase.sample();
                }
                if pending >= batch_size {
                    check_cancel(options)?;
                    run.flush(&mut batches, (left > 0).then_some(key.as_str())).await?;
                    pending = 0;
                }
            }
            // Keeps clear of the trackers' rate limits.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        run.flush(&mut batches, None).await
    }
    .await;
    if let Err(e) = streamed {
        run.phase.end(Outcome::of(&e));
        return Err(e);
    }
    options.report(Progress::End { files: run.seen_files.len(), chunks: run.prepared });
    run.phase.end(Outcome::Ok);

    if let Some(session) = &run.halving {
        let existing = state.map_or(0, |s| s.max_failed);
        let max_failed = if session.halved { session.max_failed.unwrap_or(existing) } else { existing };
        embed_api::write_entry(&state_key, Entry { last_successful: session.effective, max_failed })?;
    }

    let now = now_iso();
    registry::update_source(project_id, source_id, &[("last_indexed", json!(now)), ("embedding_schema_version", json!(2))])?;
    let cursor_file = cursor_path(project_id, source_id);
    std::fs::create_dir_all(cursor_file.parent().unwrap())?;
    std::fs::write(&cursor_file, json!({ "updated_after": now }).to_string())?;

    let did_work = !to_index.is_empty() || !to_remove.is_empty();
    if did_work && settings.hybrid_enabled {
        let mut fts_phase = Phase::begin(&ctx, "fts_index");
        let built = match store.create_fts_index(&table).await {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[scrybe] FTS index creation failed (hybrid search will fall back to vector-only): {e:#}");
                false
            }
        };
        fts_phase.set_work(json!({ "built": built }));
        fts_phase.end(Outcome::Ok);
    }
    if did_work {
        let mut compact_phase = Phase::begin(&ctx, "compact");
        let compacted = store.compact_with_grace(&table).await.is_ok();
        compact_phase.set_work(json!({ "compacted": compacted }));
        compact_phase.end(Outcome::Ok);
        let mut prune_phase = Phase::begin(&ctx, "prune_orphans");
        let (removed, freed) = store.prune_index_orphans(&table);
        run.records.pruned(removed, freed);
        prune_phase.set_work(json!({ "orphans_removed": removed }));
        prune_phase.end(Outcome::Ok);
        if mode == Mode::Full {
            vecindex::mark_full_reindex(&table);
        }
    }
    store.invalidate_health(&table);
    let result = json!({
        "status": "ok",
        "project_id": project_id,
        "source_id": source_id,
        "chunks_prepared": run.prepared,
        "chunks_persisted": run.persisted,
        "files_scanned": run.merged.0.len(),
        "files_reindexed": run.files_reindexed,
        "files_removed": to_remove.len(),
    });
    run.records.finished(&result);
    if let Err(e) = writer.clear_full() {
        run.records.sha_not_saved(&e);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_keeps_first_position_and_file_order() {
        let mut o: Ordered = serde_json::from_str(r#"{"b":"1","a":"2","b":"3"}"#).unwrap();
        o.set("c", "4");
        assert_eq!(serde_json::to_string(&o).unwrap(), r#"{"b":"3","a":"2","c":"4"}"#);
        o.remove("b");
        assert_eq!(o.get("b"), None);
        assert_eq!(o.get("a"), Some("2"));
    }
}
