//! `scrybe ignore`: pick a source, edit its private ignore file, then index it again. Mirrors
//! `src/onboarding/ignore-wizard.ts` and `src/editor.ts`.
use crate::hooks::lexical;
use crate::manage::{count_rules, ignore_path, load};
use crate::prompt::{self, Choice};
use crate::registry;
use anyhow::Result;
use serde_json::json;
use std::path::Path;
use std::process::Command;

fn rule_hint(count: usize) -> String {
    match count {
        0 => "no rules".into(),
        1 => "1 rule".into(),
        n => format!("{n} rules"),
    }
}

fn template(project: &str, source: &str) -> String {
    format!(
        "# Private ignore rules for {project}/{source}
#
# Applied additively on top of:
#   - built-in skip rules (node_modules, .git, etc.)
#   - .gitignore (already excluded from indexing)
#   - committed .scrybeignore (if present)
#
# Same syntax as .gitignore — one pattern per line:
#   vendor/                  # exclude a directory
#   *.generated.ts           # exclude by glob
#   !docs/important.md       # override .gitignore / .scrybeignore
#
# This file lives in scrybe's DATA_DIR and is never committed.
"
    )
}

/// The path as compared: absolute, and in lower case on Windows.
fn comparable(path: &Path) -> String {
    let p = lexical(&std::path::absolute(path).unwrap_or_else(|_| path.into())).to_string_lossy().into_owned();
    if cfg!(windows) { p.to_lowercase() } else { p }
}

fn holds(root: &str, dir: &str) -> bool {
    dir.strip_prefix(root).is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
}

/// Runs the user's editor on the file and waits for it. The path is quoted, so one with a space in it opens too.
fn open_editor(path: &Path) {
    let chosen = ["VISUAL", "EDITOR"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
    let (name, mut cmd) = match chosen.or_else(|| cfg!(windows).then(|| "notepad.exe".into())) {
        Some(editor) => {
            #[cfg(windows)]
            let cmd = {
                use std::os::windows::process::CommandExt;
                let mut c = Command::new("cmd.exe");
                c.raw_arg(format!("/d /s /c \"{editor} \"{}\"\"", path.display()));
                c
            };
            #[cfg(not(windows))]
            let cmd = {
                let mut c = Command::new("/bin/sh");
                c.arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(path);
                c
            };
            (editor, cmd)
        }
        None if cfg!(target_os = "macos") => {
            let mut c = Command::new("open");
            c.arg("-t").arg(path);
            ("open".into(), c)
        }
        None => {
            let mut c = Command::new("nano");
            c.arg(path);
            ("nano".into(), c)
        }
    };
    if let Err(e) = cmd.status() {
        eprintln!("[scrybe] Could not launch editor '{name}': {e}");
    }
}

async fn reindex(project: &str, source: &str) {
    let by_hand = format!("scrybe index -P {project} -S {source}");
    let Some(port) = crate::ops::pidfile().and_then(|(_, port)| u16::try_from(port).ok()).filter(|p| *p > 0) else {
        return prompt::info(&format!("Daemon not running. To apply rules now:\n  {by_hand}"));
    };
    let Ok(sent) = crate::cli::post(port, "/kick", &json!({ "projectId": project, "sourceId": source, "mode": "incremental", "manual": true })).await else {
        return prompt::info(&format!("To apply rules now:\n  {by_hand}"));
    };
    let job = &sent["jobs"][0];
    let id = job["jobId"].as_str().unwrap_or("undefined");
    if job["quarantined"] == true {
        prompt::warn(&format!("Daemon dropped the reindex: restarts kept interrupting this source (job {id} gave up). Run manually: {by_hand}"));
    } else if job["status"] == "rejected" {
        prompt::warn(&format!("Daemon queue is full. Run manually: {by_hand}"));
    } else if job.is_object() {
        prompt::success(&format!("Enqueued reindex job {id}."));
    } else {
        prompt::warn(&format!("Daemon returned no job — run manually: {by_hand}"));
    }
}

pub async fn run() -> Result<()> {
    let projects = registry::list_projects();
    if projects.is_empty() {
        prompt::warn("No registered projects found. Run 'scrybe init' or 'scrybe project add' first.");
        return Ok(());
    }
    let code_sources = |p: &registry::Project| -> Vec<(String, usize)> {
        p.sources.iter().filter(|s| s.source_config["type"] == "code").map(|s| (s.source_id.clone(), count_rules(load(&ignore_path(&p.id, &s.source_id)).as_deref()))).collect()
    };
    let cwd = comparable(&std::env::current_dir()?);
    let here = projects.iter().find(|p| p.sources.iter().any(|s| s.source_config["type"] == "code" && s.source_config["root_path"].as_str().is_some_and(|r| holds(&comparable(Path::new(r)), &cwd))));

    prompt::intro("Private ignore rules — per-source, stored in DATA_DIR (never committed)");
    let project = if let Some(p) = here {
        prompt::info(&format!("Project: {} (detected from current directory)", p.id));
        p
    } else if let [only] = projects.as_slice() {
        prompt::info(&format!("Project: {}", only.id));
        only
    } else {
        let options: Vec<Choice> = projects
            .iter()
            .map(|p| {
                let sources: Vec<String> = code_sources(p).iter().map(|(id, n)| format!("{id} ({})", rule_hint(*n))).collect();
                Choice::new(&p.id, &p.id, Some(&if sources.is_empty() { "no code sources".into() } else { sources.join(", ") }))
            })
            .collect();
        let Some(chosen) = prompt::select("Which project?", &options, &projects[0].id) else {
            prompt::cancel("Aborted.");
            return Ok(());
        };
        projects.iter().find(|p| p.id == chosen).unwrap_or(&projects[0])
    };

    let sources = code_sources(project);
    let source = match sources.as_slice() {
        [] => {
            prompt::warn(&format!("Project '{}' has no code sources. Private ignore rules only apply to code sources.", project.id));
            return Ok(());
        }
        [(only, _)] => only.clone(),
        [(first, _), ..] => {
            let options: Vec<Choice> = sources.iter().map(|(id, n)| Choice::new(id, id, Some(&rule_hint(*n)))).collect();
            let Some(chosen) = prompt::select("Which source?", &options, first) else {
                prompt::cancel("Aborted.");
                return Ok(());
            };
            chosen
        }
    };

    let path = ignore_path(&project.id, &source);
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, template(&project.id, &source))?;
    }
    prompt::message(&format!("Opening editor at {}", path.display()));
    prompt::info("(Close the editor window to continue.)");
    open_editor(&path);

    let rules = count_rules(load(&path).as_deref());
    if rules == 0 {
        prompt::info("No rules in file (comment-only or empty). No reindex needed.");
        prompt::outro("Done. Run 'scrybe ignore' again to add rules.");
        return Ok(());
    }
    match prompt::confirm(&format!("Reindex {}/{source} now to apply changes? ({})", project.id, rule_hint(rules)), true) {
        None => {
            prompt::outro("Done (no reindex scheduled).");
            return Ok(());
        }
        Some(true) => reindex(&project.id, &source).await,
        Some(false) => prompt::info(&format!("Rules saved. To apply later:\n  scrybe index -P {} -S {source}", project.id)),
    }
    prompt::outro("Done.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_inside_the_root_belongs_to_it() {
        assert!(holds("/a/b", "/a/b") && holds("/a/b", "/a/b/c") && holds(r"c:\a", r"c:\a\b"));
        assert!(!holds("/a/b", "/a/bc") && !holds("/a/b", "/a"));
    }
}
