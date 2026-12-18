//! `scrybe init` and the MCP `init` tool. Mirrors `src/onboarding/wizard.ts`, `repo-discovery.ts`,
//! `language-sniff.ts`, `scrybeignore.ts`, `validate-provider.ts`, `progress-renderer.ts` and
//! `src/tools/init-mcp.ts`.
use crate::config::data_dir;
use crate::jsstr::{js_slice, js_trim};
use crate::mcp_config;
use crate::presets::{self, MODELS};
use crate::prompt::{self, Choice};
use crate::registry;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

// ─── .env ────────────────────────────────────────────────────────────────────

/// `writeEnvFile`: existing keys are rewritten in place, new ones appended, empty values never written.
pub fn write_env_file(dir: &Path, vars: &[(String, String)]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(".env");
    let mut lines: Vec<(String, Option<String>)> = vec![];
    if path.exists() {
        let text = String::from_utf8_lossy(&std::fs::read(&path)?).into_owned();
        for raw in text.split('\n') {
            let t = js_trim(raw);
            if t.is_empty() || t.starts_with('#') {
                lines.push((raw.to_string(), None));
                continue;
            }
            match t.find('=') {
                Some(eq) if eq > 0 => lines.push((raw.to_string(), Some(js_trim(&t[..eq]).to_string()))),
                _ => lines.push((raw.to_string(), None)),
            }
        }
    }
    let mut remaining: Vec<(String, String)> = vars.to_vec();
    for (raw, key) in &mut lines {
        let Some(k) = key else { continue };
        if let Some(at) = remaining.iter().position(|(n, _)| n == k) {
            *raw = format!("{k}={}", remaining[at].1);
            remaining.remove(at);
        }
    }
    for (k, v) in remaining {
        if !v.is_empty() {
            lines.push((format!("{k}={v}"), None));
        }
    }
    let joined: Vec<&str> = lines.iter().map(|(r, _)| r.as_str()).collect();
    let content = joined.join("\n").trim_end_matches('\n').to_string() + "\n";
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Refuses to write the secrets through a symlink planted at this path.
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    use std::io::Write;
    opts.open(&path)?.write_all(content.as_bytes())
}

/// `readEnvKeys`.
pub fn read_env_keys(dir: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Ok(bytes) = std::fs::read(dir.join(".env")) else { return keys };
    for raw in String::from_utf8_lossy(&bytes).split('\n') {
        let t = js_trim(raw);
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(eq) = t.find('=').filter(|e| *e > 0) {
            keys.insert(js_trim(&t[..eq]).to_string());
        }
    }
    keys
}

// ─── Preset and key naming ───────────────────────────────────────────────────

/// `catalogKeyName`.
pub fn catalog_key_name(provider: &str) -> String {
    format!("SCRYBE_{}_API_KEY", provider.to_uppercase())
}

/// `slugFromBaseUrl`: the second-to-last part of the host name, lowercased, letters and digits only.
pub fn slug_from_base_url(base_url: &str) -> String {
    let Ok(url) = reqwest::Url::parse(base_url) else { return "custom".into() };
    let host = url.host_str().unwrap_or("").to_string();
    let parts: Vec<&str> = host.split('.').collect();
    let domain = if parts.len() >= 2 { parts[parts.len() - 2] } else { parts[0] };
    domain.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

/// `customKeyName`: `SCRYBE_CUSTOM_<SLUG>_API_KEY`, numbered from 2 on a collision.
pub fn custom_key_name(base_url: &str, existing: &HashSet<String>) -> String {
    let slug = slug_from_base_url(base_url).to_uppercase();
    let base = format!("SCRYBE_CUSTOM_{slug}_API_KEY");
    if !existing.contains(&base) {
        return base;
    }
    for i in 2..100 {
        let c = format!("SCRYBE_CUSTOM_{slug}_{i}_API_KEY");
        if !existing.contains(&c) {
            return c;
        }
    }
    format!("SCRYBE_CUSTOM_{slug}_99_API_KEY")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub provider: String,
    pub api_key: String,
    pub model: String,
    pub base_url: Option<String>,
    pub dim: Option<f64>,
    pub float: bool,
}

pub struct Rerank {
    pub provider: String,
    pub model: String,
}

/// Inserts as a JavaScript object assignment does: an existing key keeps its place.
fn put(list: &mut Vec<(String, String)>, k: &str, v: &str) {
    match list.iter_mut().find(|(n, _)| n == k) {
        Some(e) => e.1 = v.to_string(),
        None => list.push((k.to_string(), v.to_string())),
    }
}

/// `synthesizeWizardConfig`: the config.json and the variables for `.env`, written by nobody yet.
pub fn synthesize(code: &Selection, text: &Selection, rerank: Option<&Rerank>, prior: &HashSet<String>) -> (Value, Vec<(String, String)>) {
    let mut env: Vec<(String, String)> = vec![];
    let mut presets = Map::new();
    let mut emitted = prior.clone();
    let preset_name = |s: &Selection, profile: &str| {
        if s.provider == "custom" {
            format!("{}-{profile}", slug_from_base_url(s.base_url.as_deref().unwrap_or("")))
        } else {
            format!("{}-{profile}", s.provider)
        }
    };
    let mut env_name = |s: &Selection| -> String {
        if s.provider == "local" || s.api_key.is_empty() {
            return String::new();
        }
        if s.provider == "custom" {
            let n = custom_key_name(s.base_url.as_deref().unwrap_or(""), &emitted);
            emitted.insert(n.clone());
            return n;
        }
        catalog_key_name(&s.provider)
    };
    let build = |s: &Selection, var: &str| {
        let mut p = Map::new();
        p.insert("provider".into(), json!(s.provider));
        p.insert("model".into(), json!(s.model));
        if !var.is_empty() {
            p.insert("credentials".into(), json!(format!("${{{var}}}")));
        }
        if s.provider == "custom" {
            if let Some(b) = s.base_url.as_ref().filter(|b| !b.is_empty()) {
                p.insert("base_url".into(), json!(b));
            }
            if let Some(d) = s.dim {
                p.insert("dim".into(), json!(d as i64));
            }
            if s.float {
                p.insert("encoding_format".into(), json!("float"));
            }
        }
        Value::Object(p)
    };
    let code_var = env_name(code);
    let code_name = preset_name(code, "code");
    presets.insert(code_name.clone(), build(code, &code_var));
    if !code_var.is_empty() && !code.api_key.is_empty() {
        put(&mut env, &code_var, &code.api_key);
    }
    let text_name = preset_name(text, "text");
    let same = (text.provider == code.provider && text.provider != "custom") || (text.provider == "custom" && code.provider == "custom" && text.base_url == code.base_url);
    let text_var = if same {
        code_var
    } else {
        let v = env_name(text);
        if !v.is_empty() && !text.api_key.is_empty() {
            put(&mut env, &v, &text.api_key);
        }
        v
    };
    if text_name != code_name {
        presets.insert(text_name.clone(), build(text, &text_var));
    }
    let mut assignments = Map::new();
    assignments.insert("code_preset".into(), json!(code_name));
    assignments.insert("text_preset".into(), json!(text_name));
    let mut rerankers = Map::new();
    if let Some(r) = rerank {
        let name = format!("{}-rerank", r.provider);
        let mut p = Map::new();
        p.insert("model".into(), json!(r.model));
        match presets.iter().find(|(_, ep)| ep["provider"] == r.provider.as_str()) {
            Some((matching, _)) => {
                p.insert("credentials_from".into(), json!(matching));
            }
            None => {
                p.insert("credentials".into(), json!(format!("${{{}}}", catalog_key_name(&r.provider))));
            }
        }
        rerankers.insert(name.clone(), Value::Object(p));
        assignments.insert("rerank_preset".into(), json!(name));
    }
    let mut cfg = Map::new();
    cfg.insert("schema_version".into(), json!(1));
    cfg.insert("embedding_presets".into(), Value::Object(presets));
    cfg.insert("assignments".into(), Value::Object(assignments));
    if !rerankers.is_empty() {
        cfg.insert("reranker_presets".into(), Value::Object(rerankers));
    }
    (Value::Object(cfg), env)
}

// ─── Checking a provider ─────────────────────────────────────────────────────

/// `probeModelsEndpoint`: the model ids `GET <base>/models` lists, and the status; None when it can't be asked.
async fn probe_models(base_url: &str, key: &str) -> Option<(Vec<String>, u16)> {
    let url = format!("{}/models", base_url.strip_suffix('/').unwrap_or(base_url));
    let resp = crate::embed_api::client().get(url).bearer_auth(key).timeout(Duration::from_secs(5)).send().await.ok()?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Some((vec![], status));
    }
    let data: Value = resp.json().await.ok()?;
    let ids = match data.get("data").and_then(Value::as_array) {
        Some(list) => list.iter().filter_map(|m| m.get("id").and_then(Value::as_str).map(String::from)).collect(),
        None => data.get("models").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default(),
    };
    Some((ids, status))
}

/// The base64 the TypeScript check accepts: whole groups of four, padded only at the end.
fn strict_base64(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() % 4 != 0 {
        return false;
    }
    let ok = |c: u8| c.is_ascii_alphanumeric() || c == b'+' || c == b'/';
    let pad = b.iter().rev().take_while(|c| **c == b'=').count();
    if pad > 2 {
        return false;
    }
    b[..b.len() - pad].iter().all(|c| ok(*c))
}

/// `validateProvider`: one `ping` embedding, its dimensions, and in each failure the fields today's build sets, in its order.
pub async fn validate_provider(base_url: &str, model: &str, key: &str, float: bool) -> Value {
    let base = base_url.strip_suffix('/').unwrap_or(base_url);
    let Ok(url) = reqwest::Url::parse(&format!("{base}/embeddings")) else {
        return json!({ "ok": false, "errorType": "bad_url", "message": format!("Invalid base URL: {base_url}") });
    };
    let body = json!({ "model": model, "input": ["ping"], "encoding_format": if float { "float" } else { "base64" } });
    let sent = crate::embed_api::client().post(url).header("Content-Type", "application/json").header("Authorization", format!("Bearer {key}")).body(body.to_string()).timeout(Duration::from_secs(30)).send().await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return json!({ "ok": false, "errorType": "network", "message": "Request timed out after 30s" }),
        // Node's fetch says only this, whatever went wrong underneath.
        Err(_) => return json!({ "ok": false, "errorType": "network", "message": "fetch failed" }),
    };
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return json!({ "ok": false, "errorType": "auth", "rawStatus": status, "message": "Invalid or missing API key" });
    }
    if status == 429 {
        return json!({ "ok": false, "errorType": "rate_limit", "rawStatus": status, "message": "Rate limited — try again in a moment" });
    }
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        let cut = js_slice(&text, 200);
        return json!({ "ok": false, "errorType": "other", "rawStatus": status, "message": if cut.is_empty() { format!("HTTP {status}") } else { cut } });
    }
    let Ok(data) = resp.json::<Value>().await else {
        return json!({ "ok": false, "errorType": "other", "message": "Response was not valid JSON" });
    };
    let vector = data.get("data").and_then(|d| d.get(0)).and_then(|d| d.get("embedding"));
    let dims = if float {
        match vector.and_then(Value::as_array) {
            Some(v) if !v.is_empty() && v.iter().all(Value::is_number) => v.len(),
            _ => return json!({ "ok": false, "errorType": "dimensions_unknown", "message": "Expected finite numeric arrays for encoding_format:\"float\". Check the endpoint's response encoding before changing dimensions." }),
        }
    } else {
        let Some(s) = vector.and_then(Value::as_str).filter(|s| strict_base64(s)) else {
            return json!({ "ok": false, "errorType": "dimensions_unknown", "message": "Expected base64 float32 embeddings for encoding_format:\"base64\". If this custom endpoint returns numeric arrays, set encoding_format:\"float\" and retry before changing dimensions." });
        };
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(s).unwrap_or_default();
        if bytes.len() % 4 != 0 {
            return json!({ "ok": false, "errorType": "dimensions_unknown", "message": "Base64 embedding has an invalid float32 byte length" });
        }
        if bytes.chunks(4).any(|c| !f32::from_le_bytes([c[0], c[1], c[2], c[3]]).is_finite()) {
            return json!({ "ok": false, "errorType": "dimensions_unknown", "message": "Base64 embedding contains non-finite numeric values" });
        }
        bytes.len() / 4
    };
    let mut out = json!({ "ok": true, "dimensions": dims });
    if float {
        out["encodingFormat"] = json!("float");
    }
    out["model"] = match data.get("model") {
        Some(m) if !m.is_null() => m.clone(),
        _ => json!(model),
    };
    out
}

// ─── Repo discovery ──────────────────────────────────────────────────────────

/// `path.resolve`: absolute, with `.` and `..` folded, symlinks left alone.
pub fn js_resolve(p: &str) -> PathBuf {
    let path = Path::new(p);
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Extensions to languages, as `EXT_TO_LANG`.
fn lang_of_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" => "python",
        "cs" => "csharp",
        "go" => "go",
        "rs" => "rust",
        "java" => "java",
        "rb" => "ruby",
        "cpp" | "cc" | "cxx" => "cpp",
        "c" | "h" => "c",
        "vue" => "vue",
        "svelte" => "svelte",
        "kt" => "kotlin",
        "swift" => "swift",
        "php" => "php",
        _ => return None,
    })
}

/// `path.extname(name).slice(1)`: nothing for a leading-dot name.
fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && !name[..i].chars().all(|c| c == '.') => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// `readdirSync`: libuv sorts the names byte by byte.
fn names_in(dir: &Path) -> Option<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    Some(names)
}

/// `sniffLanguage`: the language most files have, "mixed" when no one leads by half again, and the file count.
pub fn sniff_language(root: &Path, max_files: usize) -> (Option<String>, usize) {
    const SKIP: &[&str] = &["node_modules", ".git", "dist", "build", "out", ".next", ".nuxt", "vendor", "target", "bin", "obj", ".cache", "__pycache__"];
    fn walk(dir: &Path, depth: usize, max: usize, seen: &mut usize, counts: &mut Vec<(&'static str, usize)>) {
        if *seen >= max || depth > 4 {
            return;
        }
        let Some(entries) = names_in(dir) else { return };
        for name in entries {
            if *seen >= max {
                return;
            }
            if SKIP.contains(&name.as_str()) {
                continue;
            }
            let full = dir.join(&name);
            let Ok(meta) = std::fs::metadata(&full) else { continue };
            if meta.is_dir() {
                walk(&full, depth + 1, max, seen, counts);
            } else if let Some(lang) = lang_of_ext(&ext_of(&name)) {
                match counts.iter_mut().find(|(l, _)| *l == lang) {
                    Some(e) => e.1 += 1,
                    None => counts.push((lang, 1)),
                }
                *seen += 1;
            }
        }
    }
    let mut counts = vec![];
    let mut seen = 0;
    walk(root, 0, max_files, &mut seen, &mut counts);
    let total = counts.iter().map(|(_, n)| n).sum();
    let mut top = counts.clone();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    let language = match top.as_slice() {
        [] => None,
        [only] => Some(only.0.to_string()),
        [a, b, ..] if a.1 as f64 > b.1 as f64 * 1.5 => Some(a.0.to_string()),
        _ => Some("mixed".to_string()),
    };
    (language, total)
}

pub struct Repo {
    pub path: PathBuf,
    pub already_registered: bool,
    pub language: Option<String>,
}

/// The registered code sources' folders, resolved.
fn registered_roots() -> HashSet<PathBuf> {
    registry::list_projects().iter().flat_map(|p| p.sources.iter()).filter(|s| s.kind() == "code").filter_map(|s| s.root_path().map(js_resolve)).collect()
}

/// `discoverRepos`: git repos under the roots, three levels down at most, 500 folders, 5 seconds.
pub fn discover_repos(roots: &[PathBuf]) -> (Vec<Repo>, Option<&'static str>) {
    const SKIP: &[&str] = &[".git", "node_modules", "dist", "build", ".next", ".nuxt", "target", "__pycache__", ".venv", "venv", "vendor"];
    struct Walk {
        deadline: Instant,
        scanned: usize,
        hit: Option<&'static str>,
        seen: HashSet<PathBuf>,
        repos: Vec<Repo>,
        registered: HashSet<PathBuf>,
    }
    fn walk(w: &mut Walk, dir: &Path, depth: usize) {
        if Instant::now() > w.deadline {
            w.hit = Some("time");
            return;
        }
        if w.scanned >= 500 {
            w.hit = Some("dirs");
            return;
        }
        if depth > 3 {
            return;
        }
        w.scanned += 1;
        let Some(entries) = names_in(dir) else { return };
        if entries.iter().any(|e| e == ".git") && !w.seen.contains(dir) {
            w.seen.insert(dir.to_path_buf());
            let abs = js_resolve(&dir.to_string_lossy());
            let (language, _) = sniff_language(dir, 500);
            let already_registered = w.registered.contains(&abs);
            w.repos.push(Repo { path: abs, already_registered, language });
            return;
        }
        if depth < 3 {
            for e in &entries {
                if SKIP.contains(&e.as_str()) || e.starts_with('.') {
                    continue;
                }
                let full = dir.join(e);
                if std::fs::metadata(&full).is_ok_and(|m| m.is_dir()) {
                    walk(w, &full, depth + 1);
                    if w.hit.is_some() {
                        return;
                    }
                }
            }
        }
    }
    let mut w = Walk { deadline: Instant::now() + Duration::from_secs(5), scanned: 0, hit: None, seen: HashSet::new(), repos: vec![], registered: registered_roots() };
    for root in roots {
        if !root.exists() {
            continue;
        }
        walk(&mut w, root, 0);
        if w.hit.is_some() {
            break;
        }
    }
    (w.repos, w.hit)
}

// ─── .scrybeignore ───────────────────────────────────────────────────────────

const STANDARD_SKIPS: &[&str] = &[
    "node_modules/", "dist/", "build/", ".next/", ".nuxt/", "coverage/", "target/", "bin/", "obj/", ".vs/", "TestResults/", "publish/", "artifacts/", "__pycache__/", ".venv/", "venv/", "vendor/", "android/", "ios/", "electron/", "fastlane/", "packages/",
    "*.lock", "*.map", "*.min.js", "*.min.css", "*.g.cs", "*.designer.cs", "*.Designer.cs", "*.generated.cs",
];

/// `generateScrybeIgnore`: None when the repo has one already.
pub fn generate_scrybeignore(root: &Path) -> Option<String> {
    if root.join(".scrybeignore").exists() {
        return None;
    }
    let mut lines: Vec<String> = vec!["# Generated by scrybe init".into(), String::new()];
    if let Ok(bytes) = std::fs::read(root.join(".gitignore")) {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let kept: Vec<String> = text.split('\n').map(|l| l.trim_end_matches(crate::jsstr::is_js_space).to_string()).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        if !kept.is_empty() {
            lines.push("# From .gitignore".into());
            lines.extend(kept);
            lines.push(String::new());
        }
    }
    let have: HashSet<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    let add: Vec<&str> = STANDARD_SKIPS.iter().copied().filter(|p| !have.contains(&p.to_lowercase())).collect();
    if !add.is_empty() {
        lines.push("# Standard scrybe skips".into());
        lines.extend(add.iter().map(|s| s.to_string()));
        lines.push(String::new());
    }
    Some(lines.join("\n"))
}

// ─── Progress line ───────────────────────────────────────────────────────────

/// `ProgressState`.
#[derive(Default, Clone, Debug)]
struct LineState {
    files_done: usize,
    files_total: Option<usize>,
    bytes_done: u64,
    bytes_total: Option<u64>,
    chunks: usize,
    bytes_per_s: Option<f64>,
}

impl LineState {
    /// The wizard's `onProgress`: totals at the start of each source, counts and speed after each batch.
    fn take(&mut self, p: crate::index::Progress) -> bool {
        match p {
            crate::index::Progress::Start { files, bytes } => {
                self.files_total = Some(files);
                self.bytes_total = (bytes > 0).then_some(bytes);
                false
            }
            crate::index::Progress::Batch { files, chunks, bytes, batch_bytes, batch_ms } => {
                self.files_done = files;
                self.bytes_done = bytes;
                self.chunks = chunks;
                if batch_bytes > 0 && batch_ms > 0 {
                    self.bytes_per_s = Some(throughput(self.bytes_per_s, batch_bytes, batch_ms));
                }
                true
            }
            _ => false,
        }
    }
}

/// `updateThroughput`: bytes a second, smoothed over batches.
fn throughput(prev: Option<f64>, batch_bytes: u64, batch_ms: u64) -> f64 {
    let sample = batch_bytes as f64 / batch_ms as f64 * 1000.0;
    prev.map_or(sample, |p| 0.3 * sample + 0.7 * p)
}

/// `formatEta`.
fn format_eta(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "estimating...".into();
    }
    if seconds < 60.0 {
        return format!("~{}s remaining", seconds.ceil());
    }
    let min = (seconds / 60.0).floor();
    format!("~{min}m {}s remaining", (seconds - min * 60.0).ceil())
}

/// `formatProgressLine`.
fn progress_line(idx: usize, total: usize, project: &str, s: &LineState) -> String {
    let pct = match s.files_total {
        Some(t) if t > 0 => format!("{}%", (s.files_done as f64 / t as f64 * 100.0).floor().min(100.0)),
        _ => format!("{} chunks", s.chunks),
    };
    let eta = match (s.bytes_total, s.bytes_per_s) {
        (Some(t), Some(bps)) => format_eta((t as f64 - s.bytes_done as f64) / bps),
        _ => "estimating...".into(),
    };
    let line = format!("[{idx}/{total}] {project} — {pct} · {eta}");
    if crate::jsstr::js_len(&line) > 80 {
        js_slice(&line, 79) + "…"
    } else {
        line
    }
}

// ─── The wizard ──────────────────────────────────────────────────────────────

fn models_of(provider: &str) -> Vec<(&'static str, i32, &'static str)> {
    MODELS.iter().filter(|(p, ..)| *p == provider).map(|(_, m, d, prof)| (*m, *d, *prof)).collect()
}

fn model_choices(models: &[(&'static str, i32, &'static str)]) -> Vec<Choice> {
    models.iter().map(|(m, d, _)| Choice::new(m, m, Some(&format!("{d}d")))).collect()
}

fn required_key(v: &str) -> Option<String> {
    js_trim(v).is_empty().then(|| "Key cannot be empty".to_string())
}

async fn prompt_new_key(provider: &str, base_url: &str, model: &str) -> String {
    let Some(key) = prompt::password(&format!("API key for {provider}"), &required_key) else { return String::new() };
    let key = js_trim(&key).to_string();
    let spin = prompt::Spinner::start("Validating API key...");
    let r = validate_provider(base_url, model, &key, false).await;
    if r["ok"] == true {
        spin.stop(&format!("API key valid — {}d", r["dimensions"]));
    } else {
        spin.stop(&format!("Validation failed: {}", r["message"].as_str().unwrap_or("undefined")));
        prompt::warn("Key may be invalid — continuing anyway. Run `scrybe doctor` to verify.");
    }
    key
}

async fn collect_custom() -> Option<Selection> {
    let base = prompt::text("Custom API base URL (e.g. https://api.together.xyz/v1)", &|v| (!v.starts_with("http")).then(|| "Must start with http:// or https://".to_string()))?;
    let mut key = js_trim(&prompt::password("API key", &required_key)?).to_string();
    let first = probe_models(&base, &key).await;
    if first.as_ref().is_some_and(|(_, s)| *s == 401) {
        prompt::warn("API key rejected (401). Please re-enter.");
        key = js_trim(&prompt::password("API key (retry)", &required_key)?).to_string();
    }
    let last = if first.as_ref().is_some_and(|(_, s)| *s == 401) { probe_models(&base, &key).await } else { first };
    let model = match last.map(|(m, _)| m).filter(|m| !m.is_empty()) {
        Some(models) => {
            let choices: Vec<Choice> = models.iter().map(|m| Choice::new(m, m, None)).collect();
            prompt::select("Model", &choices, &models[0])?
        }
        None => prompt::text("Model name (e.g. nomic-embed-text)", &|_| None)?,
    };
    let spin = prompt::Spinner::start("Validating embedding model...");
    let r = validate_provider(&base, &model, &key, true).await;
    if r["ok"] != true {
        spin.stop("Embedding validation failed");
        prompt::warn(r["message"].as_str().filter(|m| !m.is_empty()).unwrap_or("The endpoint did not return valid embeddings."));
        return None;
    }
    spin.stop(&format!("Embedding model valid — {}d", r["dimensions"]));
    Some(Selection { provider: "custom".into(), api_key: key, model, base_url: Some(base), dim: r["dimensions"].as_f64(), float: r["encodingFormat"] == "float" })
}

/// `collectProviderSelection`.
async fn collect_selection(profile: &str, prior: Option<&Selection>) -> Option<Selection> {
    let label = if profile == "code" { "code sources" } else { "text / knowledge sources" };
    let mut options = vec![];
    if let Some(p) = prior.filter(|p| p.provider != "custom") {
        options.push(Choice::new("__same", &format!("Same as code ({})", p.provider), Some("reuse the same provider and key")));
    }
    options.extend([
        Choice::new("local", "Local (in-process)", Some("no API key, offline — recommended for most users")),
        Choice::new("voyage", "Voyage AI", Some("free tier, code-optimized")),
        Choice::new("openai", "OpenAI", Some("text-embedding-3-small")),
        Choice::new("custom", "Custom (OpenAI-compatible)", Some("any OpenAI-compatible endpoint")),
    ]);
    let provider = prompt::select(&format!("Provider for {label}"), &options, if prior.is_some() { "__same" } else { "local" })?;
    if provider == "__same" {
        let prior = prior?.clone();
        let text_models: Vec<_> = models_of(&prior.provider).into_iter().filter(|m| m.2 == "text").collect();
        if text_models.is_empty() {
            return Some(prior);
        }
        let model = prompt::select(&format!("Model for text / knowledge sources ({})", prior.provider), &model_choices(&text_models), text_models[0].0)?;
        return Some(Selection { model, ..prior });
    }
    if provider == "local" {
        let models = models_of("local");
        let model = prompt::select(&format!("Local model for {label}"), &model_choices(&models), "Xenova/multilingual-e5-small")?;
        return Some(Selection { provider: "local".into(), model, ..Default::default() });
    }
    if provider == "custom" {
        return collect_custom().await;
    }
    let all = models_of(&provider);
    let mut models: Vec<_> = all.iter().copied().filter(|m| m.2 == profile || profile == "text").collect();
    if models.is_empty() {
        prompt::warn(&format!("No {profile}-profile models found for this provider. Using first available."));
        models = all;
    }
    let model = prompt::select(&format!("Model for {label}"), &model_choices(&models), models[0].0)?;
    let var = catalog_key_name(&provider);
    let base = presets::provider_base_url(&provider).unwrap_or("");
    let existing = std::env::var(&var).ok().filter(|v| !v.is_empty());
    let key = match existing {
        Some(k) => {
            if prompt::confirm(&format!("{var} is already set. Use existing key?"), true)? {
                k
            } else {
                prompt_new_key(&provider, base, &model).await
            }
        }
        None => prompt_new_key(&provider, base, &model).await,
    };
    if key.is_empty() {
        return None;
    }
    Some(Selection { provider, api_key: key, model, ..Default::default() })
}

fn client_name(kind: &str) -> &str {
    match kind {
        "claude-code" => "Claude Code",
        "cursor" => "Cursor",
        "codex" => "Codex",
        "cline" => "Cline",
        "roo-code" => "Roo Code",
        other => other,
    }
}

fn cancelled() {
    prompt::cancel("Setup cancelled.");
}

/// The project id a repo folder gets: its name, lowercased, anything but letters, digits and dashes made a dash.
fn project_id_for(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.to_lowercase().chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' { c } else { '-' }).collect::<String>()
}

/// Leaves as an uncaught error leaves today's command: the message on stderr, code 1.
fn crash(e: anyhow::Error) -> ! {
    // Today's throw reaches the entry point's handler, `scrybe error: ${err}`.
    eprintln!("scrybe error: Error: {e:#}");
    std::process::exit(1)
}

/// `runWizard`.
pub async fn run_wizard(store: crate::store::Store, register_only: bool) {
    let dir = data_dir();
    prompt::intro("Scrybe setup wizard");

    let Some(code) = collect_selection("code", None).await else { return cancelled() };
    let Some(text) = collect_selection("text", Some(&code)).await else { return cancelled() };

    let chosen: HashSet<&str> = [code.provider.as_str(), text.provider.as_str()].into();
    let mut rerank = None;
    if chosen.contains("voyage") {
        let Some(on) = prompt::confirm("Enable reranker? (improves search quality — requires additional API call per query)", false) else { return cancelled() };
        if on {
            let choices = vec![Choice::new("voyage::rerank-2.5", "Voyage AI — rerank-2.5", None), Choice::new("voyage::rerank-2", "Voyage AI — rerank-2", None)];
            let Some(pick) = prompt::select("Rerank model", &choices, "voyage::rerank-2.5") else { return cancelled() };
            let (p, m) = pick.split_once("::").unwrap_or((&pick, ""));
            rerank = Some(Rerank { provider: p.into(), model: m.into() });
        }
    }

    let (cfg, env) = synthesize(&code, &text, rerank.as_ref(), &read_env_keys(&dir));
    if let Err(e) = presets::write_scrybe_config(&cfg) {
        crash(e);
    }
    prompt::success(&format!("Model configuration saved to {}/config.json", dir.display()));
    if !env.is_empty() {
        if let Err(e) = write_env_file(&dir, &env) {
            crash(e.into());
        }
        prompt::success(&format!("Credentials saved to {}/.env", dir.display()));
    }

    // ── Repos ──
    let existing_roots = registered_roots();
    // Today's build finds no VS Code recents: its reader throws on `require` in an ES module and the catch swallows it.
    let recents: Vec<PathBuf> = vec![];
    let mut roots = vec![];
    if !recents.is_empty() {
        roots.push(Choice::new("__auto", &format!("Auto-detect (VS Code recents, {} path{})", recents.len(), if recents.len() != 1 { "s" } else { "" }), None));
    }
    roots.push(Choice::new("__manual", "Enter a directory", None));
    roots.push(Choice::new("__skip", "Skip — I'll add projects manually later", None));
    let Some(root_choice) = prompt::select("Choose repos — Where are your projects stored?", &roots, if recents.is_empty() { "__manual" } else { "__auto" }) else { return cancelled() };
    let mut user_roots: Vec<PathBuf> = vec![];
    if root_choice == "__auto" {
        user_roots = recents;
    } else if root_choice == "__manual" {
        let entered = prompt::text("Directory containing your git repos (e.g. ~/code, C:\\Users\\me\\src)", &|v| {
            if v.is_empty() {
                Some("Path required".into())
            } else if js_resolve(v).exists() {
                None
            } else {
                Some("Path does not exist".into())
            }
        });
        let Some(entered) = entered else { return cancelled() };
        user_roots = vec![js_resolve(&entered)];
    }

    let spin = prompt::Spinner::start("Discovering git repos...");
    let (repos, hit) = discover_repos(&user_roots);
    spin.stop(&match hit {
        Some(l) => format!("Found {} repo(s) (scan stopped: hit {l} limit)", repos.len()),
        None => format!("Found {} repo(s)", repos.len()),
    });
    let fresh: Vec<&Repo> = repos.iter().filter(|r| !r.already_registered).collect();
    if fresh.is_empty() && !existing_roots.is_empty() {
        prompt::info(&format!("All discovered repos are already registered ({} existing).", existing_roots.len()));
    }
    let mut selected: Vec<String> = vec![];
    if !fresh.is_empty() {
        let mut options: Vec<Choice> = fresh
            .iter()
            .map(|r| {
                let p = r.path.to_string_lossy().into_owned();
                let name = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let hint = match &r.language {
                    Some(l) if !l.is_empty() => format!("{p} · {l}"),
                    _ => p.clone(),
                };
                Choice { value: p, label: name, hint: Some(hint) }
            })
            .collect();
        options.push(Choice::new("__skip_selection", "Skip — don't register any repo now", None));
        if let Some(picked) = prompt::multiselect("Choose repos — Select repos to register (ESC or Space to skip)", &options) {
            selected = picked.into_iter().filter(|v| v != "__skip_selection").collect();
        }
    }
    let add_manual = if root_choice != "__skip" {
        let Some(a) = prompt::confirm("Add a repo by path manually?", false) else { return cancelled() };
        a
    } else {
        false
    };
    if add_manual {
        let manual = prompt::text("Absolute path to git repo", &|v| {
            if v.is_empty() {
                Some("Path required".into())
            } else if !Path::new(v).exists() {
                Some("Path does not exist".into())
            } else if !Path::new(v).join(".git").exists() {
                Some("Not a git repository".into())
            } else {
                None
            }
        });
        let Some(manual) = manual else { return cancelled() };
        selected.push(manual);
    }
    if selected.is_empty() && existing_roots.is_empty() {
        prompt::warn("No repos selected. Run `scrybe project add` to register repos manually.");
    }

    // ── Register ──
    let mut registered_now: Vec<String> = vec![];
    for repo in &selected {
        let path = Path::new(repo);
        let id = project_id_for(path);
        let (language, _) = sniff_language(path, 500);
        if let Err(e) = registry::add_project(&id, "") {
            crash(e);
        }
        let languages: Vec<String> = language.filter(|l| l != "mixed").into_iter().collect();
        let source = json!({ "source_id": "primary", "source_config": { "type": "code", "root_path": repo, "languages": languages } });
        if let Err(e) = registry::add_source(&id, source) {
            crash(e);
        }
        match generate_scrybeignore(path) {
            Some(content) => {
                if let Err(e) = std::fs::write(path.join(".scrybeignore"), content) {
                    crash(e.into());
                }
                prompt::success(&format!("Registered '{id}' + generated .scrybeignore"));
            }
            None => prompt::success(&format!("Registered '{id}' (existing .scrybeignore preserved)")),
        }
        registered_now.push(id);
    }

    // ── MCP clients ──
    let proposed = mcp_config::proposed_entry();
    let diffs: Vec<mcp_config::Diff> = mcp_config::detect().into_iter().map(|f| mcp_config::compute_diff(f, proposed.clone())).filter(|d| d.action != "skip").collect();
    let mut applied = 0;
    if diffs.is_empty() {
        prompt::info("MCP config — all clients already configured");
    } else {
        prompt::message(&format!("MCP config — {} client(s) to update", diffs.len()));
        for d in &diffs {
            let name = client_name(d.file.kind);
            prompt::info(&format!("{name}: {}\n{}", d.action, d.diff));
            let Some(yes) = prompt::confirm(&format!("Apply {} to {}?", d.action, d.file.path.display()), false) else { return cancelled() };
            if yes {
                if let Err(e) = mcp_config::apply(d) {
                    crash(e);
                }
                prompt::success(&format!("{name} updated"));
                applied += 1;
            }
        }
        if applied == 0 {
            prompt::info("MCP config: nothing applied. Run 'scrybe init' again to add MCP entries later.");
        }
    }
    if applied > 0 {
        prompt::warn("Restart your agent (Claude Code, Cursor, etc.) to pick up the new MCP config.");
    }

    // ── Autostart ──
    if crate::ops::in_container() {
        prompt::info("Containerized environment — daemon autostart skipped (daemon runs on-demand when an agent uses scrybe).");
    } else if let Some(method) = crate::autostart::status().map(|a| a.method) {
        prompt::info(&format!("Daemon autostart already configured ({method})."));
    } else {
        prompt::message("Background daemon — keep your index in sync automatically.\n\n  The daemon runs while your agent is using scrybe and stops ~10 min after you\n  close the agent. Files you change are re-indexed in the background.\n  The MCP shim (`scrybe mcp`) requires the daemon to be running.\n");
        let Some(always_on) = prompt::confirm("Register daemon autostart now? (lets the daemon start at login — no admin required)", true) else { return cancelled() };
        if always_on {
            let spin = prompt::Spinner::start("Registering daemon autostart...");
            match crate::autostart::install(false) {
                Ok(a) => {
                    let (state, at) = match crate::ops::started().await {
                        Some((pid, port)) => ("started", format!("PID {pid} · port {port}")),
                        None => ("NOT started", "not started — run `scrybe doctor`".into()),
                    };
                    spin.stop(&format!("Daemon autostart registered · {} · daemon {state} · {at}", a.method));
                }
                Err(e) => spin.stop(&format!("Could not register autostart: {e}\n  Continuing. Run `scrybe daemon install` to complete setup.")),
            }
        } else {
            prompt::info("Autostart skipped. Run `scrybe daemon install` to set it up later.");
        }
    }

    // ── First index ──
    if registered_now.is_empty() || register_only {
        if !registered_now.is_empty() {
            prompt::info("Skipping initial index (--register-only). Run `scrybe index --project-id <id>` when ready.");
        }
    } else {
        let total = registered_now.len();
        let Some(go) = prompt::confirm(&format!("Index — Index {total} repo(s) now? (may take 1–5 min depending on repo size)"), true) else { return cancelled() };
        if go {
            for (i, id) in registered_now.iter().enumerate() {
                let spin = std::sync::Arc::new(prompt::Spinner::start(&progress_line(i + 1, total, id, &LineState::default())));
                let state = std::sync::Arc::new(std::sync::Mutex::new(LineState::default()));
                let (s2, st2, id2) = (spin.clone(), state.clone(), id.clone());
                let sink = crate::index::ProgressSink(std::sync::Arc::new(move |p| {
                    let mut st = st2.lock().unwrap_or_else(|e| e.into_inner());
                    if st.take(p) {
                        s2.message(&progress_line(i + 1, total, &id2, &st));
                    }
                }));
                let options = crate::index::Options { progress: Some(sink), ..Default::default() };
                let mut failed = None;
                for s in registry::get_project(id).map(|p| p.sources).unwrap_or_default() {
                    if let Err(e) = crate::index::index_source(&store, id, &s.source_id, crate::index::Mode::Incremental, &options).await {
                        failed = Some(format!("{e:#}"));
                        break;
                    }
                }
                let line = match failed {
                    Some(e) => format!("[{}/{total}] {id} failed: {e}", i + 1),
                    None => format!("[{}/{total}] {id} — {} chunks indexed", i + 1, state.lock().unwrap_or_else(|e| e.into_inner()).chunks),
                };
                spin.stop(&line);
            }
        }
    }

    // ── Done ──
    let all = registry::list_projects();
    let lines: Vec<String> = if !registered_now.is_empty() {
        vec![
            format!("Setup complete — {} project{} registered.", all.len(), if all.len() == 1 { "" } else { "s" }),
            String::new(),
            "Next: restart your agent (Claude Code, Cursor, etc.), then ask it:".into(),
            format!("  \"How does <topic> work in {}?\"", all.first().map_or("<project>", |p| p.id.as_str())),
            String::new(),
            "Your agent will call scrybe automatically on relevant queries (no slash command needed).".into(),
            String::new(),
            "Tip: customize per-source ignore rules with `scrybe ignore`".into(),
            "     (private to your DATA_DIR — never committed).".into(),
            String::new(),
            "Troubleshoot: scrybe doctor".into(),
        ]
    } else {
        vec![
            if applied > 0 { "MCP config written. Now register a project to index:".into() } else { "No projects registered yet. Add one manually:".into() },
            String::new(),
            "  scrybe project add --id myrepo --desc \"My project\"".into(),
            "  scrybe source add -P myrepo -S primary \\".into(),
            "    --type code --root /absolute/path/to/repo".into(),
            "  scrybe index -P myrepo".into(),
            String::new(),
            "Then restart your agent and ask it a question.".into(),
            String::new(),
            "Tip: customize per-source ignore rules with `scrybe ignore`".into(),
            "     (private to your DATA_DIR — never committed).".into(),
            String::new(),
            "Troubleshoot: scrybe doctor".into(),
        ]
    };
    prompt::outro(&lines.join("\n"));
}

// ─── The MCP init tool ───────────────────────────────────────────────────────

fn arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str)
}

/// `resolveCodeSelection` and `resolveTextSelection`, sharing the per-slot rules.
fn resolve_slot(a: &Value, slot: &str, code: Option<&Selection>) -> Result<Selection, String> {
    let provider = match (slot, code) {
        ("text", Some(c)) => arg(a, "text_provider").unwrap_or(&c.provider).to_string(),
        _ => arg(a, "code_provider").unwrap_or("").to_string(),
    };
    let key = |k: &str| a.get(format!("{slot}_{k}")).filter(|v| !v.is_null());
    if let Some(f) = key("encoding_format") {
        if provider != "custom" {
            return Err(format!("{slot}_encoding_format is only valid for a custom provider"));
        }
        if f != "float" {
            return Err(format!("{slot}_encoding_format must be \"float\""));
        }
    }
    let model = arg(a, &format!("{slot}_model")).map(String::from);
    let api_key = arg(a, &format!("{slot}_api_key")).map(String::from);
    if provider == "local" {
        return Ok(Selection { provider, model: model.unwrap_or_else(|| "Xenova/multilingual-e5-small".into()), ..Default::default() });
    }
    if provider == "custom" {
        let Some(base) = arg(a, &format!("{slot}_base_url")).filter(|b| !b.is_empty()) else { return Err(format!("{slot}_base_url is required when {slot}_provider is 'custom'")) };
        let Some(model) = model.filter(|m| !m.is_empty()) else { return Err(format!("{slot}_model is required when {slot}_provider is 'custom'")) };
        return Ok(Selection { provider, api_key: api_key.unwrap_or_default(), model, base_url: Some(base.into()), dim: key("dim").and_then(Value::as_f64), float: key("encoding_format").is_some() });
    }
    let known = ["voyage", "openai", "local", "custom"];
    let pick_default = |profile: &str| {
        let all = models_of(&provider);
        all.iter().find(|m| m.2 == profile).or(all.first()).map(|m| m.0.to_string()).unwrap_or_default()
    };
    match code {
        None => {
            if !known.contains(&provider.as_str()) {
                return Err(format!("Unknown provider: \"{provider}\". Known providers: {}", known.join(", ")));
            }
            let Some(k) = api_key.filter(|k| !k.is_empty()) else { return Err(format!("code_api_key is required for provider \"{provider}\"")) };
            Ok(Selection { model: model.unwrap_or_else(|| pick_default("code")), provider, api_key: k, ..Default::default() })
        }
        Some(c) => {
            let same = provider == c.provider;
            let k = if same { api_key.unwrap_or_else(|| c.api_key.clone()) } else { api_key.unwrap_or_default() };
            if !same && k.is_empty() {
                return Err(format!("text_api_key is required when text_provider (\"{provider}\") differs from code_provider"));
            }
            if !known.contains(&provider.as_str()) {
                return Err(format!("Unknown text_provider: \"{provider}\""));
            }
            Ok(Selection { model: model.unwrap_or_else(|| pick_default("text")), provider, api_key: k, ..Default::default() })
        }
    }
}

/// `verifyIfApi`: None for the local provider, whose model loads inside the index job.
async fn verify_if_api(sel: &mut Selection) -> Option<Value> {
    if sel.provider == "local" {
        return None;
    }
    let base = if sel.provider == "custom" { sel.base_url.clone().unwrap_or_default() } else { presets::provider_base_url(&sel.provider).unwrap_or("").to_string() };
    let custom = sel.provider == "custom";
    let r = validate_provider(&base, &sel.model, &sel.api_key, custom).await;
    if r["ok"] == true && custom {
        let got = r["dimensions"].as_f64().unwrap_or(0.0);
        if let Some(d) = sel.dim.filter(|d| *d != got) {
            return Some(json!({ "ok": false, "errorType": "other", "message": format!("Provider returned {}d vectors, but the supplied dimensions are {}d. Check the model and encoding before changing dimensions.", got, crate::jsstr::js_number(d)) }));
        }
        sel.dim = Some(got);
        sel.float = true;
    }
    Some(r)
}

/// The MCP `init` tool. `submit` queues an incremental run of one source and gives its job id.
pub async fn init_tool(a: &Value, refuse: impl Fn() -> anyhow::Result<()>, submit: impl Fn(&str, &str) -> Option<String>) -> Value {
    match init_inner(a, refuse, submit).await {
        Ok(v) => v,
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

async fn init_inner(a: &Value, refuse: impl Fn() -> anyhow::Result<()>, submit: impl Fn(&str, &str) -> Option<String>) -> Result<Value, String> {
    let existing = presets::read_scrybe_config().map_err(|e| format!("{e:#}"))?;
    if let Some(cfg) = existing.filter(|_| !truthy(a.get("reconfigure"))) {
        let names: Vec<&str> = cfg["embedding_presets"].as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
        return Ok(json!({ "ok": true, "status": "already_configured", "message": format!("Scrybe is already configured (presets: {}). Pass reconfigure:true to overwrite the existing configuration.", names.join(", ")) }));
    }
    let mut code = resolve_slot(a, "code", None)?;
    let mut text = resolve_slot(a, "text", Some(&code))?;
    let rerank = match (arg(a, "rerank_provider").filter(|s| !s.is_empty()), arg(a, "rerank_model").filter(|s| !s.is_empty())) {
        (Some(p), Some(m)) => Some(Rerank { provider: p.into(), model: m.into() }),
        _ => None,
    };
    if let Some(v) = verify_if_api(&mut code).await {
        if v["ok"] != true {
            let why = v["message"].as_str().or(v["errorType"].as_str()).unwrap_or("undefined").to_string();
            return Ok(json!({ "ok": false, "status": "validation_failed", "validation": v, "message": format!("Code provider validation failed: {why}") }));
        }
    }
    let differs = text.provider != code.provider || text.model != code.model || text.api_key != code.api_key || text.provider == "custom";
    if differs {
        if let Some(v) = verify_if_api(&mut text).await {
            if v["ok"] != true {
                let why = v["message"].as_str().or(v["errorType"].as_str()).unwrap_or("undefined").to_string();
                return Ok(json!({ "ok": false, "status": "validation_failed", "validation": v, "message": format!("Text provider validation failed: {why}") }));
            }
        }
    }
    let dir = data_dir();
    let (cfg, env) = synthesize(&code, &text, rerank.as_ref(), &read_env_keys(&dir));
    presets::write_scrybe_config(&cfg).map_err(|e| format!("{e:#}"))?;
    if !env.is_empty() {
        write_env_file(&dir, &env).map_err(|e| e.to_string())?;
    }
    let projects = registry::list_projects();
    let note = if code.provider == "local" || text.provider == "local" { " The local embedding model will be downloaded during indexing — poll reindex_status to track download + index progress." } else { "" };
    if projects.is_empty() {
        return Ok(json!({ "ok": true, "status": "configured", "message": "Configuration written. No projects registered yet — add a project with add_project + add_source, then call reindex_project." }));
    }
    refuse().map_err(|e| format!("{e:#}"))?;
    let mut jobs: Vec<String> = vec![];
    let mut indexed: Vec<String> = vec![];
    for p in &projects {
        for s in &p.sources {
            if let Some(id) = submit(&p.id, &s.source_id) {
                jobs.push(id);
                if !indexed.contains(&p.id) {
                    indexed.push(p.id.clone());
                }
            }
        }
    }
    let mut out = json!({ "ok": true, "status": "configured" });
    if let Some(first) = jobs.first() {
        out["job_id"] = json!(first);
    }
    out["indexed_projects"] = json!(indexed);
    // Today's server words it this way even when no source was queued, job id and all.
    let first = jobs.first().map_or("undefined", String::as_str);
    out["message"] = json!(format!("Configuration written. Enqueued reindex for {} project(s). Poll reindex_status with job_id \"{first}\" to track progress.{note}", indexed.len()));
    Ok(out)
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// The MCP `doctor` tool: the report, optionally one section of it, and whether nothing failed.
pub async fn doctor_tool(store: &crate::store::Store, a: &Value) -> Value {
    let report = crate::doctor::run_doctor(store).await;
    let mut v = report.to_json();
    if let Some(section) = a.get("section").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let checks: Vec<Value> = v["checks"].as_array().cloned().unwrap_or_default().into_iter().filter(|c| c["section"] == section).collect();
        let count = |st: &str| checks.iter().filter(|c| c["status"] == st).count();
        v["summary"] = json!({ "ok": count("ok"), "warn": count("warn"), "fail": count("fail"), "skip": count("skip") });
        v["checks"] = json!(checks);
    }
    let healthy = v["summary"]["fail"] == 0;
    v["healthy"] = json!(healthy);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_line_matches_today() {
        // Expected lines from today's formatProgressLine and updateThroughput, run in Node on the same inputs.
        type Case<'a> = (usize, usize, &'a str, usize, Option<usize>, u64, Option<u64>, usize, &'a [(u64, u64)], &'a str);
        let long = "x".repeat(90);
        let cases: [Case; 8] = [
            (1, 1, "proj", 0, None, 0, None, 0, &[], "[1/1] proj — 0 chunks · estimating..."),
            (1, 2, "proj", 3, Some(10), 1000, Some(5000), 40, &[], "[1/2] proj — 30% · estimating..."),
            (2, 2, "p", 3, Some(10), 1000, Some(5000), 40, &[(2000, 500)], "[2/2] p — 30% · ~1s remaining"),
            (1, 1, "proj", 10, Some(10), 9000, Some(5000), 400, &[(2000, 500), (100, 3)], "[1/1] proj — 100% · estimating..."),
            (1, 1, "proj", 7, Some(9), 100, Some(10_000_000), 20, &[(2000, 500), (50000, 7000)], "[1/1] proj — 77% · ~33m 44s remaining"),
            (1, 1, &long, 1, Some(3), 10, Some(1000), 5, &[(100, 1000)], "[1/1] xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx…"),
            (1, 1, "proj", 1, Some(3), 10, Some(600_010), 5, &[(10000, 1000)], "[1/1] proj — 33% · ~1m 0s remaining"),
            (1, 1, "proj", 0, Some(0), 0, None, 12, &[(10, 1)], "[1/1] proj — 12 chunks · estimating..."),
        ];
        for (idx, total, id, fd, ft, bd, bt, ch, batches, want) in cases {
            let bps = batches.iter().fold(None, |p, &(b, ms)| Some(throughput(p, b, ms)));
            let s = LineState { files_done: fd, files_total: ft, bytes_done: bd, bytes_total: bt, chunks: ch, bytes_per_s: bps };
            assert_eq!(progress_line(idx, total, id, &s), want);
        }
    }

    #[test]
    fn progress_state_follows_the_indexer() {
        use crate::index::Progress;
        let mut s = LineState::default();
        assert!(!s.take(Progress::Start { files: 4, bytes: 8000 }));
        assert!(!s.take(Progress::Embed(10)));
        assert!(s.take(Progress::Batch { files: 1, chunks: 10, bytes: 2000, batch_bytes: 2000, batch_ms: 1000 }));
        assert_eq!(progress_line(1, 1, "p", &s), "[1/1] p — 25% · ~3s remaining");
        // A batch with no time keeps the last speed, as `if (r.batchBytes && r.batchDurationMs)` does.
        assert!(s.take(Progress::Batch { files: 2, chunks: 20, bytes: 4000, batch_bytes: 2000, batch_ms: 0 }));
        assert_eq!(s.bytes_per_s, Some(2000.0));
        // A source with no size total has no estimate.
        s.take(Progress::Start { files: 2, bytes: 0 });
        assert_eq!(progress_line(1, 1, "p", &s), "[1/1] p — 100% · estimating...");
    }

    fn sel(provider: &str, key: &str, model: &str) -> Selection {
        Selection { provider: provider.into(), api_key: key.into(), model: model.into(), ..Default::default() }
    }

    #[test]
    fn slugs_and_key_names_follow_the_host() {
        assert_eq!(slug_from_base_url("https://api.together.xyz/v1"), "together");
        assert_eq!(slug_from_base_url("http://localhost:8080/v1"), "localhost");
        assert_eq!(slug_from_base_url("http://127.0.0.1:9/v1"), "0");
        assert_eq!(slug_from_base_url("nope"), "custom");
        let taken: HashSet<String> = ["SCRYBE_CUSTOM_TOGETHER_API_KEY".to_string()].into();
        assert_eq!(custom_key_name("https://api.together.xyz/v1", &taken), "SCRYBE_CUSTOM_TOGETHER_2_API_KEY");
    }

    #[test]
    fn voyage_for_both_with_rerank_shares_one_key() {
        let (cfg, env) = synthesize(&sel("voyage", "k", "voyage-code-3"), &sel("voyage", "k", "voyage-3"), Some(&Rerank { provider: "voyage".into(), model: "rerank-2.5".into() }), &HashSet::new());
        assert_eq!(env, vec![("SCRYBE_VOYAGE_API_KEY".to_string(), "k".to_string())]);
        assert_eq!(
            serde_json::to_string(&cfg).unwrap(),
            r#"{"schema_version":1,"embedding_presets":{"voyage-code":{"provider":"voyage","model":"voyage-code-3","credentials":"${SCRYBE_VOYAGE_API_KEY}"},"voyage-text":{"provider":"voyage","model":"voyage-3","credentials":"${SCRYBE_VOYAGE_API_KEY}"}},"assignments":{"code_preset":"voyage-code","text_preset":"voyage-text","rerank_preset":"voyage-rerank"},"reranker_presets":{"voyage-rerank":{"model":"rerank-2.5","credentials_from":"voyage-code"}}}"#
        );
    }

    #[test]
    fn local_for_both_needs_no_key() {
        let (cfg, env) = synthesize(&sel("local", "", "Xenova/multilingual-e5-small"), &sel("local", "", "Xenova/multilingual-e5-small"), None, &HashSet::new());
        assert!(env.is_empty());
        assert_eq!(cfg["assignments"], json!({ "code_preset": "local-code", "text_preset": "local-text" }));
        assert_eq!(cfg["embedding_presets"]["local-code"], json!({ "provider": "local", "model": "Xenova/multilingual-e5-small" }));
    }

    #[test]
    fn env_file_keeps_comments_and_rewrites_keys_in_place() {
        let dir = std::env::temp_dir().join(format!("scrybe-envtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "# mine\nA=1\n\nB=2\n\n\n").unwrap();
        write_env_file(&dir, &[("B".into(), "3".into()), ("C".into(), "4".into()), ("D".into(), String::new())]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), "# mine\nA=1\n\nB=3\n\n\n\nC=4\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignore_file_merges_gitignore_and_skips_what_it_already_has() {
        let dir = std::env::temp_dir().join(format!("scrybe-ignoretest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".gitignore"), "# c\nnode_modules/  \n*.log\n").unwrap();
        let text = generate_scrybeignore(&dir).unwrap();
        assert!(text.starts_with("# Generated by scrybe init\n\n# From .gitignore\nnode_modules/\n*.log\n\n# Standard scrybe skips\ndist/\n"), "{text}");
        assert!(text.ends_with("*.generated.cs\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn languages_lead_by_half_again_or_are_mixed() {
        let dir = std::env::temp_dir().join(format!("scrybe-sniff-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for f in ["a.ts", "b.ts", "src/c.py", ".hidden"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        assert_eq!(sniff_language(&dir, 500), (Some("typescript".into()), 3));
        std::fs::write(dir.join("src/d.py"), "").unwrap();
        assert_eq!(sniff_language(&dir, 500).0.as_deref(), Some("mixed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_is_checked_as_strictly_as_today() {
        assert!(strict_base64("AAAAAA=="));
        assert!(!strict_base64("AAA"));
        assert!(!strict_base64("AA=A"));
    }
}
