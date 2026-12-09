//! The starter `config.json` on a fresh data dir: what the TypeScript build's start-up migrations leave
//! there (`addRerankKeyIfMissing`, `synthesizeMigrationConfig` and the voyage text upgrade in
//! `src/migrations.ts`), with the same stderr lines. The e5 template and token-limit steps change nothing
//! on what is synthesized here, so they are not repeated.
use crate::jsstr::js_trim;
use serde_json::{json, Map, Value};
use std::path::Path;

/// `parseEnvContent`: later lines win, and a key needs a non-empty value.
fn parse_env(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for raw in text.split('\n') {
        let t = js_trim(raw);
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(eq) = t.find('=') else { continue };
        if eq == 0 {
            continue;
        }
        let (k, v) = (js_trim(&t[..eq]), js_trim(&t[eq + 1..]));
        if k.is_empty() || v.is_empty() {
            continue;
        }
        out.retain(|(key, _)| key != k);
        out.push((k.to_string(), v.to_string()));
    }
    out
}

fn get<'a>(vars: &'a [(String, String)], key: &str) -> Option<&'a str> {
    vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `process.env[key]`, unset and empty told apart.
fn os_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// `parseInt(s, 10)` as JSON: NaN serializes as `null`.
fn parse_int(s: &str) -> Value {
    match crate::jsstr::parse_int(s) {
        Some(n) if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 => json!(n as i64),
        Some(n) => json!(n),
        None => Value::Null,
    }
}

/// The provider a base URL names, as `new URL(url).hostname` decides it.
fn provider_of(url: &str) -> &'static str {
    match reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).as_deref() {
        Some("api.voyageai.com") => "voyage",
        Some("api.openai.com") => "openai",
        Some("api.mistral.ai") => "mistral",
        _ => "custom",
    }
}

fn local_default() -> Value {
    json!({
        "provider": "local",
        "model": "Xenova/multilingual-e5-small",
        "prompt_template": { "query": "query: ", "passage": "passage: " },
        "max_input_tokens": 512
    })
}

/// `synthesizeMigrationConfig`.
pub fn synthesize(vars: &[(String, String)], rerank_enabled: bool) -> Value {
    let v = |k: &str| get(vars, k);
    let (code_key, code_url, code_model, code_dims) = (
        v("SCRYBE_CODE_EMBEDDING_API_KEY"),
        v("SCRYBE_CODE_EMBEDDING_BASE_URL"),
        v("SCRYBE_CODE_EMBEDDING_MODEL"),
        v("SCRYBE_CODE_EMBEDDING_DIMENSIONS"),
    );
    let (text_key, text_url, text_model, text_dims) = (
        v("SCRYBE_KNOWLEDGE_EMBEDDING_API_KEY"),
        v("SCRYBE_KNOWLEDGE_EMBEDDING_BASE_URL"),
        v("SCRYBE_KNOWLEDGE_EMBEDDING_MODEL"),
        v("SCRYBE_KNOWLEDGE_EMBEDDING_DIMENSIONS"),
    );
    let has_code = code_key.is_some() || code_url.is_some() || code_model.is_some();
    let has_text = text_key.is_some() || text_url.is_some() || text_model.is_some();

    let mut presets = Map::new();
    let code_name = if has_code {
        let provider = code_url.map(provider_of).unwrap_or("custom");
        let default_model = if provider == "voyage" { "voyage-code-3" } else { "text-embedding-3-small" };
        let mut p = Map::new();
        p.insert("provider".into(), json!(provider));
        p.insert("model".into(), json!(code_model.unwrap_or(default_model)));
        p.insert("credentials".into(), json!("${SCRYBE_CODE_EMBEDDING_API_KEY}"));
        if provider == "custom" {
            if let Some(url) = code_url {
                p.insert("base_url".into(), json!(url));
                p.insert("encoding_format".into(), json!("float"));
            }
        }
        if let Some(d) = code_dims {
            p.insert("dim".into(), parse_int(d));
        }
        presets.insert("migrated-code".into(), Value::Object(p));
        "migrated-code"
    } else {
        presets.insert("local-default-code".into(), local_default());
        "local-default-code"
    };

    let text_name = if has_text {
        let effective = text_url.or(code_url);
        let provider = effective.map(provider_of).unwrap_or("custom");
        let default_model = if provider == "voyage" { "voyage-4" } else { "text-embedding-3-small" };
        let mut p = Map::new();
        p.insert("provider".into(), json!(provider));
        p.insert("model".into(), json!(text_model.unwrap_or(default_model)));
        p.insert("credentials".into(), json!("${SCRYBE_KNOWLEDGE_EMBEDDING_API_KEY}"));
        if provider == "custom" {
            if let Some(url) = effective {
                p.insert("base_url".into(), json!(url));
                p.insert("encoding_format".into(), json!("float"));
            }
        }
        if let Some(d) = text_dims {
            p.insert("dim".into(), parse_int(d));
        }
        presets.insert("migrated-text".into(), Value::Object(p));
        "migrated-text"
    } else {
        presets.insert("local-default-text".into(), local_default());
        "local-default-text"
    };

    let mut assignments = Map::new();
    assignments.insert("code_preset".into(), json!(code_name));
    assignments.insert("text_preset".into(), json!(text_name));
    let mut cfg = Map::new();
    cfg.insert("schema_version".into(), json!(1));
    cfg.insert("embedding_presets".into(), Value::Object(presets.clone()));
    // Only voyage has rerank models in the catalog; the first listed is the default.
    let code_provider = presets.get(code_name).and_then(|p| p["provider"].as_str()).unwrap_or("");
    if rerank_enabled && has_code && code_provider == "voyage" {
        assignments.insert("rerank_preset".into(), json!("migrated-rerank"));
        cfg.insert("assignments".into(), Value::Object(assignments));
        cfg.insert("reranker_presets".into(), json!({ "migrated-rerank": { "model": "rerank-2.5", "credentials_from": code_name } }));
    } else {
        cfg.insert("assignments".into(), Value::Object(assignments));
    }
    Value::Object(cfg)
}

/// `addRerankKeyIfMissing`: copy the code embedding key into `SCRYBE_RERANK_API_KEY` in `.env` when
/// rerank is on and no rerank key exists. Its own parser keeps empty values, unlike `parseEnvContent`.
fn add_rerank_key(env_path: &Path) {
    let content = match std::fs::read(env_path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return,
    };
    let mut present: Vec<(String, String)> = Vec::new();
    for line in content.split('\n') {
        let t = js_trim(line);
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(eq) = t.find('=') else { continue };
        let (k, v) = (js_trim(&t[..eq]), js_trim(&t[eq + 1..]));
        if !k.is_empty() {
            present.retain(|(key, _)| key != k);
            present.push((k.to_string(), v.to_string()));
        }
    }
    let file = |k: &str| present.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    let rerank_on = file("SCRYBE_RERANK").as_deref() == Some("true") || os_env("SCRYBE_RERANK").as_deref() == Some("true");
    let key = file("SCRYBE_CODE_EMBEDDING_API_KEY").or_else(|| os_env("SCRYBE_CODE_EMBEDDING_API_KEY")).unwrap_or_default();
    let already = file("SCRYBE_RERANK_API_KEY").is_some() || os_env("SCRYBE_RERANK_API_KEY").is_some_and(|v| !v.is_empty());
    if !rerank_on || key.is_empty() || already {
        return;
    }
    let line = format!("SCRYBE_RERANK_API_KEY={key}");
    let new = if content.is_empty() {
        format!("{line}\n")
    } else if content.ends_with('\n') {
        format!("{content}{line}\n")
    } else {
        format!("{content}\n{line}\n")
    };
    match std::fs::write(env_path, new) {
        Ok(()) => {
            eprintln!("[scrybe] migration: copied SCRYBE_CODE_EMBEDDING_API_KEY into SCRYBE_RERANK_API_KEY (rerank reuse compatibility)");
            if os_env("SCRYBE_RERANK_API_KEY").is_none() {
                // Safe: runs at start, before any thread is spawned.
                unsafe { std::env::set_var("SCRYBE_RERANK_API_KEY", &key) };
            }
        }
        Err(e) => eprintln!("[scrybe] migration: could not write SCRYBE_RERANK_API_KEY to .env: Error: {e}"),
    }
}

/// Write the starter `config.json` into a fresh dir that has none. Failures are reported, never fatal.
pub fn ensure_config(dir: &Path) {
    let env_path = dir.join(".env");
    add_rerank_key(&env_path);
    let path = dir.join("config.json");
    if path.exists() {
        return;
    }
    let vars = std::fs::read(&env_path).map(|b| parse_env(&String::from_utf8_lossy(&b))).unwrap_or_default();
    let rerank_on = get(&vars, "SCRYBE_RERANK") == Some("true") || os_env("SCRYBE_RERANK").as_deref() == Some("true");
    let mut cfg = synthesize(&vars, rerank_on);
    if write(&path, &cfg).is_err() {
        return;
    }
    eprintln!("[scrybe] migration: synthesized starter config.json from existing env vars. Run 'scrybe model show' to review, or 'scrybe init' to reconfigure.");
    let text = cfg["assignments"]["text_preset"].as_str().unwrap_or("").to_string();
    if let Some(p) = cfg["embedding_presets"].get_mut(&text) {
        if p["model"] == "voyage-3" {
            p["model"] = json!("voyage-4");
            if write(&path, &cfg).is_ok() {
                eprintln!("[scrybe] migration: upgraded text embedding preset from voyage-3 to voyage-4. Run 'scrybe model switch --source-type text' to reindex knowledge sources.");
            }
        }
    }
}

/// `writeScrybeConfig`: two-space JSON and a final newline.
fn write(path: &Path, cfg: &Value) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(cfg).expect("JSON value serializes") + "\n")?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn nothing_set_gives_two_local_presets() {
        let cfg = synthesize(&[], false);
        assert_eq!(cfg["assignments"], json!({ "code_preset": "local-default-code", "text_preset": "local-default-text" }));
        assert_eq!(cfg["embedding_presets"]["local-default-code"], local_default());
        assert_eq!(cfg.as_object().unwrap().keys().collect::<Vec<_>>(), ["schema_version", "embedding_presets", "assignments"]);
    }

    #[test]
    fn a_voyage_code_url_with_rerank_on_adds_the_rerank_preset_last() {
        let cfg = synthesize(&vars(&[("SCRYBE_CODE_EMBEDDING_BASE_URL", "https://api.voyageai.com/v1"), ("SCRYBE_CODE_EMBEDDING_API_KEY", "k")]), true);
        assert_eq!(cfg["embedding_presets"]["migrated-code"], json!({ "provider": "voyage", "model": "voyage-code-3", "credentials": "${SCRYBE_CODE_EMBEDDING_API_KEY}" }));
        assert_eq!(cfg["assignments"]["rerank_preset"], "migrated-rerank");
        assert_eq!(cfg.as_object().unwrap().keys().last().unwrap(), "reranker_presets");
        assert!(cfg["embedding_presets"].get("local-default-text").is_some());
    }

    #[test]
    fn a_custom_url_keeps_the_url_and_dims_parse_like_parse_int() {
        let cfg = synthesize(&vars(&[("SCRYBE_CODE_EMBEDDING_BASE_URL", "http://127.0.0.1:9/v1"), ("SCRYBE_CODE_EMBEDDING_DIMENSIONS", "768px")]), false);
        assert_eq!(cfg["embedding_presets"]["migrated-code"]["base_url"], "http://127.0.0.1:9/v1");
        assert_eq!(cfg["embedding_presets"]["migrated-code"]["dim"], 768);
        assert_eq!(parse_int("abc"), Value::Null);
        assert_eq!(parse_int(" -12"), json!(-12));
    }

    #[test]
    fn env_parsing_skips_empty_values_and_later_lines_win() {
        let v = parse_env("A=1\n# c\nB=\n=x\nA= 2 \n");
        assert_eq!(v, vars(&[("A", "2")]));
    }
}
