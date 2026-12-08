//! The Forgejo / Gitea issues ticket source (`/api/v1`). Mirrors `src/plugins/forgejo-issues.ts`.
use crate::chunk::Sizes;
use crate::embed_api::client;
use crate::github_issues::{delay, header, login, names, parse_int};
use crate::gitlab_issues::{encode_uri_component, fetch_error, field_str, js_str, ticket_config, truthy, Emit, KnowledgeChunk, Meta, TicketConfig};
use crate::jsstr::{js_trim, normalize_content};
use crate::registry::{resolve_env_ref, unset_token_error, Source};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;

/// Gitea caps list pages at its MAX_RESPONSE_ITEMS, 50 by default.
const PAGE_SIZE: usize = 50;
const SCOPES: &str = "Ensure the token has the read:issue and read:repository scopes.";

/// `forgejoApiBase`: the instance root or a URL already ending in /api/v1.
fn api_base(base_url: &str) -> Result<String> {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("Forgejo source needs a base URL (the instance root, e.g. https://git.example.com)");
    }
    Ok(if trimmed.ends_with("/api/v1") { trimmed.to_string() } else { format!("{trimmed}/api/v1") })
}

/// `owner/repo`, each part URL-encoded; anything after a second slash is ignored.
fn repo_path(project_id: &str) -> Result<String> {
    let mut parts = project_id.split('/');
    let (owner, repo) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if owner.is_empty() || repo.is_empty() {
        bail!("Forgejo project must be \"owner/repo\", got \"{project_id}\"");
    }
    Ok(format!("{}/{}", encode_uri_component(owner), encode_uri_component(repo)))
}

/// Gitea sends `pull_request: null` on plain issues and an object on pull requests.
fn is_pull_request(issue: &Value) -> bool {
    !matches!(issue.get("pull_request"), None | Some(Value::Null))
}

fn get(url: &str, token: &str) -> reqwest::RequestBuilder {
    client().get(url).header("Authorization", format!("token {token}")).header("Accept", "application/json")
}

async fn forgejo_fetch(url: &str, token: &str, project_id: &str) -> Result<Value> {
    let max_retries = 3;
    let mut attempt = 0;
    loop {
        let res = get(url, token).send().await.map_err(|e| fetch_error(url, &e))?;
        let status = res.status().as_u16();
        if status == 401 || status == 403 {
            bail!("Forgejo token for project \"{project_id}\" is invalid or lacks access (HTTP {status}). {SCOPES}");
        }
        if status == 404 {
            bail!("Forgejo API error 404 Not Found for {url}");
        }
        if !res.status().is_success() {
            let error = anyhow!("Forgejo API error {status} {} for {url}", res.status().canonical_reason().unwrap_or(""));
            if attempt < max_retries {
                let after = parse_int(&header(&res, "Retry-After").unwrap_or_default());
                delay(if after.is_finite() { after * 1000.0 } else { 1000.0 * f64::from(attempt + 1) }).await;
                attempt += 1;
                continue;
            }
            return Err(error);
        }
        return crate::http::json_body(res).await;
    }
}

async fn fetch_all_issue_pages(base_url: &str, token: &str, project_id: &str) -> Result<Vec<Value>> {
    let mut results = vec![];
    let mut page = 1;
    loop {
        let batch = forgejo_fetch(&format!("{base_url}&limit={PAGE_SIZE}&page={page}"), token, project_id).await?;
        let Value::Array(items) = batch else { bail!("batch is not iterable") };
        let n = items.len();
        results.extend(items);
        if n < PAGE_SIZE {
            break;
        }
        page += 1;
    }
    Ok(results)
}

/// `validateForgejoToken`: one authenticated read of the repository, as `scrybe source add` does before saving.
pub async fn validate_token(cfg: &TicketConfig, in_daemon: bool) -> Result<()> {
    let token = resolve_env_ref(&cfg.token).map_err(|_| unset_token_error("Forgejo", &cfg.project_id, &cfg.token, in_daemon))?;
    let url = format!("{}/repos/{}", api_base(&cfg.base_url)?, repo_path(&cfg.project_id)?);
    let res = get(&url, &token).send().await.map_err(|e| fetch_error(&url, &e))?;
    let status = res.status().as_u16();
    if matches!(status, 401 | 403 | 404) {
        bail!("Forgejo token for project \"{}\" cannot read the repository (HTTP {status}). Check the owner/repo name and that the token has the read:issue and read:repository scopes.", cfg.project_id);
    }
    if !res.status().is_success() {
        bail!("Forgejo API error {status} {} during token validation", res.status().canonical_reason().unwrap_or(""));
    }
    Ok(())
}

/// `serializeIssueMetadata`: as GitHub's, but the milestone's date comes from `due_on`.
fn serialize_issue_metadata(issue: &Value) -> Result<Meta> {
    let milestone = match issue.get("milestone").filter(|m| truthy(m)) {
        Some(m) => {
            let due = match m.get("due_on") {
                None | Some(Value::Null) => "null".to_string(),
                Some(d) => d.to_string(),
            };
            match m.get("title") {
                Some(t) => format!("{{\"title\":{t},\"due_date\":{due}}}"),
                None => format!("{{\"due_date\":{due}}}"),
            }
        }
        None => String::new(),
    };
    Ok(Meta {
        state: field_str(issue, "state"),
        labels: names(issue.get("labels"), "name")?,
        assignees: names(issue.get("assignees"), "login")?,
        milestone,
        confidential: "false".into(),
    })
}

/// `scanSources`: issue key to `updated_at`, pull requests left out, first-seen order, the last value winning.
pub async fn scan_sources(project_id: &str, source: &Source, cursor: Option<&str>) -> Result<Vec<(String, String)>> {
    let cfg = ticket_config(source)?;
    let token = resolve_env_ref(&cfg.token)?;
    let api = api_base(&cfg.base_url)?;
    let since = match cursor.filter(|c| !c.is_empty()) {
        Some(c) => {
            let at = chrono::DateTime::parse_from_rfc3339(c).map_err(|_| anyhow!("Invalid time value"))?;
            Some((at.to_utc() - chrono::Duration::seconds(60)).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        }
        None => None,
    };
    let mut url = format!("{api}/repos/{}/issues?state=all&type=issues", repo_path(&cfg.project_id)?);
    if let Some(s) = since {
        url.push_str(&format!("&since={}", encode_uri_component(&s)));
    }
    let issues = fetch_all_issue_pages(&url, &token, project_id).await?;
    let mut map: Vec<(String, String)> = vec![];
    for issue in &issues {
        if is_pull_request(issue) {
            continue;
        }
        let key = format!("issues/{}", field_str(issue, "number"));
        let updated = field_str(issue, "updated_at");
        match map.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = updated,
            None => map.push((key, updated)),
        }
    }
    Ok(map)
}

/// One issue's chunks, or None for a 404, which `fetchChunks` skips with a warning. The caller sleeps
/// 50 ms after each issue it consumed.
pub async fn fetch_issue_chunks(project_id: &str, source: &Source, key: &str, sizes: Sizes) -> Result<Option<Vec<KnowledgeChunk>>> {
    let cfg = ticket_config(source)?;
    let token = resolve_env_ref(&cfg.token)?;
    let api = api_base(&cfg.base_url)?;
    let repo = repo_path(&cfg.project_id)?;
    let number = key.replacen("issues/", "", 1);
    let issue_url = format!("{api}/repos/{repo}/issues/{number}");
    match build_chunks(project_id, source, &token, &issue_url, sizes).await {
        Err(e) if e.to_string().contains("404") => {
            eprintln!("[scrybe] Forgejo issue '{key}' not found (404) — skipping");
            Ok(None)
        }
        other => other.map(Some),
    }
}

async fn build_chunks(project_id: &str, source: &Source, token: &str, issue_url: &str, sizes: Sizes) -> Result<Vec<KnowledgeChunk>> {
    // The comments endpoint is unpaginated in Gitea 1.22: one call returns them all.
    let comments_url = format!("{issue_url}/comments");
    let (issue, comments) = futures::join!(forgejo_fetch(issue_url, token, project_id), forgejo_fetch(&comments_url, token, project_id));
    let (issue, comments) = (issue?, comments?);
    if is_pull_request(&issue) {
        return Ok(vec![]);
    }
    let meta = serialize_issue_metadata(&issue)?;
    let emit = Emit { project_id, source_id: &source.source_id, meta: &meta, sizes };
    let number = field_str(&issue, "number");
    let html_url = field_str(&issue, "html_url");
    let updated_at = field_str(&issue, "updated_at");
    let title = field_str(&issue, "title");
    let body = match issue.get("body") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => js_trim(s).to_string(),
        Some(_) => bail!("issue.body?.trim is not a function"),
    };
    let text = normalize_content(js_trim(&format!("# {title}\n\n{body}")));
    let mut out = emit.chunks(&format!("issues/{number}"), &text, &login(&issue), &updated_at, "ticket", &html_url);
    let comments = match comments {
        Value::Null => vec![],
        Value::Array(items) => items,
        _ => bail!("comments is not iterable"),
    };
    for comment in &comments {
        let raw = match comment {
            Value::Null => bail!("Cannot read properties of null (reading 'body')"),
            c => match c.get("body") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                Some(_) => bail!("comment.body?.trim is not a function"),
            },
        };
        let text = normalize_content(js_trim(raw));
        if text.is_empty() {
            continue;
        }
        let id = field_str(comment, "id");
        let created = comment.get("created_at").filter(|c| truthy(c)).map_or_else(|| updated_at.clone(), js_str);
        let url = comment.get("html_url").filter(|u| truthy(u)).map_or_else(|| format!("{html_url}#issuecomment-{id}"), js_str);
        out.extend(emit.chunks(&format!("issues/{number}#comment_{id}"), &text, &login(comment), &created, "ticket_comment", &url));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_api_base_takes_the_instance_root_or_the_api_url() {
        assert_eq!(api_base("https://git.example.com").unwrap(), "https://git.example.com/api/v1");
        assert_eq!(api_base("https://git.example.com//").unwrap(), "https://git.example.com/api/v1");
        assert_eq!(api_base("https://git.example.com/api/v1/").unwrap(), "https://git.example.com/api/v1");
        assert_eq!(api_base("/").unwrap_err().to_string(), "Forgejo source needs a base URL (the instance root, e.g. https://git.example.com)");
    }

    #[test]
    fn repo_path_needs_both_parts_and_encodes_them() {
        assert_eq!(repo_path("acme/widgets").unwrap(), "acme/widgets");
        assert_eq!(repo_path("acme/widgets/extra").unwrap(), "acme/widgets");
        assert_eq!(repo_path("a b/c#d").unwrap(), "a%20b/c%23d");
        assert_eq!(repo_path("acme").unwrap_err().to_string(), "Forgejo project must be \"owner/repo\", got \"acme\"");
        assert!(repo_path("/widgets").is_err());
    }

    #[test]
    fn a_null_pull_request_is_a_plain_issue() {
        assert!(!is_pull_request(&json!({ "number": 1, "pull_request": null })));
        assert!(!is_pull_request(&json!({ "number": 1 })));
        assert!(is_pull_request(&json!({ "number": 1, "pull_request": { "merged": false } })));
    }

    #[test]
    fn the_milestone_date_comes_from_due_on() {
        let m = serialize_issue_metadata(&json!({ "state": "open", "milestone": { "title": "v1", "due_on": "2026-12-31T00:00:00Z" }, "labels": null, "assignees": [{ "login": "me" }] })).unwrap();
        assert_eq!(m.milestone, "{\"title\":\"v1\",\"due_date\":\"2026-12-31T00:00:00Z\"}");
        assert_eq!((m.labels.as_str(), m.assignees.as_str()), ("[]", "[\"me\"]"));
        let m = serialize_issue_metadata(&json!({ "state": "closed", "milestone": { "title": "v2", "due_on": null } })).unwrap();
        assert_eq!(m.milestone, "{\"title\":\"v2\",\"due_date\":null}");
        assert_eq!(serialize_issue_metadata(&json!({ "milestone": null })).unwrap().milestone, "");
    }
}
