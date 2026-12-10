//! `doctor`. Mirrors `runDoctor` in `src/onboarding/doctor.ts`, with `validate-provider.ts`, `mcp-config.ts`,
//! `windows-av.ts` and `windows-reserved-ports.ts`, and the command's action and `printDoctorReport` in `src/cli.ts`.
//! Read-only: it never removes a pidfile, stops a process, downloads a model or starts a server.
use crate::config::{self, data_dir, VERSION};
use crate::jsstr::{js_number, js_slice, parse_int};
use crate::store::{db_path, Store};
use crate::{embed, ops, presets, registry, source_add};
use clap::Args;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct DoctorArgs {
    /// Output as JSON (schema v1)
    #[arg(long)]
    json: bool,
    /// Exit code 1 on warnings as well as failures
    #[arg(long)]
    strict: bool,
    /// Scan for corrupt indices and interactively rebuild them
    #[arg(long)]
    repair: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
            Status::Skip => "skip",
        }
    }
}

/// `CheckResult`.
#[derive(Debug)]
pub struct Check {
    pub id: String,
    section: String,
    title: String,
    pub status: Status,
    pub message: String,
    remedy: Option<String>,
    data: Option<Value>,
}

impl Check {
    fn new(status: Status, id: impl Into<String>, section: &str, title: impl Into<String>, message: impl Into<String>) -> Self {
        Check { id: id.into(), section: section.to_string(), title: title.into(), status, message: message.into(), remedy: None, data: None }
    }
    fn remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = Some(remedy.into());
        self
    }
    fn data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("section".into(), json!(self.section));
        m.insert("title".into(), json!(self.title));
        m.insert("status".into(), json!(self.status.as_str()));
        m.insert("message".into(), json!(self.message));
        if let Some(r) = &self.remedy {
            m.insert("remedy".into(), json!(r));
        }
        if let Some(d) = &self.data {
            m.insert("data".into(), d.clone());
        }
        Value::Object(m)
    }
}

fn ok(id: impl Into<String>, section: &str, title: impl Into<String>, message: impl Into<String>) -> Check {
    Check::new(Status::Ok, id, section, title, message)
}
fn warn(id: impl Into<String>, section: &str, title: impl Into<String>, message: impl Into<String>) -> Check {
    Check::new(Status::Warn, id, section, title, message)
}
fn fail(id: impl Into<String>, section: &str, title: impl Into<String>, message: impl Into<String>) -> Check {
    Check::new(Status::Fail, id, section, title, message)
}
fn skip(id: impl Into<String>, section: &str, title: impl Into<String>, message: impl Into<String>) -> Check {
    Check::new(Status::Skip, id, section, title, message)
}

const SEC_ENV: &str = "Environment";
const SEC_PROV: &str = "Embedding Provider";
const SEC_DATA: &str = "Data Integrity";
const SEC_TICKET: &str = "Ticket Sources";
const SEC_DAEMON: &str = "Daemon";
const SEC_MCP: &str = "MCP Configuration";
const SEC_CFG: &str = "Config";

/// `String(v)` in a template literal.
fn js_text(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.as_f64().map_or_else(|| n.to_string(), js_number),
        Some(Value::Array(a)) => crate::jsstr::js_join(a),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// JavaScript truthiness.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// `a === b` for JSON values.
fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => false,
        _ => a == b,
    }
}

/// `!process.env[name]`: unset and empty alike.
fn env_missing(name: &str) -> bool {
    std::env::var(name).map_or(true, |v| v.is_empty())
}

#[cfg(unix)]
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: a plain access(2) on a NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn writable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
}

/// What `readdirSync(dir, { recursive: true })` plus `statSync(...).size` adds up to.
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| {
            let own = std::fs::metadata(e.path()).map_or(0, |m| m.len());
            own + if e.file_type().is_ok_and(|t| t.is_dir()) { dir_size(&e.path()) } else { 0 }
        })
        .sum()
}

/// A command's stdout, or None when it can't run, fails or outlasts `timeout`.
fn run_quiet(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let end = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let buf = reader.join().ok()?;
    status.success().then(|| String::from_utf8_lossy(&buf).into_owned())
}

/// `os.homedir()`.
pub(crate) fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    PathBuf::from(std::env::var(var).unwrap_or_default())
}

// ─── Environment ─────────────────────────────────────────────────────────────

/// The onnxruntime library this binary loads at run time, when it loads one at all.
fn runtime_library() -> Option<PathBuf> {
    if !cfg!(feature = "ort-dynamic") {
        return None;
    }
    if let Some(p) = std::env::var_os("ORT_DYLIB_PATH") {
        return Some(PathBuf::from(p));
    }
    let name = if cfg!(windows) { "onnxruntime.dll" } else if cfg!(target_os = "macos") { "libonnxruntime.dylib" } else { "libonnxruntime.so" };
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(name))
}

/// `env.install_integrity`: the native build has no node_modules; what it needs beside itself is onnxruntime.
fn install_integrity() -> Check {
    let title = "Install integrity";
    let Some(lib) = runtime_library() else {
        return ok("env.install_integrity", SEC_ENV, title, "Native binary — onnxruntime is built in");
    };
    if lib.is_file() {
        return ok("env.install_integrity", SEC_ENV, title, format!("Native binary and onnxruntime library present ({})", lib.display()));
    }
    let shown = lib.to_string_lossy().into_owned();
    warn("env.install_integrity", SEC_ENV, title, format!("onnxruntime library missing: {shown} — local embedding will fail"))
        .remedy("Reinstall scrybe (npm install -g scrybe-cli), or set ORT_DYLIB_PATH to an onnxruntime library")
        .data(json!({ "missing": [shown] }))
}

fn data_dir_check(dir: &Path) -> Check {
    let shown = dir.to_string_lossy().into_owned();
    if !dir.exists() {
        return fail("env.data_dir", SEC_ENV, "DATA_DIR exists", format!("Missing: {shown}")).remedy("Run any scrybe command to initialise the data directory.");
    }
    if !writable(dir) {
        return fail("env.data_dir", SEC_ENV, "DATA_DIR writable", format!("Not writable: {shown}")).remedy(format!("Check file system permissions on {shown}"));
    }
    let size = ops::fmt_size(dir_size(dir));
    ok("env.data_dir", SEC_ENV, "DATA_DIR", format!("{shown} ({size})")).data(json!({ "path": shown, "size": size }))
}

/// `env.npm_prefix_writable`: the native build is installed and upgraded through npm too.
fn npm_prefix_check() -> Check {
    let title = "npm global prefix writable";
    if cfg!(windows) {
        return skip("env.npm_prefix_writable", SEC_ENV, title, "Windows — check not applicable");
    }
    // The flags keep npm from writing a debug log and an update stamp under the user's home.
    let Some(prefix) = run_quiet("npm", &["config", "get", "prefix", "--logs-max=0", "--update-notifier=false"], Duration::from_secs(2)).map(|s| s.trim().to_string()) else {
        return skip("env.npm_prefix_writable", SEC_ENV, title, "npm not found on PATH — check skipped");
    };
    let modules = Path::new(&prefix).join("lib").join("node_modules");
    let shown = modules.to_string_lossy();
    if writable(&modules) {
        return ok("env.npm_prefix_writable", SEC_ENV, title, format!("{shown} is writable")).data(json!({ "prefix": prefix }));
    }
    warn("env.npm_prefix_writable", SEC_ENV, title, format!("{shown} is not writable by your user — future `npm install -g` upgrades will fail with EACCES"))
        .remedy(format!(
            "npm's global install dir {shown} is not writable by your user.\nFuture `npm install -g` upgrades will fail with EACCES.\n\nFix:\n  mkdir -p ~/.npm-global\n  npm config set prefix ~/.npm-global\n  echo 'export PATH=~/.npm-global/bin:$PATH' >> ~/.bashrc\n  source ~/.bashrc"
        ))
        .data(json!({ "prefix": prefix }))
}

// ─── Windows: antivirus and reserved ports ───────────────────────────────────

const AV_README_ANCHOR: &str = "#windows-av";

fn run_ps(command: &str) -> Option<String> {
    run_quiet("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", command], Duration::from_secs(2)).map(|s| s.trim().to_string())
}

fn ps_json(command: &str) -> Option<Value> {
    run_ps(command).filter(|s| !s.is_empty()).and_then(|s| serde_json::from_str(&s).ok())
}

/// `detectWindowsAv` plus the rows `runDoctor` makes of it.
fn windows_av_checks(dir: &Path, checks: &mut Vec<Check>) {
    const DEFENDER_GUID: &str = "{d68ddc3a-831f-4fae-9e44-da132c1acf46}";
    let data_dir = dir.to_string_lossy().into_owned();
    let Some(parsed) = ps_json("Get-CimInstance -Namespace root/SecurityCenter2 -ClassName AntiVirusProduct | Select-Object displayName, productState, pathToSignedReportingExe | ConvertTo-Json -Compress -Depth 3") else {
        checks.push(skip("env.windows_av.defender", SEC_ENV, "Windows AV", "PowerShell timed out — AV check skipped"));
        return;
    };
    let products: Vec<Value> = match parsed {
        Value::Array(a) => a,
        one => vec![one],
    };
    let products: Vec<(String, u64)> = products.iter().filter_map(|p| Some((p["displayName"].as_str()?.to_lowercase(), p["productState"].as_u64().unwrap_or(0)))).collect();
    let is_defender = |name: &str| name.contains("windows defender") || name.contains(DEFENDER_GUID);
    let mbam_detected = products.iter().any(|(n, _)| n.contains("malwarebytes"));
    let Some(status) = ps_json("(Get-MpComputerStatus | Select-Object AMRunningMode, RealTimeProtectionEnabled, IsTamperProtected) | ConvertTo-Json -Compress").filter(Value::is_object) else {
        checks.push(skip("env.windows_av.defender", SEC_ENV, "Windows AV", "Defender service not installed — AV check skipped"));
        return;
    };
    let running_mode = status["AMRunningMode"].as_str().unwrap_or("Unknown").to_string();
    let real_time = truthy(status.get("RealTimeProtectionEnabled"));
    let active = matches!(running_mode.as_str(), "Normal" | "Passive" | "EDR Block Mode" | "SxS Passive Mode");
    let mut exclusions: Vec<String> = vec![];
    if active {
        if let Some(prefs) = ps_json("(Get-MpPreference | Select-Object ExclusionPath, ExclusionProcess) | ConvertTo-Json -Compress") {
            exclusions = match &prefs["ExclusionPath"] {
                Value::Array(a) => a.iter().filter_map(|p| p.as_str().map(String::from)).collect(),
                Value::String(s) => vec![s.clone()],
                _ => vec![],
            };
        }
    }
    let lower = data_dir.to_lowercase();
    let excluded = exclusions.iter().any(|e| {
        let e = e.to_lowercase();
        lower == e || lower.starts_with(&format!("{e}\\")) || lower.starts_with(&format!("{e}/"))
    });
    let other_active = products.iter().filter(|(n, _)| !is_defender(n)).any(|(_, state)| state & 0x1000 != 0);
    let no_active_av = !active && !other_active;
    let mut av_warn = false;
    if active {
        let data = json!({ "running_mode": running_mode, "real_time_enabled": real_time, "exclusion_count": exclusions.len(), "data_dir_excluded": excluded });
        if excluded {
            checks.push(ok("env.windows_av.defender", SEC_ENV, "Windows Defender", format!("Active ({running_mode}), real-time on, exclusions: {}", exclusions.len())).data(data));
        } else {
            av_warn = true;
            checks.push(
                warn("env.windows_av.defender", SEC_ENV, "Windows Defender", format!("Active ({running_mode}), DATA_DIR not in exclusion list — real-time scanning may slow indexing"))
                    .remedy(format!("Run in elevated PowerShell to exclude DATA_DIR:\n  Add-MpPreference -ExclusionPath \"{data_dir}\"\nTo rollback:\n  Remove-MpPreference -ExclusionPath \"{data_dir}\"\nSee README {AV_README_ANCHOR} for details."))
                    .data(data),
            );
        }
    } else {
        checks.push(skip("env.windows_av.defender", SEC_ENV, "Windows Defender", format!("Defender in mode \"{running_mode}\" — not actively scanning")));
    }
    if mbam_detected {
        if std::env::var("SCRYBE_DOCTOR_AV_MBAM_VERIFIED").as_deref() == Ok("1") {
            checks.push(ok("env.windows_av.mbam", SEC_ENV, "Malwarebytes", "Detected — SCRYBE_DOCTOR_AV_MBAM_VERIFIED=1 (user confirmed allow-list configured)").data(json!({ "mbam_verified": true })));
        } else {
            av_warn = true;
            checks.push(
                warn("env.windows_av.mbam", SEC_ENV, "Malwarebytes", "Malwarebytes detected — DATA_DIR may be scanned in real time (no API to verify allow-list)")
                    .remedy(format!("Add DATA_DIR to Malwarebytes allow list:\n  Open Malwarebytes → Settings → Allow List → Add → Allow a Folder → {data_dir}\nOnce configured, set SCRYBE_DOCTOR_AV_MBAM_VERIFIED=1 to suppress this warning.\nSee README {AV_README_ANCHOR} for details."))
                    .data(json!({ "mbam_verified": false })),
            );
        }
    } else {
        checks.push(skip("env.windows_av.mbam", SEC_ENV, "Malwarebytes", "Not detected"));
    }
    if no_active_av {
        checks.push(ok("env.windows_av.no_active_av", SEC_ENV, "Windows AV", "No real-time AV detected — DATA_DIR scanning not a concern").data(json!({ "defender_mode": running_mode })));
    }
    if av_warn {
        checks.push(ok("env.windows_av.repos_tip", SEC_ENV, "AV tip — indexed repos", format!("Indexed repo paths can also be slowed by AV on `git status`. See README {AV_README_ANCHOR} for the trade-off if shell-open feels slow.")));
    }
}

/// `parseExcludedPortRanges`.
fn parse_port_ranges(raw: &str) -> Vec<(u64, u64)> {
    let Ok(re) = regex::Regex::new(r"^(\d+)\s+(\d+)(?:\s+\*)?$") else { return vec![] };
    raw.split('\n')
        .filter_map(|l| {
            let c = re.captures(l.trim())?;
            let (s, e) = (c[1].parse::<u64>().ok()?, c[2].parse::<u64>().ok()?);
            (s <= e).then_some((s, e))
        })
        .collect()
}

/// `evaluateReservedPortCheck`.
fn evaluate_reserved_ports(port_env: Option<&str>, pidfile_port: Option<i64>, default_port: u64, ranges: &[(u64, u64)]) -> Check {
    let id = "env.reserved_ports";
    let title = "Reserved TCP port ranges";
    let find = |port: u64| ranges.iter().find(|(s, e)| port >= *s && port <= *e).copied();
    let clear = || ok(id, SEC_ENV, title, "Daemon's candidate ports are clear of reserved ranges");
    let netsh = "Run `netsh interface ipv4 show excludedportrange protocol=tcp` to see the reserved ranges, ";
    if let Some(raw) = port_env {
        let port = parse_int(raw);
        if port == Some(0.0) {
            return ok(id, SEC_ENV, title, "SCRYBE_DAEMON_PORT is set to 0 — the daemon binds an OS-assigned port, so no reserved-range check applies");
        }
        let Some(port) = port.filter(|p| p.fract() == 0.0 && (1.0..=65535.0).contains(p)).map(|p| p as u64) else {
            return warn(id, SEC_ENV, title, format!("SCRYBE_DAEMON_PORT is set to \"{raw}\", which is not a valid port — the daemon will FAIL to start"))
                .remedy("Set SCRYBE_DAEMON_PORT to an integer from 1 to 65535, or unset it to let the daemon pick a port itself.");
        };
        if let Some((s, e)) = find(port) {
            return warn(id, SEC_ENV, title, format!("Port {port} (from SCRYBE_DAEMON_PORT) falls inside a reserved range ({s}-{e}) — the daemon will FAIL to start, there is no fallback on this path"))
                .remedy(format!("{netsh}then pick a port outside them or unset SCRYBE_DAEMON_PORT."));
        }
        return clear();
    }
    let candidates = pidfile_port.filter(|p| *p > 0).map(|p| p as u64).into_iter().chain([default_port]);
    for port in candidates {
        if let Some((s, e)) = find(port) {
            return warn(id, SEC_ENV, title, format!("Port {port} falls inside a reserved range ({s}-{e}) — the daemon will bind a different port instead")).remedy(format!("{netsh}then pick a port outside them."));
        }
    }
    clear()
}

fn reserved_ports_check() -> Check {
    let Some(raw) = run_quiet("netsh", &["interface", "ipv4", "show", "excludedportrange", "protocol=tcp"], Duration::from_secs(2)) else {
        return skip("env.reserved_ports", SEC_ENV, "Reserved TCP port ranges", "netsh unavailable or timed out — reserved-port check skipped");
    };
    let ranges = parse_port_ranges(&raw);
    let table = regex::Regex::new(r"(?i)Start Port\s+End Port").is_ok_and(|r| r.is_match(&raw)) || regex::Regex::new(r"-{4,}\s+-{4,}").is_ok_and(|r| r.is_match(&raw));
    if ranges.is_empty() && !table {
        return skip("env.reserved_ports", SEC_ENV, "Reserved TCP port ranges", "netsh output did not parse — reserved-port check skipped");
    }
    let port_env = std::env::var("SCRYBE_DAEMON_PORT").ok();
    evaluate_reserved_ports(port_env.as_deref(), read_pidfile().and_then(|p| p["port"].as_i64()), 58451, &ranges)
}

// ─── Embedding provider ──────────────────────────────────────────────────────

/// What `runDoctor` checks the code slot with.
struct Embedding {
    local: bool,
    model: String,
    dim: Value,
    /// `${dim}`, which differs from the JSON for a dimension that didn't parse.
    dim_text: String,
    base_url: String,
    credentials: String,
    encoding_format: Option<String>,
}

/// `buildEmbeddingConfig`: the settings a data dir without config.json embeds with.
fn env_embedding() -> (Embedding, Option<String>) {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (base_url, api_key, local_model, model_env, dims_env) =
        (var("SCRYBE_CODE_EMBEDDING_BASE_URL"), var("SCRYBE_CODE_EMBEDDING_API_KEY"), var("SCRYBE_LOCAL_EMBEDDER"), var("SCRYBE_CODE_EMBEDDING_MODEL"), var("SCRYBE_CODE_EMBEDDING_DIMENSIONS"));
    let dims = |fallback: f64| match dims_env.as_deref().map(parse_int) {
        Some(Some(n)) => (json!(n as i64), js_number(n)),
        Some(None) => (Value::Null, "NaN".to_string()),
        None => (json!(fallback as i64), js_number(fallback)),
    };
    let credentials = api_key.clone().unwrap_or_default();
    if local_model.is_some() || (base_url.is_none() && api_key.is_none() && model_env.is_none()) {
        let model = local_model.or(model_env).unwrap_or_else(|| "Xenova/multilingual-e5-small".into());
        let (dim, dim_text) = dims(384.0);
        return (Embedding { local: true, model, dim, dim_text, base_url: "https://api.openai.com/v1".into(), credentials, encoding_format: None }, None);
    }
    let host = base_url.as_deref().and_then(|u| reqwest::Url::parse(u).ok()).and_then(|u| u.host_str().map(String::from));
    let known = match host.as_deref() {
        Some("api.openai.com") => Some(("text-embedding-3-small", 1536.0)),
        Some("api.voyageai.com") => Some(("voyage-code-3", 1024.0)),
        Some("api.mistral.ai") => Some(("mistral-embed", 1024.0)),
        _ => None,
    };
    let mut error = None;
    if known.is_none() && model_env.is_none() {
        let shown = base_url.clone().unwrap_or_else(|| "undefined".into());
        let tail = match &base_url {
            Some(b) => format!("Fetch {}/models to list available models, pick an embedding model, then set SCRYBE_CODE_EMBEDDING_MODEL and SCRYBE_CODE_EMBEDDING_DIMENSIONS in your config.", b.strip_suffix('/').unwrap_or(b)),
            None => "Set SCRYBE_CODE_EMBEDDING_MODEL and SCRYBE_CODE_EMBEDDING_DIMENSIONS in your config.".into(),
        };
        error = Some(format!("Unknown embedding provider for base URL \"{shown}\". SCRYBE_CODE_EMBEDDING_MODEL is not set. {tail}"));
    }
    let model = model_env.or(known.map(|k| k.0.to_string())).unwrap_or_else(|| "text-embedding-3-small".into());
    let (dim, dim_text) = dims(known.map_or(1536.0, |k| k.1));
    (Embedding { local: false, model, dim, dim_text, base_url: base_url.unwrap_or_else(|| "https://api.openai.com/v1".into()), credentials, encoding_format: None }, error)
}

fn embedding_of(r: presets::Resolved, cfg: &Value, name: &str) -> Embedding {
    let encoding_format = cfg["embedding_presets"][name]["encoding_format"].as_str().map(String::from);
    Embedding { local: r.provider == "local", model: r.model, dim_text: js_text(Some(&r.dim)), dim: r.dim, base_url: r.base_url, credentials: r.credentials, encoding_format }
}

fn dims_match(actual: usize, expected: &Value) -> bool {
    expected.as_f64() == Some(actual as f64)
}

enum ProbeError {
    Auth(String),
    Dns(String),
    Other(String),
}

/// `validateProvider`: one `ping` through the embeddings endpoint. Ok is (dimensions, model the endpoint named).
async fn validate_provider(base_url: &str, model: &str, key: &str, encoding: Option<&str>) -> Result<(usize, String), ProbeError> {
    let base = base_url.strip_suffix('/').unwrap_or(base_url);
    let Ok(url) = reqwest::Url::parse(&format!("{base}/embeddings")) else {
        return Err(ProbeError::Other(format!("Invalid base URL: {base_url}")));
    };
    let float = encoding == Some("float");
    let body = json!({ "model": model, "input": ["ping"], "encoding_format": if float { "float" } else { "base64" } });
    let client = crate::http::builder().timeout(Duration::from_secs(30)).build().map_err(|e| ProbeError::Other(e.to_string()))?;
    let res = match client.post(url.clone()).header("Content-Type", "application/json").header("Authorization", format!("Bearer {key}")).body(body.to_string()).send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return Err(ProbeError::Other("Request timed out after 30s".into())),
        Err(e) => {
            let chain = format!("{:?}", anyhow::Error::new(e));
            if chain.contains("dns error") || chain.contains("failed to lookup address") {
                return Err(ProbeError::Dns(format!("DNS lookup failed for {}", url.host_str().unwrap_or(""))));
            }
            return Err(ProbeError::Other("fetch failed".into()));
        }
    };
    let status = res.status().as_u16();
    if status == 401 || status == 403 {
        return Err(ProbeError::Auth("Invalid or missing API key".into()));
    }
    if status == 429 {
        return Err(ProbeError::Other("Rate limited — try again in a moment".into()));
    }
    if !res.status().is_success() {
        let text = res.text().await.unwrap_or_default();
        let cut = js_slice(&text, 200);
        return Err(ProbeError::Other(if cut.is_empty() { format!("HTTP {status}") } else { cut }));
    }
    let Ok(data) = res.bytes().await.map_err(|_| ()).and_then(|b| crate::jsstr::parse_json(&String::from_utf8_lossy(&b)).map_err(|_| ())) else {
        return Err(ProbeError::Other("Response was not valid JSON".into()));
    };
    let vector = &data["data"][0]["embedding"];
    let dims = if float {
        let ok = vector.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|v| v.as_f64().is_some_and(f64::is_finite)));
        if !ok {
            return Err(ProbeError::Other("Expected finite numeric arrays for encoding_format:\"float\". Check the endpoint's response encoding before changing dimensions.".into()));
        }
        vector.as_array().map_or(0, Vec::len)
    } else {
        let base64_ok = vector.as_str().is_some_and(|s| !s.is_empty() && regex::Regex::new(r"^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$").is_ok_and(|r| r.is_match(s)));
        if !base64_ok {
            return Err(ProbeError::Other("Expected base64 float32 embeddings for encoding_format:\"base64\". If this custom endpoint returns numeric arrays, set encoding_format:\"float\" and retry before changing dimensions.".into()));
        }
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(vector.as_str().unwrap_or("")).unwrap_or_default();
        if bytes.len() % 4 != 0 {
            return Err(ProbeError::Other("Base64 embedding has an invalid float32 byte length".into()));
        }
        if bytes.chunks_exact(4).any(|c| !f32::from_le_bytes([c[0], c[1], c[2], c[3]]).is_finite()) {
            return Err(ProbeError::Other("Base64 embedding contains non-finite numeric values".into()));
        }
        bytes.len() / 4
    };
    let named = match data.get("model") {
        Some(Value::Null) | None => model.to_string(),
        other => js_text(other),
    };
    Ok((dims, named))
}

/// `classifyLocalLoadError`.
fn local_load_message(msg: &str) -> String {
    if ["ENOTFOUND", "getaddrinfo", "fetch", "network"].iter().any(|w| msg.contains(w)) {
        format!("Model not cached and no network available. Run once with internet access to download the model (~120 MB): {}", js_slice(msg, 120))
    } else {
        format!("Local embedder failed to load: {}", js_slice(msg, 200))
    }
}

async fn provider_checks(dir: &Path, checks: &mut Vec<Check>) {
    let config_present = dir.join("config.json").exists();
    let (mut embedding, mut config_error) = env_embedding();
    let mut credential_error: Option<String> = None;
    let mut assigned: Option<String> = None;
    match presets::read_scrybe_config() {
        Ok(Some(cfg)) => {
            let name = cfg["assignments"]["code_preset"].as_str().unwrap_or("").to_string();
            assigned = Some(name.clone()).filter(|n| !n.is_empty());
            match presets::resolve_preset(&name, "code_preset", &cfg, false) {
                Ok(r) => {
                    embedding = embedding_of(r, &cfg, &name);
                    config_error = None;
                    match presets::resolve_preset(&name, "code_preset", &cfg, true) {
                        Ok(r) => embedding = embedding_of(r, &cfg, &name),
                        Err(e) => credential_error = Some(e.to_string()),
                    }
                }
                Err(e) => config_error = Some(e.to_string()),
            }
        }
        Ok(None) => {}
        Err(e) => config_error = Some(e.to_string()),
    }
    let assigned = assigned.as_deref();

    if let Some(error) = config_error {
        let remedy = if config_present {
            "Fix config.json without replacing the malformed file through init"
        } else {
            "Set SCRYBE_CODE_EMBEDDING_BASE_URL, SCRYBE_CODE_EMBEDDING_MODEL, and SCRYBE_CODE_EMBEDDING_DIMENSIONS in your .env"
        };
        checks.push(fail("provider.config", SEC_PROV, "Provider config", error).remedy(remedy));
        checks.push(skip("provider.key_present", SEC_PROV, "API key", "Skipped: provider config error"));
        checks.push(skip("provider.auth", SEC_PROV, "Auth", "Skipped: provider config error"));
        checks.push(skip("provider.dimensions_match", SEC_PROV, "Dimensions", "Skipped: provider config error"));
        return;
    }

    if embedding.local {
        let model = embedding.model.clone();
        checks.push(ok("provider.config", SEC_PROV, "Provider config", format!("Local (offline) / {model} / {}d", embedding.dim_text)).data(json!({ "model": model, "dimensions": embedding.dim, "provider_type": "local" })));
        checks.push(ok("provider.key_present", SEC_PROV, "API key", "Local embedder — no API key needed"));
        // Today's build downloads a missing model here; a diagnostic leaves the cache as it is.
        if !embed::is_cached(&model) {
            checks.push(skip("provider.auth", SEC_PROV, "Auth", format!("Local model {model} is not downloaded yet — the first index downloads it")).data(json!({ "cached": false })));
            checks.push(skip("provider.dimensions_match", SEC_PROV, "Dimensions", "Skipped: local model not downloaded yet"));
            return;
        }
        let started = Instant::now();
        match embed::embed_query(&model, "", "ping").await {
            Err(e) => {
                let remedy = match assigned {
                    Some(p) => format!("Run `scrybe init` or choose a cached model for preset \"{p}\" in config.json"),
                    None => "Run `scrybe init` or set SCRYBE_LOCAL_EMBEDDER to a cached model ID".into(),
                };
                checks.push(fail("provider.auth", SEC_PROV, "Auth", local_load_message(&format!("{e:#}"))).remedy(remedy));
                checks.push(skip("provider.dimensions_match", SEC_PROV, "Dimensions", "Skipped: local embedder not ready"));
            }
            Ok(vector) => {
                let cold = started.elapsed().as_millis() as u64;
                let actual = vector.len();
                checks.push(ok("provider.auth", SEC_PROV, "Auth", format!("Local embedder loaded (cold-start {cold}ms)")).data(json!({ "dimensions": actual, "coldStartMs": cold })));
                checks.push(dimensions_row(actual, &embedding, assigned, "local model"));
            }
        }
        return;
    }

    checks.push(
        ok("provider.config", SEC_PROV, "Provider config", format!("{} / {} / {}d", embedding.base_url, embedding.model, embedding.dim_text))
            .data(json!({ "baseUrl": embedding.base_url, "model": embedding.model, "dimensions": embedding.dim })),
    );
    if embedding.credentials.is_empty() {
        let message = credential_error.unwrap_or_else(|| match assigned {
            Some(p) => format!("No credentials configured for preset \"{p}\""),
            None => "SCRYBE_CODE_EMBEDDING_API_KEY not set".into(),
        });
        let remedy = match assigned {
            Some(p) => format!("Set the credential env reference or credentials for preset \"{p}\" in config.json"),
            None => "Set SCRYBE_CODE_EMBEDDING_API_KEY in your .env file".into(),
        };
        checks.push(fail("provider.key_present", SEC_PROV, "API key present", message).remedy(remedy));
        checks.push(skip("provider.auth", SEC_PROV, "Auth", "Skipped: no API key"));
        checks.push(skip("provider.dimensions_match", SEC_PROV, "Dimensions", "Skipped: no API key"));
        return;
    }
    checks.push(ok("provider.key_present", SEC_PROV, "API key present", "Set"));
    match validate_provider(&embedding.base_url, &embedding.model, &embedding.credentials, embedding.encoding_format.as_deref()).await {
        Err(e) => {
            let (message, remedy) = match e {
                ProbeError::Auth(m) => (
                    m,
                    match assigned {
                        Some(p) => format!("Update the credential for preset \"{p}\" in config.json or its referenced env var"),
                        None => "Regenerate your API key and update SCRYBE_CODE_EMBEDDING_API_KEY in .env".into(),
                    },
                ),
                ProbeError::Dns(m) => (
                    m,
                    match assigned {
                        Some(p) => format!("Check network connectivity and the base URL for preset \"{p}\" in config.json"),
                        None => "Check network connectivity and SCRYBE_CODE_EMBEDDING_BASE_URL".into(),
                    },
                ),
                ProbeError::Other(m) => (m.clone(), m),
            };
            checks.push(fail("provider.auth", SEC_PROV, "Auth", message).remedy(remedy));
            checks.push(skip("provider.dimensions_match", SEC_PROV, "Dimensions", "Skipped: auth failed"));
        }
        Ok((actual, named)) => {
            checks.push(ok("provider.auth", SEC_PROV, "Auth", format!("OK ({named})")).data(json!({ "dimensions": actual })));
            checks.push(dimensions_row(actual, &embedding, assigned, "provider"));
        }
    }
}

fn dimensions_row(actual: usize, embedding: &Embedding, assigned: Option<&str>, what: &str) -> Check {
    if dims_match(actual, &embedding.dim) {
        return ok("provider.dimensions_match", SEC_PROV, "Dimensions", format!("{actual}d — matches config"));
    }
    let whose = if what == "provider" { "the provider's" } else { "the model's" };
    let remedy = match assigned {
        Some(p) => format!("Update preset \"{p}\" to match {whose} {actual} dimensions, then rebuild affected indexes"),
        None => format!("Set SCRYBE_CODE_EMBEDDING_DIMENSIONS={actual} in your .env"),
    };
    fail("provider.dimensions_match", SEC_PROV, "Dimensions", format!("Config expects {}d but {what} returns {actual}d", embedding.dim_text)).remedy(remedy)
}

// ─── Data integrity ──────────────────────────────────────────────────────────

fn data_checks(dir: &Path, fresh: bool, checks: &mut Vec<Check>) {
    if !dir.exists() {
        for (id, title) in [("data.schema_version", "Schema version"), ("data.projects_json", "projects.json"), ("data.lancedb", "LanceDB"), ("data.branch_tags_db", "branch-tags.db")] {
            checks.push(skip(id, SEC_DATA, title, "Skipped: DATA_DIR missing"));
        }
        return;
    }
    let schema = dir.join("schema.json");
    if !schema.exists() {
        checks.push(if fresh {
            ok("data.schema_version", SEC_DATA, "Schema version", "Will be created on first index (expected)")
        } else {
            warn("data.schema_version", SEC_DATA, "Schema version", "schema.json not found — first index has not run yet").remedy("Run `scrybe index --project-id <id>` after adding a project")
        });
    } else {
        let current = crate::schema::SCHEMA_VERSION;
        let version = std::fs::read_to_string(&schema).ok().and_then(|t| crate::jsstr::parse_json(&t).ok()).and_then(|v| v.get("version").filter(|v| !v.is_null()).cloned()).unwrap_or(json!(0));
        let shown = js_text(Some(&version));
        // `version < CURRENT`, with JavaScript's comparison of whatever the file holds.
        let older = match &version {
            Value::Number(n) => n.as_f64().is_some_and(|v| v < f64::from(current)),
            Value::Bool(_) => true,
            Value::String(s) => s.trim().is_empty() || s.trim().parse::<f64>().is_ok_and(|v| v < f64::from(current)),
            _ => false,
        };
        checks.push(if older {
            warn("data.schema_version", SEC_DATA, "Schema version", format!("v{shown} (current: v{current}) — migration needed")).remedy("Run any index command to auto-migrate")
        } else {
            ok("data.schema_version", SEC_DATA, "Schema version", format!("v{shown}"))
        });
    }

    let projects = dir.join("projects.json");
    if !projects.exists() {
        checks.push(warn("data.projects_json", SEC_DATA, "projects.json", "Not found — no projects registered yet").remedy("Run `scrybe init` or `scrybe add-project`"));
    } else {
        let parsed = std::fs::read(&projects).map_err(|e| e.to_string()).and_then(|b| crate::jsstr::parse_json(&String::from_utf8_lossy(&b)).map_err(|e| e.to_string()));
        match parsed {
            Ok(Value::Array(list)) => checks.push(ok("data.projects_json", SEC_DATA, "projects.json", format!("{} project(s) registered", list.len())).data(json!({ "count": list.len() }))),
            other => {
                let why = match other {
                    Ok(_) => "not an array".to_string(),
                    Err(e) => e,
                };
                checks.push(fail("data.projects_json", SEC_DATA, "projects.json", format!("Corrupt: {why}")).remedy(format!("Back up and delete {}, then re-register your projects", projects.display())));
            }
        }
    }

    let lancedb = dir.join("lancedb");
    if !lancedb.exists() {
        checks.push(if fresh {
            ok("data.lancedb", SEC_DATA, "LanceDB directory", "Will be created on first index (expected)")
        } else {
            warn("data.lancedb", SEC_DATA, "LanceDB directory", "Not found — no indexes created yet").remedy("Run `scrybe index` after adding a project")
        });
    } else {
        let mut tables: Vec<String> = std::fs::read_dir(&lancedb)
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|f| f.ends_with(".lance") || lancedb.join(f).join("_latest.manifest").exists()).collect())
            .unwrap_or_default();
        tables.sort();
        checks.push(ok("data.lancedb", SEC_DATA, "LanceDB directory", format!("{} table(s)", tables.len())).data(json!({ "tables": tables })));
    }

    if !dir.join("branch-tags.db").exists() {
        checks.push(if fresh {
            ok("data.branch_tags_db", SEC_DATA, "branch-tags.db", "Will be created on first index (expected)")
        } else {
            warn("data.branch_tags_db", SEC_DATA, "branch-tags.db", "Not found — will be created on next index").remedy("Run `scrybe index` after adding a code source")
        });
    } else {
        checks.push(ok("data.branch_tags_db", SEC_DATA, "branch-tags.db", "Present"));
    }
}

/// Milliseconds since the epoch for what `new Date(text)` reads, when it reads it.
fn date_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|t| t.timestamp_millis())
}

async fn project_checks(store: &Store, projects: &[registry::Project], fresh: bool, checks: &mut Vec<Check>) {
    for p in projects {
        let section = format!("Project: {}", p.id);
        if p.sources.is_empty() {
            checks.push(
                warn(format!("project.{}.sources", p.id), &section, "Sources", "No sources registered")
                    .remedy(format!("Run: scrybe add-source --project-id {} --source-id primary --type code --root /path/to/repo", p.id)),
            );
            continue;
        }
        for s in &p.sources {
            let sid = &s.source_id;
            let id = format!("project.{}.{sid}.last_indexed", p.id);
            let title = format!("{sid} — last indexed");
            match &s.last_indexed {
                None if fresh => checks.push(ok(id, &section, title, "Not yet indexed (expected on fresh install)")),
                None => checks.push(warn(id, &section, title, "Never indexed").remedy(format!("Run: scrybe index --project-id {} --source-ids {sid} --incremental", p.id))),
                Some(at) => {
                    let days = date_ms(at).map(|t| (chrono::Utc::now().timestamp_millis() - t).div_euclid(86_400_000));
                    match days {
                        Some(d) if d > 30 => checks.push(
                            warn(id, &section, title, format!("{d} days ago ({at})")).remedy(format!("Run incremental reindex: scrybe index --project-id {} --source-ids {sid} --incremental", p.id)),
                        ),
                        _ => checks.push(ok(id, &section, title, at.clone())),
                    }
                }
            }
            if let Some(table) = &s.table_name {
                let id = format!("project.{}.{sid}.chunk_count", p.id);
                let title = format!("{sid} — chunks");
                let count = store.count_rows(table).await.unwrap_or(0);
                checks.push(if count == 0 {
                    warn(id, &section, title, "0 chunks in index").remedy(format!("Run full reindex: scrybe index --project-id {} --source-ids {sid} --full", p.id))
                } else {
                    ok(id, &section, title, format!("{} chunks", crate::status::grouped(count))).data(json!({ "count": count }))
                });
            }
        }
    }
}

async fn ticket_checks(dir: &Path, projects: &[registry::Project], checks: &mut Vec<Check>) {
    let re = regex::Regex::new(registry::ENV_REF).expect("env ref pattern");
    for p in projects {
        for s in p.sources.iter().filter(|s| s.kind() == "ticket") {
            let cfg = &s.source_config;
            let base = format!("ticket.{}.{}", p.id, s.source_id);
            let provider_value = cfg.get("provider").filter(|v| !v.is_null());
            let provider = provider_value.map_or_else(|| "gitlab".to_string(), |v| js_text(Some(v)));
            let title = format!("{}/{} ({provider})", p.id, s.source_id);
            let token = cfg.get("token").and_then(Value::as_str).unwrap_or("");
            let var = re.captures(token).map(|c| c[1].to_string());
            if let Some(name) = var.as_deref().filter(|n| env_missing(n)) {
                checks.push(
                    fail(format!("{base}.token_resolve"), SEC_TICKET, format!("{title} — token"), format!("Token references unset env var ${{{name}}}"))
                        .remedy(format!("Export {name} in your shell or add {name}=<your-token> to {}", dir.join(".env").display()))
                        .data(json!({ "source_id": s.source_id, "project_id": p.id, "var": name })),
                );
                checks.push(skip(format!("{base}.token_probe"), SEC_TICKET, format!("{title} — auth probe"), format!("Skipped: token env var ${{{name}}} is not set")));
                continue;
            }
            let message = var.as_ref().map_or_else(|| "Literal token set".to_string(), |n| format!("${{{n}}} resolves"));
            checks.push(ok(format!("{base}.token_resolve"), SEC_TICKET, format!("{title} — token"), message).data(json!({ "source_id": s.source_id, "project_id": p.id })));
            let data = json!({ "source_id": s.source_id, "project_id": p.id, "provider": provider });
            match source_add::validate_token(cfg, false).await {
                Ok(()) => checks.push(ok(format!("{base}.token_probe"), SEC_TICKET, format!("{title} — auth probe"), "Token accepted").data(data)),
                Err(e) => {
                    let remedy = match provider.as_str() {
                        "github" => "Ensure GITHUB token has Issues: Read-only and Metadata: Read-only (fine-grained) or repo/public_repo (classic PAT) scopes",
                        "forgejo" => "Ensure the Forgejo token has read:issue and read:repository scopes",
                        _ => "Ensure GITLAB token has read_api scope and is not expired",
                    };
                    checks.push(fail(format!("{base}.token_probe"), SEC_TICKET, format!("{title} — auth probe"), e.to_string()).remedy(remedy).data(data));
                }
            }
        }
    }
}

// ─── Daemon ──────────────────────────────────────────────────────────────────

/// `readPidfile`: the parsed file, whatever it holds.
fn read_pidfile() -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(config::pidfile_path()).ok()?).ok()
}

/// What `/health` said, or the message `fetch` would have thrown.
async fn health(port: &Value) -> Result<Value, String> {
    let port = js_text(Some(port));
    let client = ops::client(Duration::from_secs(3)).map_err(|e| e.to_string())?;
    let res = client.get(format!("http://127.0.0.1:{port}/health")).send().await.map_err(|e| if e.is_timeout() { "The operation was aborted due to timeout".to_string() } else { "fetch failed".to_string() })?;
    let body = res.text().await.map_err(|_| "fetch failed".to_string())?;
    crate::jsstr::parse_json(&body).map_err(|_| if body.trim().is_empty() { "Unexpected end of JSON input".to_string() } else { format!("Unexpected token in JSON: {}", js_slice(&body, 40)) })
}

/// `readCgroupMemoryLimitForPid`.
fn cgroup_limit(pid: i64) -> Value {
    if !cfg!(target_os = "linux") {
        return json!({ "state": "unknown", "reason": "not-linux" });
    }
    let path = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::").map(|p| p.trim().to_string())).filter(|p| !p.is_empty()));
    let Some(path) = path else { return json!({ "state": "unknown", "reason": "no-cgroup-v2" }) };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let levels: Vec<(String, Option<String>)> = (1..=segments.len())
        .rev()
        .map(|i| {
            let p = format!("/{}", segments[..i].join("/"));
            let raw = std::fs::read_to_string(format!("/sys/fs/cgroup{p}/memory.max")).ok().map(|r| r.trim().to_string());
            (p, raw)
        })
        .collect();
    let Some((_, Some(leaf))) = levels.first() else { return json!({ "state": "unknown", "reason": "memory-max-unreadable" }) };
    let number = |raw: &str| raw.parse::<f64>().ok().filter(|b| b.is_finite() && *b > 0.0);
    if leaf != "max" && number(leaf).is_none() {
        return json!({ "state": "unknown", "reason": "memory-max-unparseable" });
    }
    let mut best: Option<(f64, &str)> = number(leaf).map(|b| (b, levels[0].0.as_str()));
    for (p, raw) in &levels[1..] {
        let Some(bytes) = raw.as_deref().filter(|r| *r != "max").and_then(number) else { continue };
        if best.is_none_or(|(b, _)| bytes < b) {
            best = Some((bytes, p.as_str()));
        }
    }
    match best {
        Some((bytes, at)) => json!({ "state": "limited", "limitBytes": bytes as u64, "cgroupPath": path, "limitingLevel": if at == path { "leaf" } else { "ancestor" }, "limitingPath": at }),
        None => json!({ "state": "unlimited", "cgroupPath": path }),
    }
}

/// `checkDaemonMemoryContainment`: what is true of a running daemon, or what would be of the next one.
fn memory_cap_check() -> Check {
    let (id, title) = ("daemon.memory_cap", "Memory containment");
    let live = read_pidfile().and_then(|p| p["pid"].as_i64()).filter(|pid| ops::pid_alive(*pid));
    if let Some(pid) = live {
        let limit = cgroup_limit(pid);
        return match limit["state"].as_str() {
            Some("limited") => {
                let bytes = limit["limitBytes"].as_u64().unwrap_or(0);
                let mb = (bytes as f64 / (1024.0 * 1024.0)).round() as u64;
                let message = if limit["limitingLevel"] == "leaf" {
                    format!("Running daemon (PID {pid}) is capped at {mb} MB by its own unit — kernel-enforced")
                } else {
                    format!("Running daemon (PID {pid}) is capped at {mb} MB by an ancestor cgroup ({}) — kernel-enforced, but not scrybe's to change", js_text(limit.get("limitingPath")))
                };
                ok(id, SEC_DAEMON, title, message).data(json!({ "observed": true, "pid": pid, "state": "limited", "limitMb": mb, "limitBytes": bytes, "cgroupPath": limit["cgroupPath"], "limitingLevel": limit["limitingLevel"], "limitingPath": limit["limitingPath"] }))
            }
            Some("unlimited") => warn(id, SEC_DAEMON, title, format!("Running daemon (PID {pid}) has NO memory limit — its cgroup reports \"max\" (unlimited)"))
                .remedy("This daemon can grow until it exhausts host memory. Restart it (scrybe daemon restart) so it is started with a cap; if it was installed to run always-on, re-run the install (scrybe daemon install --force) so its service file carries the limit")
                .data(json!({ "observed": true, "pid": pid, "state": "unlimited", "cgroupPath": limit["cgroupPath"] })),
            _ => {
                let reason = limit["reason"].as_str().unwrap_or("");
                let why = match reason {
                    "not-linux" => "cgroup memory limits are a Linux kernel feature",
                    "no-cgroup-v2" => "this host does not expose a cgroup v2 (unified) hierarchy for that process, or /proc hides it",
                    "memory-max-unreadable" => "its cgroup's memory.max could not be read (permissions, or an unmounted /sys/fs/cgroup)",
                    "memory-max-unparseable" => "its cgroup's memory.max held a value this build does not understand",
                    other => other,
                };
                skip(id, SEC_DAEMON, title, format!("Unknown for the running daemon (PID {pid}) — {why}")).data(json!({ "observed": true, "pid": pid, "reason": reason }))
            }
        };
    }
    let cap = crate::spawn::cap_prediction();
    if cap["mode"] == "capped" {
        return ok(id, SEC_DAEMON, title, format!("No daemon running — the next one started on demand would be capped at {} MB (kernel-enforced via {})", js_text(cap.get("limitMb")), js_text(cap.get("wrapper"))))
            .data(json!({ "observed": false, "mode": "capped", "limitMb": cap["limitMb"], "wrapper": cap["wrapper"] }));
    }
    let reason = cap["reason"].as_str().unwrap_or("").to_string();
    let data = json!({ "observed": false, "mode": "uncapped", "reason": reason });
    match reason.as_str() {
        "not-linux" => skip(id, SEC_DAEMON, title, "Not applicable — the memory cap wrapper (systemd-run) is Linux-only").data(data),
        "disabled-by-config" => warn(id, SEC_DAEMON, title, "No daemon running — the next one would be uncapped: the cap is disabled in config (SCRYBE_DAEMON_CGROUP_MAX_MB is 0 or not a positive number)")
            .remedy("Set SCRYBE_DAEMON_CGROUP_MAX_MB to a positive value (megabytes) in your .env to re-enable the cap")
            .data(data),
        "no-user-bus" => warn(id, SEC_DAEMON, title, "No daemon running — the next one would be uncapped: no reachable systemd user session (DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are both unset), common under headless cron jobs or containers")
            .remedy("A runaway daemon on this host would not be kernel-contained. If this is a real login session, start it from a full graphical or SSH session so a user D-Bus session is available; some headless setups (bare cron, minimal containers) cannot provide one at all")
            .data(data),
        _ => warn(id, SEC_DAEMON, title, "No daemon running — the next one would be uncapped: systemd-run was not found on PATH").remedy("Install systemd (provides systemd-run) to enable the memory cap").data(data),
    }
}

/// `probeDataDirLocking`: a throwaway SQLite write transaction in the data dir, removed again.
fn locking_check(dir: &Path) -> Check {
    let (id, title) = ("daemon.locking", "Data-dir locking");
    if !dir.exists() {
        return ok(id, SEC_DAEMON, title, "Data dir not created yet — nothing to probe").data(json!({ "mode": "not-created" }));
    }
    let probe = dir.join(format!("daemon-probe.{}.lock.db", std::process::id()));
    let attempt = rusqlite::Connection::open(&probe).and_then(|c| {
        c.busy_timeout(Duration::ZERO)?;
        c.execute_batch("BEGIN IMMEDIATE")?;
        let _ = c.execute_batch("ROLLBACK");
        Ok(())
    });
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut name = probe.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
    match attempt {
        Ok(()) => ok(id, SEC_DAEMON, title, "Atomic (SQLite)").data(json!({ "mode": "sqlite" })),
        Err(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::DatabaseBusy => ok(id, SEC_DAEMON, title, "Atomic (SQLite)").data(json!({ "mode": "sqlite" })),
        Err(e) => {
            let code = match &e {
                rusqlite::Error::SqliteFailure(f, _) => format!("SQLITE_{}", f.extended_code),
                _ => "unknown error".into(),
            };
            warn(id, SEC_DAEMON, title, format!("Unavailable on this data dir ({code}) — duplicate daemons cannot be prevented"))
                .remedy("Move SCRYBE_DATA_DIR to a writable local disk (a read-only, full, or network-mounted data dir cannot lock)")
                .data(json!({ "mode": "none", "errorCode": if code == "unknown error" { Value::Null } else { json!(code) } }))
        }
    }
}

/// `getInstallStatus`: the method, when autostart is set up.
pub(crate) fn install_method() -> Option<&'static str> {
    if cfg!(windows) {
        if run_quiet("schtasks", &["/query", "/tn", "scrybe-daemon", "/fo", "LIST"], Duration::from_secs(5)).is_some() {
            return Some("windows-schtasks");
        }
        let reg = run_quiet("reg", &["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "Scrybe"], Duration::from_secs(3));
        return reg.map(|_| "windows-registry");
    }
    if cfg!(target_os = "macos") {
        return home_dir().join("Library/LaunchAgents/com.scrybe.daemon.plist").exists().then_some("macos-launchd");
    }
    if systemd_user_available() {
        let config_home = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home_dir().join(".config"), PathBuf::from);
        return config_home.join("systemd/user/scrybe.service").exists().then_some("linux-systemd");
    }
    let crontab = run_quiet("crontab", &["-l"], Duration::from_secs(5)).unwrap_or_default();
    crontab.contains("# scrybe-managed: do not edit this line").then_some("linux-cron")
}

/// `detectLinuxInitSystem() === "systemd"`: `systemctl --user status` exits below 4.
fn systemd_user_available() -> bool {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("systemctl").args(["--user", "--no-pager", "status"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.code().is_some_and(|c| c < 4),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

async fn daemon_checks(projects: &[registry::Project], checks: &mut Vec<Check>) {
    let pid_data = read_pidfile();
    let pid_text = |p: &Value| js_text(p.get("pid"));
    // Whether the pidfile names a live server; unlike today's build, a stale or silent one is left alone.
    let mut answering = false;
    match &pid_data {
        None => {
            checks.push(ok("daemon.pidfile", SEC_DAEMON, "Pidfile", "Not running (pidfile absent)"));
            checks.push(skip("daemon.http", SEC_DAEMON, "HTTP health", "Skipped: daemon not running"));
        }
        Some(p) => {
            let pid = p["pid"].as_i64().unwrap_or(0);
            let alive = ops::pid_alive(pid);
            answering = alive && ops::probe_retried(p["port"].as_i64().unwrap_or(0)).await != ops::Probe::Refused;
            if !answering {
                let message = if alive {
                    format!("PID {} is alive but nothing answers on port {} — left running", pid_text(p), js_text(p.get("port")))
                } else {
                    format!("Stale pidfile (PID {} is not alive)", pid_text(p))
                };
                let remedy = if alive { "Run `scrybe daemon restart`" } else { "Run `scrybe daemon start` to restart" };
                checks.push(warn("daemon.pidfile", SEC_DAEMON, "Pidfile", message).remedy(remedy));
                checks.push(skip("daemon.http", SEC_DAEMON, "HTTP health", if alive { "Skipped: daemon not answering" } else { "Skipped: stale pidfile" }));
            } else {
                checks.push(ok("daemon.pidfile", SEC_DAEMON, "Pidfile", format!("PID {} on port {}", pid_text(p), js_text(p.get("port")))).data(json!({ "pid": p["pid"], "port": p["port"] })));
                match health(&p["port"]).await {
                    Ok(body) => {
                        let version = js_text(body.get("version"));
                        checks.push(if truthy(body.get("draining")) {
                            warn("daemon.http", SEC_DAEMON, "HTTP health", format!("Draining — finishing in-flight work before exiting (v{version})")).remedy("Wait for it to exit, or send a second SIGTERM to stop immediately")
                        } else if truthy(body.get("ready")) {
                            ok("daemon.http", SEC_DAEMON, "HTTP health", format!("Ready (v{version})"))
                        } else {
                            warn("daemon.http", SEC_DAEMON, "HTTP health", "Responding but not ready")
                        });
                    }
                    Err(e) => checks.push(fail("daemon.http", SEC_DAEMON, "HTTP health", format!("Unreachable: {e}")).remedy("Try: scrybe daemon restart")),
                }
            }
        }
    }

    checks.push(locking_check(&data_dir()));
    checks.push(memory_cap_check());

    let container = ops::in_container();
    let method = if container { None } else { install_method() };
    checks.push(match (container, method) {
        (true, _) => skip("daemon.always_on", SEC_DAEMON, "Always-on mode", "Containerized environment — not applicable"),
        (false, Some(m)) => ok("daemon.always_on", SEC_DAEMON, "Always-on mode", format!("Installed ({m})")).data(json!({ "method": m })),
        (false, None) => skip("daemon.always_on", SEC_DAEMON, "Always-on mode", "Not installed — run `scrybe daemon install` to keep the daemon running at login"),
    });
    checks.push(match (container, method) {
        (true, _) => skip("daemon.installed", SEC_DAEMON, "Daemon autostart", "Containerized environment — not applicable"),
        (false, Some(m)) => ok("daemon.installed", SEC_DAEMON, "Daemon autostart", format!("Configured ({m})")).data(json!({ "method": m })),
        (false, None) => warn("daemon.installed", SEC_DAEMON, "Daemon autostart", "Not configured — MCP shim requires the daemon").remedy("Run `scrybe daemon install` to register the daemon for autostart at login"),
    });

    match &pid_data {
        None => checks.push(warn("daemon.running", SEC_DAEMON, "Daemon running", "Not running (no pidfile)").remedy("Run `scrybe daemon start` to start the daemon")),
        // Today's build has removed such a pidfile by now, so its client finds none.
        Some(_) if !answering => checks.push(warn("daemon.running", SEC_DAEMON, "Daemon running", "Pidfile present but DaemonClient could not connect").remedy("Run `scrybe daemon restart`")),
        Some(p) if !truthy(p.get("port")) => checks.push(warn("daemon.running", SEC_DAEMON, "Daemon running", "Pidfile present but DaemonClient could not connect").remedy("Run `scrybe daemon restart`")),
        Some(p) => {
            let healthy = match ops::client(Duration::from_secs(30)) {
                Ok(c) => c.get(format!("http://127.0.0.1:{}/health", js_text(p.get("port")))).send().await.is_ok_and(|r| r.status().is_success()),
                Err(_) => false,
            };
            checks.push(if healthy {
                ok("daemon.running", SEC_DAEMON, "Daemon running", format!("Running (PID {}, port {})", pid_text(p), js_text(p.get("port")))).data(json!({ "pid": p["pid"], "port": p["port"] }))
            } else {
                fail("daemon.running", SEC_DAEMON, "Daemon running", format!("Pidfile present (PID {}) but health check failed", pid_text(p))).remedy("Run `scrybe daemon restart`")
            });
        }
    }

    for p in projects {
        for s in p.sources.iter().filter(|s| s.kind() == "code") {
            let Some(root) = s.root_path() else { continue };
            let hooks = Path::new(root).join(".git").join("hooks");
            if !hooks.exists() {
                continue;
            }
            let hook = hooks.join("post-commit");
            let installed = std::fs::read(&hook).is_ok_and(|b| String::from_utf8_lossy(&b).contains("# >>> scrybe >>>"));
            let id = format!("daemon.hook.{}.{}", p.id, s.source_id);
            let title = format!("Git hooks ({}/{})", p.id, s.source_id);
            checks.push(if installed {
                ok(id, SEC_DAEMON, title, "Installed")
            } else {
                warn(id, SEC_DAEMON, title, "Not installed").remedy(format!("Run: scrybe hook install --project-id {} --repo {root}", p.id))
            });
        }
    }

    let branch_db = BranchDb::open();
    for p in projects {
        for s in p.sources.iter().filter(|s| s.kind() == "code") {
            let pinned = s.pinned_branches.clone().unwrap_or_default();
            if pinned.is_empty() {
                continue;
            }
            let root = PathBuf::from(s.root_path().unwrap_or(""));
            let indexed = branch_db.branches(&p.id, &s.source_id);
            for branch in pinned {
                let qualified = format!("origin/{branch}");
                let id = format!("daemon.fetch-poller.{}.{}.{}", p.id, s.source_id, branch.replace('/', "__"));
                let title = format!("Fetch-poller sync ({}/{}/{branch})", p.id, s.source_id);
                let remote = crate::git::trimmed(&root, &["rev-parse", &qualified]);
                let last = branch_db.last_sha(&p.id, &s.source_id, &qualified);
                let short = |s: &str| s.chars().take(8).collect::<String>();
                checks.push(match (remote, last) {
                    (None, _) => warn(id, SEC_DAEMON, title, format!("Remote no longer has branch \"{branch}\"")).remedy("Remove this pinned branch if the remote branch has been deleted"),
                    (Some(r), Some(l)) if r == l => ok(id, SEC_DAEMON, title, format!("In sync (SHA {})", short(&r))).data(json!({ "sha": r, "branch": qualified })),
                    (Some(r), Some(l)) => warn(id, SEC_DAEMON, title, format!("indexed at SHA {}, remote at {} — daemon will reindex on next poll", short(&l), short(&r))).data(json!({ "lastIndexedSha": l, "currentRemoteSha": r, "branch": qualified })),
                    (Some(_), None) if indexed.contains(&qualified) => {
                        warn(id, SEC_DAEMON, title, "Transient: indexed but no last-SHA recorded yet — daemon will silently backfill on next poll").data(json!({ "branch": qualified }))
                    }
                    (Some(_), None) => warn(id, SEC_DAEMON, title, "Transient: pinned but not yet indexed — daemon will queue first reindex on next poll").data(json!({ "branch": qualified })),
                });
            }
        }
    }
}

/// `branch-tags.db`, opened read-only, and only when it is there.
struct BranchDb(Option<rusqlite::Connection>);

impl BranchDb {
    fn open() -> Self {
        let path = data_dir().join("branch-tags.db");
        BranchDb(path.exists().then(|| rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()).flatten())
    }
    fn branches(&self, project: &str, source: &str) -> Vec<String> {
        let Some(c) = &self.0 else { return vec![] };
        let Ok(mut stmt) = c.prepare("SELECT DISTINCT branch FROM branch_tags WHERE project_id=? AND source_id=?") else { return vec![] };
        stmt.query_map([project, source], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }
    fn last_sha(&self, project: &str, source: &str, branch: &str) -> Option<String> {
        let c = self.0.as_ref()?;
        c.query_row("SELECT last_indexed_sha FROM branch_state WHERE project_id=? AND source_id=? AND branch=?", [project, source, branch], |r| r.get::<_, String>(0)).ok().filter(|s| !s.is_empty())
    }
}

// ─── MCP configuration ───────────────────────────────────────────────────────

/// `detectMcpConfigs`: client, label, path.
fn mcp_config_files() -> Vec<(&'static str, &'static str, PathBuf)> {
    let home = home_dir();
    let global_storage = if cfg!(windows) {
        std::env::var_os("APPDATA").map_or_else(|| home.join("AppData").join("Roaming"), PathBuf::from).join("Code").join("User").join("globalStorage")
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support").join("Code").join("User").join("globalStorage")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("Code").join("User").join("globalStorage")
    };
    vec![
        ("claude-code", "Claude Code", home.join(".claude.json")),
        ("cursor", "Cursor", home.join(".cursor").join("mcp.json")),
        ("codex", "Codex", home.join(".codex").join("config.toml")),
        ("cline", "Cline", global_storage.join("saoudrizwan.claude-dev").join("settings").join("cline_mcp_settings.json")),
        ("roo-code", "Roo Code", global_storage.join("rooveterinaryinc.roo-cline").join("settings").join("mcp_settings.json")),
    ]
}

/// `readScrybeEntry`: the command, and whether the entry is exactly what `scrybe init` writes.
fn read_scrybe_entry(client: &str, path: &Path) -> Option<(String, bool)> {
    let proposed_args = ["-y", "scrybe-cli@latest", "mcp"];
    if client == "codex" {
        let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
        let block = regex::Regex::new(r"\[mcp_servers\.scrybe\]((?s:.*?))(?:\n\s*\[|\z)").ok()?.captures(&text)?[1].to_string();
        let command = regex::Regex::new(r#"(?m)^\s*command\s*=\s*"([^"]*)"\s*$"#).ok()?.captures(&block)?[1].to_string();
        let args: Vec<String> = regex::Regex::new(r"(?m)^\s*args\s*=\s*\[([^\]]*)\]\s*$")
            .ok()?
            .captures(&block)
            .map(|c| regex::Regex::new(r#""([^"]*)""#).map(|q| q.captures_iter(&c[1]).map(|m| m[1].to_string()).collect()).unwrap_or_default())
            .unwrap_or_default();
        let same = command == "npx" && args == proposed_args;
        return Some((command, same));
    }
    let raw: Value = crate::jsstr::parse_json(&String::from_utf8_lossy(&std::fs::read(path).ok()?)).ok()?;
    let entry = raw.get("mcpServers").filter(|s| s.is_object())?.get("scrybe")?;
    let command = entry.get("command")?.as_str()?.to_string();
    let args = entry.get("args")?.as_array()?;
    let has_env = entry.get("env").is_some_and(|e| e.is_object() || e.is_array());
    let same = command == "npx" && !has_env && args.len() == 3 && args.iter().zip(proposed_args).all(|(a, b)| a == b);
    Some((command, same))
}

fn mcp_checks(checks: &mut Vec<Check>) {
    for (client, label, path) in mcp_config_files() {
        let id = format!("mcp.{client}");
        let shown = path.to_string_lossy();
        if !path.exists() {
            checks.push(warn(id, SEC_MCP, label, format!("{shown} not found")).remedy("Run: scrybe init  (wizard will offer to create it)"));
            continue;
        }
        checks.push(match read_scrybe_entry(client, &path) {
            None => warn(id, SEC_MCP, label, format!("scrybe entry missing in {shown}")).remedy("Run: scrybe init  (will merge the entry)"),
            Some((command, false)) => warn(id, SEC_MCP, label, format!("Entry exists but differs from recommended: command=\"{command}\"")).remedy("Run: scrybe init  (will offer to update)"),
            Some((_, true)) => ok(id, SEC_MCP, label, "Entry present and up to date"),
        });
    }
}

// ─── Config ──────────────────────────────────────────────────────────────────

fn config_checks(dir: &Path, projects: &[registry::Project], checks: &mut Vec<Check>) {
    let wf = "config.json well-formed";
    let rr = "config.json env refs resolve";
    let ac = "Preset assignments complete";
    let mut parsed: Option<Value> = None;
    if !dir.join("config.json").exists() {
        checks.push(skip("config.well_formed", SEC_CFG, wf, "config.json not present — run `scrybe init` to configure model presets"));
        checks.push(skip("config.refs_resolve", SEC_CFG, rr, "Skipped: config.json not present"));
        checks.push(skip("config.assignments_complete", SEC_CFG, ac, "Skipped: config.json not present"));
    } else {
        match presets::read_scrybe_config() {
            Ok(None) => checks.push(fail("config.well_formed", SEC_CFG, wf, "config.json exists but returned null unexpectedly").remedy("Delete config.json and re-run `scrybe init`")),
            Ok(Some(cfg)) => {
                let presets_map = cfg["embedding_presets"].as_object().cloned().unwrap_or_default();
                let mut bad: Vec<String> = vec![];
                if let Some(a) = cfg["assignments"].as_object() {
                    for (slot, r) in a {
                        if !truthy(Some(r)) || slot == "rerank_preset" {
                            continue;
                        }
                        if !r.as_str().is_some_and(|n| presets_map.contains_key(n)) {
                            bad.push(format!("{slot}: \"{}\"", js_text(Some(r))));
                        }
                    }
                }
                let reranker = cfg["assignments"].get("rerank_preset");
                if truthy(reranker) {
                    let name = js_text(reranker);
                    let found = truthy(cfg.get("reranker_presets").and_then(|p| p.get(&name))) || presets::inherited(&name);
                    if !found {
                        bad.push(format!("rerank_preset: \"{name}\""));
                    }
                }
                if !bad.is_empty() {
                    checks.push(fail("config.well_formed", SEC_CFG, wf, format!("Unresolved preset references: {}", bad.join(", "))).remedy("Run `scrybe model preset add` to create the missing presets"));
                } else {
                    checks.push(
                        ok("config.well_formed", SEC_CFG, wf, format!("schema_version={}, {} preset(s)", js_text(cfg.get("schema_version")), presets_map.len()))
                            .data(json!({ "schema_version": cfg["schema_version"] })),
                    );
                }
                parsed = Some(cfg);
            }
            Err(e) => checks.push(fail("config.well_formed", SEC_CFG, wf, format!("Parse error: {e}")).remedy("Fix or delete config.json and re-run `scrybe init`")),
        }

        match &parsed {
            None => checks.push(skip("config.refs_resolve", SEC_CFG, rr, "Skipped: config.json malformed")),
            Some(cfg) => {
                let re = regex::Regex::new(registry::ENV_REF).expect("env ref pattern");
                let mut missing: Vec<String> = vec![];
                for table in ["embedding_presets", "reranker_presets"] {
                    let Some(pool) = cfg.get(table).and_then(Value::as_object) else { continue };
                    for (name, preset) in pool {
                        let Some(creds) = preset.get("credentials").and_then(Value::as_str).filter(|c| !c.is_empty()) else { continue };
                        for c in re.captures_iter(creds) {
                            if env_missing(&c[1]) {
                                missing.push(format!("{name}: ${{{}}}", &c[1]));
                            }
                        }
                    }
                }
                checks.push(if missing.is_empty() {
                    ok("config.refs_resolve", SEC_CFG, rr, "All credential references resolve")
                } else {
                    fail("config.refs_resolve", SEC_CFG, rr, format!("Unset env vars: {}", missing.join(", "))).remedy(format!("Set the missing env var(s) in {}", dir.join(".env").display()))
                });
            }
        }

        match &parsed {
            None => checks.push(skip("config.assignments_complete", SEC_CFG, ac, "Skipped: config.json malformed")),
            Some(cfg) => {
                let a = &cfg["assignments"];
                let missing: Vec<&str> = ["code_preset", "text_preset"].into_iter().filter(|s| !truthy(a.get(*s))).collect();
                checks.push(if missing.is_empty() {
                    let rerank = if truthy(a.get("rerank_preset")) { format!(", rerank={}", js_text(a.get("rerank_preset"))) } else { String::new() };
                    ok("config.assignments_complete", SEC_CFG, ac, format!("code={}, text={}{rerank}", js_text(a.get("code_preset")), js_text(a.get("text_preset"))))
                } else {
                    let flags: Vec<String> = missing.iter().map(|s| format!("--{} <preset>", s.replace("_preset", ""))).collect();
                    fail("config.assignments_complete", SEC_CFG, ac, format!("Missing assignments: {}", missing.join(", "))).remedy(format!("Run: scrybe model assign {}", flags.join(" ")))
                });
            }
        }
    }

    let tc = "Table model consistency";
    let Some(cfg) = parsed else {
        checks.push(skip("tables.consistent", SEC_CFG, tc, "Skipped: config.json not available"));
        return;
    };
    let mut mismatched: Vec<String> = vec![];
    let mut checked = 0;
    for p in projects {
        for s in &p.sources {
            let Some(table) = &s.table_name else { continue };
            let Some(meta) = std::fs::read_to_string(db_path().join(format!("{table}-meta.json"))).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
            if !truthy(meta.get("model")) || !truthy(meta.get("provider")) {
                continue;
            }
            let slot = if s.kind() == "code" { "code_preset" } else { "text_preset" };
            let name = js_text(cfg["assignments"].get(slot));
            let Ok(resolved) = presets::resolve_preset(&name, slot, &cfg, true) else { continue };
            let model_match = meta["model"].as_str() == Some(resolved.model.as_str());
            let dim_match = meta.get("dim").is_none() || strict_eq(&meta["dim"], &resolved.dim);
            let provider_match = meta["provider"].as_str() == Some(resolved.provider.as_str());
            if !(model_match && dim_match && provider_match) {
                mismatched.push(format!("{}/{}", p.id, s.source_id));
            }
            checked += 1;
        }
    }
    checks.push(if !mismatched.is_empty() {
        warn("tables.consistent", SEC_CFG, tc, format!("{} source(s) have tables built with a different model: {}", mismatched.len(), mismatched.join(", ")))
            .remedy("Run: scrybe model switch --source-type <code|text>  to rebuild affected tables")
    } else if checked == 0 {
        ok("tables.consistent", SEC_CFG, tc, "No indexed tables to check")
    } else {
        ok("tables.consistent", SEC_CFG, tc, format!("{checked} table(s) match current preset configuration"))
    });
}

// ─── The report ──────────────────────────────────────────────────────────────

pub struct Report {
    generated_at: String,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn count(&self, status: Status) -> usize {
        self.checks.iter().filter(|c| c.status == status).count()
    }
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "schemaVersion": 1,
            "generatedAt": self.generated_at,
            "scrybeVersion": VERSION,
            "platform": format!("{} / native", node_platform()),
            "checks": self.checks.iter().map(Check::to_json).collect::<Vec<_>>(),
            "summary": { "ok": self.count(Status::Ok), "warn": self.count(Status::Warn), "fail": self.count(Status::Fail), "skip": self.count(Status::Skip) },
        })
    }
}

/// `os.platform()`.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// `runDoctor`.
pub async fn run_doctor(store: &Store) -> Report {
    let generated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let dir = data_dir();
    let mut checks = vec![install_integrity(), data_dir_check(&dir)];
    checks.push(skip("env.node_version", SEC_ENV, "Node version", "Not applicable — the native build does not run on Node.js"));
    checks.push(ok("env.scrybe_version", SEC_ENV, "Scrybe version", format!("v{VERSION}")));
    let models = embed::models_dir().to_string_lossy().into_owned();
    checks.push(ok("env.model_cache", SEC_ENV, "Model cache", models.clone()).data(json!({ "path": models })));
    if cfg!(windows) {
        windows_av_checks(&dir, &mut checks);
        checks.push(reserved_ports_check());
    }
    checks.push(npm_prefix_check());

    provider_checks(&dir, &mut checks).await;

    let fresh = dir.exists() && dir.join("projects.json").exists() && !dir.join("schema.json").exists();
    data_checks(&dir, fresh, &mut checks);
    let projects = registry::list_projects();
    project_checks(store, &projects, fresh, &mut checks).await;
    ticket_checks(&dir, &projects, &mut checks).await;
    daemon_checks(&projects, &mut checks).await;
    mcp_checks(&mut checks);
    config_checks(&dir, &projects, &mut checks);
    Report { generated_at, checks }
}

/// `printDoctorReport`.
fn print_report(r: &Report) {
    println!("\nScrybe Doctor — v{VERSION} — {}", r.generated_at);
    println!("{}", "─".repeat(50));
    let mut section = "";
    for c in &r.checks {
        if c.section != section {
            println!("\n{}", c.section);
            section = &c.section;
        }
        let icon = match c.status {
            Status::Ok => "✓",
            Status::Warn => "⚠",
            Status::Fail => "✗",
            Status::Skip => "–",
        };
        println!("  {icon} {}: {}", c.title, c.message);
        if let Some(remedy) = c.remedy.as_deref().filter(|_| matches!(c.status, Status::Fail | Status::Warn)) {
            println!("    → {remedy}");
        }
    }
    let skipped = r.count(Status::Skip);
    let tail = if skipped > 0 { format!(", {skipped} skip") } else { String::new() };
    println!("\nSummary: {} ok, {} warn, {} fail{tail}", r.count(Status::Ok), r.count(Status::Warn), r.count(Status::Fail));
}

/// `fmtTokens` in `runDoctorRepair`.
fn fmt_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        format!("~{}M tokens", crate::tools::fixed1(n as f64 / 1_000_000.0))
    } else if n >= 1000 {
        format!("~{}K tokens", (n as f64 / 1000.0).round())
    } else {
        format!("~{n} tokens")
    }
}

/// `--repair`. The npx cache self-repair of today's build has no native counterpart, so a missing runtime
/// library is reported with the reinstall to run; otherwise this is `runDoctorRepair` in `src/cli.ts`.
async fn repair(store: Store) {
    use std::io::{IsTerminal, Write};
    if let Some(lib) = runtime_library().filter(|l| !l.is_file()) {
        eprintln!("[scrybe] Automatic repair is not available for the native build: the onnxruntime library is missing ({}).\nManual recovery: npm install -g scrybe-cli  (or set ORT_DYLIB_PATH to an onnxruntime library)", lib.display());
        std::process::exit(1);
    }
    let projects = registry::list_projects();
    if projects.is_empty() {
        println!("No projects registered.");
        return;
    }
    let to_migrate = crate::migrate::pending(None, None);
    if !to_migrate.is_empty() {
        println!("\n{} source(s) need chunk-ID migration:", to_migrate.len());
        for e in &to_migrate {
            println!("  {}/{}", e.project, e.source);
        }
        let prompt = "Migrate now? [y/N] ";
        // Without a terminal the answer is no, and the scan below starts on the prompt's line.
        let confirmed = if std::io::stdin().is_terminal() {
            ops::confirm(prompt).unwrap_or(false)
        } else {
            print!("{prompt}");
            false
        };
        if confirmed {
            for e in &to_migrate {
                println!("  Migrating {}/{}...", e.project, e.source);
                let line = match crate::migrate::migrate_table(&store, &e.table, &e.project, &e.source, crate::migrate::VALIDATION_SAMPLE, &mut |_, _| {}).await {
                    crate::migrate::Outcome::Ok(n) => format!("ok: {n} rows rehashed"),
                    crate::migrate::Outcome::Skipped(reason) => format!("skipped: {reason}"),
                    crate::migrate::Outcome::Failed(reason) => format!("failed: {reason}"),
                };
                println!("    {line}");
            }
        }
    }

    println!("\nScanning for corrupt indices...");
    let mut corrupt: Vec<(String, String, &'static str, usize)> = vec![];
    for p in &projects {
        for s in &p.sources {
            let Some(table) = &s.table_name else { continue };
            let Ok(cfg) = registry::resolve_embedding(s) else { continue };
            let expected = crate::index::expected_dimensions(&cfg, s.profile() == Some("text"));
            if let crate::store::Health::Corrupt(fault) = store.table_health(table, Some(expected), true).await {
                let chunks = store.count_rows(table).await.unwrap_or(0);
                corrupt.push((p.id.clone(), s.source_id.clone(), fault.reason, chunks * 200));
            }
        }
    }
    if corrupt.is_empty() {
        println!("No corrupt indices found.");
        return;
    }
    let total: usize = corrupt.iter().map(|c| c.3).sum();
    println!("\n{} source(s) found corrupt:", corrupt.len());
    for (project, source, reason, tokens) in &corrupt {
        let desc = match *reason {
            "manifest_missing_data" => "manifest references missing data file",
            "dimensions_mismatch" => "dimensions mismatch",
            "schema_unreadable" => "unreadable schema",
            other => other,
        };
        println!("  {project}/{source:<20} — {desc}  ({} to rebuild)", fmt_tokens(*tokens));
    }
    println!("Total estimated cost: {}", fmt_tokens(total));
    if !std::io::stdin().is_terminal() {
        eprintln!("\n[scrybe] Non-interactive input; run 'scrybe index -P <id> -S <id> --full' for each source manually.");
        std::process::exit(1);
    }
    let _ = std::io::stdout().flush();
    if !ops::confirm(&format!("\nRepair all {} source(s)? [y/N] ", corrupt.len())).unwrap_or(false) {
        println!("Aborted.");
        return;
    }
    println!("\nRepairing...");
    let mut failed = 0;
    for (project, source, _, _) in &corrupt {
        println!("  {project}/{source}...");
        let options = crate::index::Options { progress: crate::reindex::progress_line("    ".into()), ..Default::default() };
        match Box::pin(crate::index::index_source(&store, project, source, crate::index::Mode::Full, &options)).await {
            Ok(r) => {
                println!();
                let (c, i, d) = crate::reindex::counts(&r);
                println!("    Done: {}", crate::reindex::format_result(c, i, d));
            }
            Err(e) => {
                println!();
                eprintln!("    Failed: {e:#}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!("\n{failed} source(s) failed to repair.");
        std::process::exit(1);
    }
    println!("\nRepaired {} source(s).", corrupt.len());
}

pub async fn doctor(store: Store, args: DoctorArgs) {
    if args.repair {
        repair(store).await;
        return;
    }
    let report = run_doctor(&store).await;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report.to_json()).unwrap_or_default());
    } else {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            println!("◇  Done — {} ok · {} warn · {} fail", report.count(Status::Ok), report.count(Status::Warn), report.count(Status::Fail));
        }
        print_report(&report);
    }
    if report.count(Status::Fail) > 0 || (args.strict && report.count(Status::Warn) > 0) {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_ranges_parse_like_netsh_prints_them() {
        let raw = "\r\nProtocol tcp Port Exclusion Ranges\r\n\r\nStart Port    End Port\r\n----------    --------\r\n     50000       50059     *\r\n     58400       58499\r\n\r\n* - Administered port exclusions.\r\n";
        assert_eq!(parse_port_ranges(raw), vec![(50000, 50059), (58400, 58499)]);
    }

    #[test]
    fn reserved_ports_follow_the_daemons_reading_of_the_port() {
        let ranges = [(58400, 58499)];
        assert_eq!(evaluate_reserved_ports(Some("0"), None, 58451, &ranges).status, Status::Ok);
        let bad = evaluate_reserved_ports(Some("nope"), None, 58451, &ranges);
        assert_eq!((bad.status, bad.message.as_str()), (Status::Warn, "SCRYBE_DAEMON_PORT is set to \"nope\", which is not a valid port — the daemon will FAIL to start"));
        let parsed = evaluate_reserved_ports(Some("58451abc"), None, 58451, &ranges);
        assert!(parsed.message.starts_with("Port 58451 (from SCRYBE_DAEMON_PORT) falls inside a reserved range (58400-58499)"), "{}", parsed.message);
        assert_eq!(evaluate_reserved_ports(None, Some(12345), 58451, &ranges).message, "Port 58451 falls inside a reserved range (58400-58499) — the daemon will bind a different port instead");
        assert_eq!(evaluate_reserved_ports(None, None, 1, &ranges).status, Status::Ok);
    }

    #[test]
    fn checks_serialise_in_todays_key_order_without_empty_fields() {
        let c = warn("a.b", SEC_ENV, "T", "m").data(json!({ "x": 1 }));
        assert_eq!(serde_json::to_string(&c.to_json()).unwrap(), r#"{"id":"a.b","section":"Environment","title":"T","status":"warn","message":"m","data":{"x":1}}"#);
        let c = fail("a.b", SEC_ENV, "T", "m").remedy("r");
        assert_eq!(serde_json::to_string(&c.to_json()).unwrap(), r#"{"id":"a.b","section":"Environment","title":"T","status":"fail","message":"m","remedy":"r"}"#);
    }

    #[test]
    fn template_text_and_truthiness_follow_javascript() {
        assert_eq!(js_text(Some(&json!(8))), "8");
        assert_eq!(js_text(Some(&json!(8.5))), "8.5");
        assert_eq!(js_text(None), "undefined");
        assert!(!truthy(Some(&json!(""))) && !truthy(Some(&json!(0))) && truthy(Some(&json!("x"))));
        assert!(strict_eq(&json!(8), &json!(8.0)) && !strict_eq(&json!(8), &json!("8")));
    }

    #[test]
    fn a_local_load_error_names_the_network_when_it_is_one() {
        assert!(local_load_message("fetch failed").starts_with("Model not cached and no network available."));
        assert_eq!(local_load_message("bad file"), "Local embedder failed to load: bad file");
    }
}
