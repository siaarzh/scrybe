//! Finding and editing the MCP client configs `scrybe init` offers to update. Mirrors
//! `src/onboarding/mcp-config.ts` and `createBackup` in `src/util/backup.ts`, byte for byte.
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub struct ConfigFile {
    pub kind: &'static str,
    pub path: PathBuf,
    pub exists: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Entry {
    pub command: String,
    pub args: Vec<Value>,
    pub env: Option<Value>,
}

pub struct Diff {
    pub file: ConfigFile,
    pub proposed: Entry,
    /// "add", "replace" or "skip".
    pub action: &'static str,
    pub diff: String,
}

/// `os.homedir()`.
pub fn home() -> PathBuf {
    crate::doctor::home_dir()
}

/// `vsCodeGlobalStorageDir`.
fn vscode_global_storage(home: &Path) -> PathBuf {
    if cfg!(windows) {
        let app = std::env::var_os("APPDATA").map_or_else(|| home.join("AppData").join("Roaming"), PathBuf::from);
        return app.join("Code").join("User").join("globalStorage");
    }
    if cfg!(target_os = "macos") {
        return home.join("Library").join("Application Support").join("Code").join("User").join("globalStorage");
    }
    std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("Code").join("User").join("globalStorage")
}

/// `detectMcpConfigs`: every client scrybe knows, installed or not.
pub fn detect() -> Vec<ConfigFile> {
    let h = home();
    let gs = vscode_global_storage(&h);
    let candidates = [
        ("claude-code", h.join(".claude.json")),
        ("cursor", h.join(".cursor").join("mcp.json")),
        ("codex", h.join(".codex").join("config.toml")),
        ("cline", gs.join("saoudrizwan.claude-dev").join("settings").join("cline_mcp_settings.json")),
        ("roo-code", gs.join("rooveterinaryinc.roo-cline").join("settings").join("mcp_settings.json")),
    ];
    candidates.into_iter().map(|(kind, path)| ConfigFile { kind, exists: path.exists(), path }).collect()
}

/// `proposeScrybeEntry({ binResolution: "npx" })`: the entry the npm package has always written.
pub fn proposed_entry() -> Entry {
    Entry { command: "npx".into(), args: vec![json!("-y"), json!("scrybe-cli@latest"), json!("mcp")], env: None }
}

fn read_entry(file: &ConfigFile) -> Option<Entry> {
    if !file.exists {
        return None;
    }
    if file.kind == "codex" {
        read_toml_entry(&file.path)
    } else {
        read_json_entry(&file.path)
    }
}

fn entry_json(e: &Entry) -> Value {
    let mut m = Map::new();
    m.insert("command".into(), json!(e.command));
    m.insert("args".into(), Value::Array(e.args.clone()));
    if let Some(env) = &e.env {
        m.insert("env".into(), env.clone());
    }
    Value::Object(m)
}

/// `computeDiff`.
pub fn compute_diff(file: ConfigFile, proposed: Entry) -> Diff {
    let existing = read_entry(&file);
    let toml = file.kind == "codex";
    let show = |e: &Entry| if toml { toml_body(e) } else { stringify(&entry_json(e)) };
    let proposed_str = show(&proposed);
    let (action, diff) = match &existing {
        None => ("add", if toml { format!("+ [mcp_servers.scrybe]\n{proposed_str}") } else { format!("+ \"scrybe\": {proposed_str}") }),
        Some(e) if show(e) == proposed_str => ("skip", if toml { format!("  [mcp_servers.scrybe]\n{proposed_str}  (no change)") } else { format!("  \"scrybe\": {proposed_str}  (no change)") }),
        Some(e) => {
            let old: Vec<String> = show(e).split('\n').map(|l| format!("- {l}")).collect();
            let new: Vec<String> = proposed_str.split('\n').map(|l| format!("+ {l}")).collect();
            ("replace", format!("{}\n{}", old.join("\n"), new.join("\n")))
        }
    };
    Diff { file, proposed, action, diff }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// `createBackup`: a copy at `<path>.scrybe-backup-<epoch seconds>`.
pub fn create_backup(path: &Path) -> std::io::Result<PathBuf> {
    let backup = PathBuf::from(format!("{}.scrybe-backup-{}", path.display(), now_ms() / 1000));
    std::fs::copy(path, &backup)?;
    Ok(backup)
}

/// `applyMcpMerge`.
pub fn apply(diff: &Diff) -> anyhow::Result<()> {
    if diff.action == "skip" {
        return Ok(());
    }
    let path = &diff.file.path;
    if let Some(dir) = path.parent() {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
        }
    }
    if path.exists() {
        create_backup(path)?;
    }
    if diff.file.kind == "codex" {
        apply_toml(path, &diff.proposed)
    } else {
        apply_json(path, &diff.proposed)
    }
}

/// Whether a client's config has a scrybe entry `uninstall` would take out.
pub fn names_scrybe(file: &ConfigFile) -> bool {
    read_entry(file).is_some()
}

/// `applyMcpRemove`.
pub fn remove(file: &ConfigFile) -> anyhow::Result<()> {
    if !file.path.exists() {
        eprintln!("[scrybe] applyMcpRemove: file no longer exists: {}", file.path.display());
        return Ok(());
    }
    create_backup(&file.path)?;
    let text = String::from_utf8_lossy(&std::fs::read(&file.path)?).into_owned();
    if file.kind == "codex" {
        return atomic_write(&file.path, &without_toml(&text));
    }
    let Ok(mut raw) = crate::jsstr::parse_json(&text) else { return Ok(()) };
    if let Some(Value::Object(servers)) = raw.get_mut("mcpServers") {
        servers.shift_remove("scrybe");
    }
    atomic_write(&file.path, &(stringify(&raw) + "\n"))
}

// ─── JSON (Claude Code, Cursor, Cline, Roo Code) ─────────────────────────────

fn read_json_entry(path: &Path) -> Option<Entry> {
    // Read as today's `readFileSync(path, "utf8")`: bad bytes become U+FFFD, the entry is still found.
    let raw = crate::jsstr::parse_json(&String::from_utf8_lossy(&std::fs::read(path).ok()?)).ok()?;
    let servers = raw.get("mcpServers")?;
    if !(servers.is_object() || servers.is_array()) {
        return None;
    }
    let e = servers.get("scrybe")?;
    let command = e.get("command")?.as_str()?.to_string();
    let args = e.get("args")?.as_array()?.clone();
    let env = e.get("env").filter(|v| v.is_object() || v.is_array()).cloned();
    Some(Entry { command, args, env })
}

/// `applyJsonMerge`: a file that doesn't parse is copied aside and replaced by one holding only scrybe.
fn apply_json(path: &Path, proposed: &Entry) -> anyhow::Result<()> {
    let mut raw = Value::Object(Map::new());
    if path.exists() {
        let bytes = std::fs::read(path)?;
        match crate::jsstr::parse_json(&String::from_utf8_lossy(&bytes)) {
            Ok(v) => raw = v,
            Err(_) => {
                std::fs::write(format!("{}.bak-{}", path.display(), now_ms()), &bytes)?;
            }
        }
    }
    match &mut raw {
        Value::Object(m) => {
            let usable = m.get("mcpServers").is_some_and(|s| s.is_object() || s.is_array());
            if !usable {
                m.insert("mcpServers".into(), Value::Object(Map::new()));
            }
            // A list here takes the key as a property that JSON.stringify never writes.
            if let Some(Value::Object(servers)) = m.get_mut("mcpServers") {
                servers.insert("scrybe".into(), entry_json(proposed));
            }
        }
        // Today's build sets a property on the list, which is lost when written.
        Value::Array(_) => {}
        Value::Null => anyhow::bail!("Cannot set properties of null (setting 'mcpServers')"),
        other => anyhow::bail!("Cannot create property 'mcpServers' on {} '{}'", crate::mcp::json_type_of(other), js_string(other)),
    }
    atomic_write(path, &(stringify(&raw) + "\n"))
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => crate::jsstr::js_number(n.as_f64().unwrap_or(0.0)),
        other => other.to_string(),
    }
}

/// `JSON.stringify(value, null, 2)`, numbers written as JavaScript writes them.
pub fn stringify(v: &Value) -> String {
    let mut s = String::new();
    write_json(v, 0, &mut s);
    s
}

fn write_json(v: &Value, depth: usize, s: &mut String) {
    let pad = |n: usize| "  ".repeat(n);
    match v {
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(0.0);
            s.push_str(&if f.is_finite() { js_number(f) } else { "null".into() });
        }
        Value::Array(a) if a.is_empty() => s.push_str("[]"),
        Value::Array(a) => {
            s.push_str("[\n");
            for (i, x) in a.iter().enumerate() {
                s.push_str(&pad(depth + 1));
                write_json(x, depth + 1, s);
                if i + 1 < a.len() {
                    s.push(',');
                }
                s.push('\n');
            }
            s.push_str(&pad(depth));
            s.push(']');
        }
        Value::Object(m) if m.is_empty() => s.push_str("{}"),
        Value::Object(m) => {
            s.push_str("{\n");
            let n = m.len();
            for (i, (k, x)) in m.iter().enumerate() {
                s.push_str(&pad(depth + 1));
                s.push_str(&serde_json::to_string(k).unwrap_or_default());
                s.push_str(": ");
                write_json(x, depth + 1, s);
                if i + 1 < n {
                    s.push(',');
                }
                s.push('\n');
            }
            s.push_str(&pad(depth));
            s.push('}');
        }
        other => s.push_str(&serde_json::to_string(other).unwrap_or_default()),
    }
}

/// `String(n)`, exact for integers of any size up to 1e21.
fn js_number(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e21 {
        if f.abs() < 9007199254740992.0 {
            return format!("{}", f as i64);
        }
        // The shortest digits that round-trip, padded with zeros, as JavaScript prints a big integer.
        let e = format!("{:e}", f.abs());
        let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
        let digits = mantissa.replace('.', "");
        let width = exp.parse::<usize>().unwrap_or(0) + 1;
        let sign = if f < 0.0 { "-" } else { "" };
        return format!("{sign}{digits:0<width$}");
    }
    crate::jsstr::js_number(f)
}

// ─── TOML (Codex) ────────────────────────────────────────────────────────────

const HEADER: &str = "[mcp_servers.scrybe]";

use crate::jsstr::is_js_space as js_space;

/// True when `s` starts with `\n\s*\[`.
fn next_table_at(s: &str) -> bool {
    s.strip_prefix('\n').is_some_and(|r| r.trim_start_matches(js_space).starts_with('['))
}

/// Where the scrybe table that starts at `from` ends: the lookahead `(?=\n\s*\[|$)`.
fn block_end_read(toml: &str, from: usize) -> usize {
    toml[from..].match_indices('\n').map(|(i, _)| from + i).find(|&i| next_table_at(&toml[i..])).unwrap_or(toml.len())
}

/// The same for replacing: `(?=\n\s*\[|\n*$)`.
fn block_end_replace(toml: &str, from: usize) -> usize {
    let tail = toml.trim_end_matches('\n').len().max(from);
    toml[from..].match_indices('\n').map(|(i, _)| from + i).find(|&i| i >= tail || next_table_at(&toml[i..])).unwrap_or(tail.min(toml.len()))
}

fn read_toml_entry(path: &Path) -> Option<Entry> {
    let toml = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
    let start = toml.find(HEADER)? + HEADER.len();
    let block = &toml[start..block_end_read(&toml, start)];
    let cmd = regex::Regex::new(r#"(?m)^\s*command\s*=\s*"([^"]*)"\s*$"#).ok()?.captures(block)?.get(1)?.as_str().to_string();
    let mut args = vec![];
    if let Some(list) = regex::Regex::new(r#"(?m)^\s*args\s*=\s*\[([^\]]*)\]\s*$"#).ok()?.captures(block).and_then(|c| c.get(1)) {
        let quoted = regex::Regex::new(r#""([^"]*)""#).ok()?;
        args = quoted.captures_iter(list.as_str()).map(|c| json!(c[1].to_string())).collect();
    }
    Some(Entry { command: cmd, args, env: None })
}

/// `serializeTomlEntry`.
fn toml_body(e: &Entry) -> String {
    let args: Vec<String> = e.args.iter().map(|a| format!("\"{}\"", js_string(a))).collect();
    format!("command = \"{}\"\nargs = [{}]", e.command, args.join(", "))
}

/// `applyTomlMerge`: replaces the scrybe table where it is, or appends one after a blank line.
fn apply_toml(path: &Path, proposed: &Entry) -> anyhow::Result<()> {
    let existing = if path.exists() { std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default() } else { String::new() };
    let block = format!("{HEADER}\n{}", toml_body(proposed));
    let updated = match existing.find(HEADER) {
        Some(at) => {
            let end = block_end_replace(&existing, at + HEADER.len());
            format!("{}{block}{}", &existing[..at], &existing[end..])
        }
        None => {
            let sep = if existing.is_empty() { "" } else { "\n\n" };
            format!("{}{sep}{block}\n", existing.trim_end_matches(js_space))
        }
    };
    atomic_write(path, &updated)
}

/// `applyTomlRemove`: the scrybe table and the blank lines before it go. A table below it, such as its `env`, stays.
fn without_toml(toml: &str) -> String {
    let Some(at) = toml.find(HEADER) else { return toml.into() };
    let left = format!("{}{}", toml[..at].trim_end_matches('\n'), &toml[block_end_replace(toml, at + HEADER.len())..]);
    let mut out = String::with_capacity(left.len());
    for c in left.chars() {
        if c != '\n' || !out.ends_with("\n\n") {
            out.push(c);
        }
    }
    out
}

/// `atomicWrite`: a uniquely named file beside the target, renamed over it.
fn atomic_write(path: &Path, content: &str) -> anyhow::Result<()> {
    let mut b = [0u8; 4];
    let _ = getrandom_bytes(&mut b);
    let tmp = PathBuf::from(format!("{}.tmp-{}", path.display(), b.iter().map(|x| format!("{x:02x}")).collect::<String>()));
    std::fs::write(&tmp, content)?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path)?;
    }
    Ok(())
}

fn getrandom_bytes(b: &mut [u8]) -> std::io::Result<()> {
    let seed = now_ms() ^ (std::process::id() as u128) << 32;
    for (i, x) in b.iter_mut().enumerate() {
        *x = (seed >> (i * 8)) as u8 ^ (seed >> (i * 8 + 40)) as u8;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_with_bad_bytes_still_shows_its_entry() {
        let dir = std::env::temp_dir().join(format!("scrybe-mcpcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("c.json");
        let mut bytes = br#"{"note":"x"#.to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice(br#"","mcpServers":{"scrybe":{"command":"npx","args":["-y"]}}}"#);
        std::fs::write(&json, &bytes).unwrap();
        assert_eq!(read_json_entry(&json).map(|e| e.command), Some("npx".to_string()));
        let toml = dir.join("c.toml");
        let mut bytes = b"# \xff\n".to_vec();
        bytes.extend_from_slice(format!("{HEADER}\ncommand = \"npx\"\n").as_bytes());
        std::fs::write(&toml, &bytes).unwrap();
        assert_eq!(read_toml_entry(&toml).map(|e| e.command), Some("npx".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_is_written_as_javascript_writes_it() {
        let v: Value = serde_json::from_str(r#"{"a":1.0,"b":[],"c":{},"d":[1,"x"],"e":12345678901234567890,"f":0.1}"#).unwrap();
        assert_eq!(stringify(&v), "{\n  \"a\": 1,\n  \"b\": [],\n  \"c\": {},\n  \"d\": [\n    1,\n    \"x\"\n  ],\n  \"e\": 12345678901234567000,\n  \"f\": 0.1\n}");
    }

    #[test]
    fn the_scrybe_table_ends_at_the_next_table_or_the_trailing_newlines() {
        let t = "[a]\nx = 1\n\n[mcp_servers.scrybe]\ncommand = \"old\"\n\n  [b]\ny = 2\n";
        let at = t.find(HEADER).unwrap() + HEADER.len();
        assert_eq!(&t[at..block_end_replace(t, at)], "\ncommand = \"old\"");
        let u = "[mcp_servers.scrybe]\ncommand = \"old\"\n\n";
        assert_eq!(&u[HEADER.len()..block_end_replace(u, HEADER.len())], "\ncommand = \"old\"");
        assert_eq!(block_end_read(u, HEADER.len()), u.len());
    }
}
