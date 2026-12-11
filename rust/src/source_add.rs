//! `add_source`. Mirrors `addSourceTool` in `src/tools/source.ts` as it runs inside the server:
//! check the token, save the source, queue its first run.
use crate::gitlab_issues::TicketConfig;
use crate::jobs::{Queue, Request};
use crate::registry;
use crate::{forgejo_issues, github_issues, gitlab_issues};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::sync::Arc;

fn text(a: &Value, key: &str) -> Option<String> {
    a[key].as_str().map(String::from)
}

/// `resolveTicketFields`: the generic fields win over the deprecated `gitlab_*` ones.
pub(crate) fn ticket_fields(a: &Value) -> (String, String, String, String) {
    let alias = |old: &str, new: &str, key: &str| {
        let v = text(a, key);
        if v.is_some() {
            eprintln!("[scrybe] --{old} is deprecated. Use --{new} instead. The --gitlab-* flags will be removed in a future major version.");
        }
        v
    };
    let url = text(a, "url").or(alias("gitlab-url", "url", "gitlab_url"));
    let project = text(a, "project").or(alias("gitlab-project-id", "project", "gitlab_project_id"));
    let token = text(a, "token").or(alias("gitlab-token", "token", "gitlab_token"));
    (text(a, "provider").unwrap_or_else(|| "gitlab".into()), url.unwrap_or_default(), project.unwrap_or_default(), token.unwrap_or_default())
}

/// `buildSourceConfig`.
fn build_config(a: &Value) -> Value {
    match a["source_type"].as_str().unwrap_or("") {
        "code" => {
            let joined = match &a["languages"] {
                Value::Array(l) => l.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
                other => other.as_str().unwrap_or("").to_string(),
            };
            let langs: Vec<&str> = if joined.is_empty() { vec![] } else { joined.split(',').map(crate::jsstr::js_trim).collect() };
            json!({ "type": "code", "root_path": text(a, "root_path").unwrap_or_default(), "languages": langs })
        }
        "ticket" => {
            let (provider, url, project, token) = ticket_fields(a);
            json!({ "type": "ticket", "provider": provider, "base_url": url, "project_id": project, "token": token })
        }
        other => json!({ "type": other }),
    }
}

fn ticket_config(config: &Value) -> TicketConfig {
    let field = |k: &str| config.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    TicketConfig { base_url: field("base_url"), project_id: field("project_id"), token: field("token") }
}

/// `validateToken`: GitHub and Forgejo have their own checks, every other provider is read as GitLab.
pub(crate) async fn validate_token(config: &Value, in_server: bool) -> Result<()> {
    if config["type"] != "ticket" {
        return Ok(());
    }
    let cfg = ticket_config(config);
    if config["provider"] == "github" {
        github_issues::validate_token(&cfg, in_server).await
    } else if config["provider"] == "forgejo" {
        forgejo_issues::validate_token(&cfg, in_server).await
    } else {
        gitlab_issues::validate_token(&cfg, in_server).await
    }
}

/// The ticket token's `${VAR}` a running server might lack: Linux only, and not one every server gets anyway.
pub fn env_ref_to_check(config: &Value) -> Option<String> {
    if !cfg!(target_os = "linux") || config["type"] != "ticket" {
        return None;
    }
    let token = config["token"].as_str()?;
    let name = regex::Regex::new(registry::ENV_REF).ok()?.captures(token)?[1].to_string();
    (!crate::spawn::server_keeps(&name) && !crate::config::in_dot_env(&name)).then_some(name)
}

/// Whether the server in the pidfile lacks `name`; when its environment can't be read, whether config only now references it.
fn running_server_lacks(name: &str, referenced_before: bool) -> bool {
    use crate::spawn::ProcessNames;
    let Some((pid, _)) = crate::ops::pidfile().filter(|(pid, _)| *pid > 0) else { return false };
    match crate::spawn::process_env_names(pid) {
        ProcessNames::Gone => false,
        ProcessNames::Unreadable => !referenced_before,
        ProcessNames::Names(names) => !names.contains(name),
    }
}

/// Says on stderr when the running server can't read the token just saved.
pub fn warn_if_server_lacks(name: &str, referenced_before: bool) {
    if running_server_lacks(name, referenced_before) {
        eprintln!("[scrybe] warning: the running daemon doesn't have {name}, so it can't read this source's token. Run `scrybe daemon stop`; the next scrybe call starts a daemon that has {name} if that call's environment does. To avoid this, name the variable SCRYBE_<something>, list it in SCRYBE_DAEMON_ENV_PASSTHROUGH, or put it in {}/.env.", crate::config::data_dir().display());
    }
}

/// What `add` settles before it writes anything: the embedding setup and the token are fine.
pub async fn prepare(a: &Value) -> Result<Value> {
    let status = registry::embedding_status();
    if status["config_error"] == true {
        bail!("{}", status["config_error_message"].as_str().unwrap_or("embedding config error"));
    }
    let config = build_config(a);
    validate_token(&config, crate::config::in_server()).await?;
    Ok(config)
}

/// Saves the source `prepare` approved.
pub fn save(a: &Value, config: Value) -> Result<()> {
    let (project, source_id) = (text(a, "project_id").unwrap_or_default(), text(a, "source_id").unwrap_or_default());
    registry::add_source(&project, json!({ "source_id": source_id, "source_config": config }))
}

pub async fn add(queue: &Arc<Queue>, a: &Value, refuse: impl FnOnce() -> Result<()>) -> Result<Value> {
    let config = prepare(a).await?;
    save(a, config)?;
    if let Err(e) = refuse() {
        // A source that was never indexed must not stay registered.
        let _ = crate::manage::remove_source(queue, a).await;
        return Err(e);
    }
    submit(queue, &text(a, "project_id").unwrap_or_default(), &text(a, "source_id").unwrap_or_default())
}

/// What is said of a saved source when the queue has no room for its first run.
pub const QUEUE_FULL: &str = "Reindex not queued: the daemon queue is full. Run reindex_source later.";

/// Queues the first run of a saved source.
pub fn submit(queue: &Arc<Queue>, project: &str, source_id: &str) -> Result<Value> {
    let (project, source_id) = (project.to_string(), source_id.to_string());
    let r = queue.submit(Request { project: project.clone(), source: Some(source_id.clone()), manual: true, ..Default::default() });
    if r.status == "rejected" {
        return Ok(json!({ "ok": true, "project_id": project, "source_id": source_id, "job_id": r.job_id, "status": "rejected", "message": QUEUE_FULL }));
    }
    let mut out = json!({ "ok": true, "project_id": project, "source_id": source_id, "job_id": r.job_id, "status": r.status });
    if let Some(q) = r.queue_position {
        out["queue_position"] = json!(q);
    }
    if r.duplicate_of_pending {
        out["duplicate_of_pending"] = json!(true);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Receiver};

    /// Answers one request with `status` and an empty JSON object. Returns its address and the request it saw.
    fn serve_once(status: &'static str) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
            }
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}");
            let _ = tx.send(String::from_utf8_lossy(&seen).to_lowercase());
        });
        (url, rx)
    }

    fn ticket(provider: &str, url: &str, token: &str) -> Value {
        json!({ "type": "ticket", "provider": provider, "base_url": url, "project_id": "acme/widgets", "token": token })
    }

    #[tokio::test]
    async fn github_checks_the_user_endpoint_with_the_token() {
        let (url, seen) = serve_once("200 OK");
        validate_token(&ticket("github", &url, "literal-token"), true).await.unwrap();
        let request = seen.recv().unwrap();
        assert!(request.starts_with("get /user http/1.1"), "{request}");
        assert!(request.contains("authorization: bearer literal-token"));
        assert!(request.contains("accept: application/vnd.github+json"));
        assert!(request.contains("x-github-api-version: 2022-11-28"));
    }

    #[tokio::test]
    async fn github_refuses_a_rejected_token_with_the_scopes_to_grant() {
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let (url, _) = serve_once(status);
            let e = validate_token(&ticket("github", &url, "t"), true).await.unwrap_err().to_string();
            let code = &status[..3];
            assert_eq!(e, format!("GitHub token for project \"acme/widgets\" is invalid or lacks required permissions (HTTP {code}). Ensure the token has Issues: Read-only and Metadata: Read-only scopes (fine-grained PAT) or repo/public_repo (classic PAT)."));
        }
    }

    #[tokio::test]
    async fn github_names_any_other_failure() {
        let (url, _) = serve_once("500 Internal Server Error");
        let e = validate_token(&ticket("github", &url, "t"), true).await.unwrap_err().to_string();
        assert_eq!(e, "GitHub API error 500 Internal Server Error during token validation");
    }

    #[tokio::test]
    async fn gitlab_reads_the_project_with_the_token() {
        let (url, seen) = serve_once("200 OK");
        validate_token(&ticket("gitlab", &url, "literal-token"), true).await.unwrap();
        let request = seen.recv().unwrap();
        assert!(request.starts_with("get /api/v4/projects/acme%2fwidgets http/1.1"), "{request}");
        assert!(request.contains("authorization: bearer literal-token"));
    }

    #[tokio::test]
    async fn gitlab_refuses_a_rejected_token_with_the_fix() {
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let (url, _) = serve_once(status);
            let e = validate_token(&ticket("gitlab", &url, "t"), true).await.unwrap_err().to_string();
            let code = &status[..3];
            assert_eq!(e, format!("GitLab token for project \"acme/widgets\" is expired or invalid (HTTP {code}). Update it with: scrybe update-source --project-id acme/widgets --source-id <source-id> --gitlab-token <new-token>"));
        }
    }

    #[tokio::test]
    async fn forgejo_reads_the_repository_with_the_token() {
        let (url, seen) = serve_once("200 OK");
        validate_token(&ticket("forgejo", &format!("{url}/"), "literal-token"), true).await.unwrap();
        let request = seen.recv().unwrap();
        assert!(request.starts_with("get /api/v1/repos/acme/widgets http/1.1"), "{request}");
        assert!(request.contains("authorization: token literal-token"));
        assert!(request.contains("accept: application/json"));
    }

    #[tokio::test]
    async fn forgejo_refuses_a_rejected_token_or_a_missing_repository() {
        for status in ["401 Unauthorized", "403 Forbidden", "404 Not Found"] {
            let (url, _) = serve_once(status);
            let e = validate_token(&ticket("forgejo", &url, "t"), true).await.unwrap_err().to_string();
            let code = &status[..3];
            assert_eq!(e, format!("Forgejo token for project \"acme/widgets\" cannot read the repository (HTTP {code}). Check the owner/repo name and that the token has the read:issue and read:repository scopes."));
        }
        let (url, _) = serve_once("500 Internal Server Error");
        let e = validate_token(&ticket("forgejo", &url, "t"), true).await.unwrap_err().to_string();
        assert_eq!(e, "Forgejo API error 500 Internal Server Error during token validation");
    }

    #[tokio::test]
    async fn forgejo_needs_a_url_and_an_owner_and_repo() {
        let e = validate_token(&ticket("forgejo", "", "t"), true).await.unwrap_err().to_string();
        assert_eq!(e, "Forgejo source needs a base URL (the instance root, e.g. https://git.example.com)");
        let mut cfg = ticket("forgejo", "http://127.0.0.1:1", "t");
        cfg["project_id"] = json!("acme");
        let e = validate_token(&cfg, true).await.unwrap_err().to_string();
        assert_eq!(e, "Forgejo project must be \"owner/repo\", got \"acme\"");
    }

    #[tokio::test]
    async fn an_unset_variable_is_told_to_the_caller_before_any_request() {
        let token = "${SCRYBE_TEST_TOKEN_THAT_IS_NOT_SET}";
        for provider in ["github", "gitlab", "forgejo"] {
            let e = validate_token(&ticket(provider, "http://127.0.0.1:1", token), true).await.unwrap_err();
            assert!(e.downcast_ref::<registry::CallerFacing>().is_some());
            let label = match provider {
                "github" => "GitHub",
                "forgejo" => "Forgejo",
                _ => "GitLab",
            };
            assert!(e.to_string().starts_with(&format!("Token for {label} source \"acme/widgets\" references env var SCRYBE_TEST_TOKEN_THAT_IS_NOT_SET which is not set. Set it in your environment or in <DATA_DIR>/.env: SCRYBE_TEST_TOKEN_THAT_IS_NOT_SET=<your-token>. The daemon only")), "{e}");
        }
    }

    #[test]
    fn the_remedy_is_empty_outside_the_server_and_names_the_variable_inside() {
        assert_eq!(registry::env_ref_remedy("X_TOKEN", true, false), "");
        let inside = registry::env_ref_remedy("X_TOKEN", true, true);
        assert!(inside.starts_with(". The daemon only "), "{inside}");
        assert!(inside.contains("X_TOKEN"));
        assert!(inside.contains("scrybe daemon stop"));
    }

    #[test]
    fn a_token_that_is_not_a_reference_is_named_as_it_is() {
        let e = registry::unset_token_error("GitLab", "7", "plain", true).to_string();
        assert_eq!(e, "Token for GitLab source \"7\" references env var plain which is not set. Set it in your environment or in <DATA_DIR>/.env: plain=<your-token>");
    }

    #[test]
    fn only_a_ticket_token_the_server_might_lack_is_checked() {
        let check = |kind: &str, token: &str| env_ref_to_check(&json!({ "type": kind, "token": token }));
        let expected = cfg!(target_os = "linux").then(|| "GITLAB_PAT_X".to_string());
        assert_eq!(check("ticket", "${GITLAB_PAT_X}"), expected);
        assert_eq!(check("ticket", "${SCRYBE_GITLAB_TOKEN}"), None);
        assert_eq!(check("ticket", "literal"), None);
        assert_eq!(check("code", "${GITLAB_PAT_X}"), None);
    }

    #[test]
    fn a_ticket_source_defaults_to_gitlab_and_the_old_names_still_work() {
        let c = build_config(&json!({ "source_type": "ticket", "gitlab_url": "https://a.example.invalid", "gitlab_project_id": "7", "gitlab_token": "${T}" }));
        assert_eq!(c, json!({ "type": "ticket", "provider": "gitlab", "base_url": "https://a.example.invalid", "project_id": "7", "token": "${T}" }));
        let c = build_config(&json!({ "source_type": "ticket", "provider": "github", "url": "u", "gitlab_url": "old", "project": "acme/widgets" }));
        assert_eq!(c["base_url"], "u");
        assert_eq!(c["token"], "");
    }

    #[test]
    fn a_code_source_takes_its_languages_as_a_list_or_a_string() {
        let c = build_config(&json!({ "source_type": "code", "root_path": "/r", "languages": ["ts", " vue "] }));
        assert_eq!(c, json!({ "type": "code", "root_path": "/r", "languages": ["ts", "vue"] }));
        assert_eq!(build_config(&json!({ "source_type": "code", "root_path": "/r", "languages": "py, go" }))["languages"], json!(["py", "go"]));
        assert_eq!(build_config(&json!({ "source_type": "code" }))["languages"], json!([]));
    }
}
