//! The git hooks that tell the server about commits, checkouts and merges. Mirrors `src/daemon/hooks.ts`.
use crate::cli::say;
use crate::mcp_config::create_backup;
use anyhow::Result;
use clap::Subcommand;
use std::path::{Component, Path, PathBuf};

const BEGIN: &str = "# >>> scrybe >>>";
const END: &str = "# <<< scrybe <<<";
const NAMES: [&str; 4] = ["post-commit", "post-checkout", "post-merge", "post-rewrite"];

#[derive(Subcommand)]
pub enum HookAction {
    /// Install scrybe daemon hooks in a git repo
    Install {
        /// Project identifier (passed to daemon refresh)
        #[arg(short = 'P', long = "project-id", value_name = "id")]
        project_id: String,
        /// Path to the git repo root (default: current directory)
        #[arg(long, value_name = "path")]
        repo: Option<PathBuf>,
    },
    /// Remove scrybe daemon hooks from a git repo
    Uninstall {
        /// Path to the git repo root (default: current directory)
        #[arg(long, value_name = "path")]
        repo: Option<PathBuf>,
    },
}

/// The path with `.` and `..` worked out by name alone.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::RootDir)) => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn hooks_dir(repo: &Path) -> PathBuf {
    lexical(repo).join(".git").join("hooks")
}

fn has_block(content: &[u8]) -> bool {
    content.windows(BEGIN.len()).any(|w| w == BEGIN.as_bytes())
}

/// The hook with the block at its end, or `None` when it is already there.
fn with_block(existing: Option<&[u8]>, program: &str, project: &str) -> Option<Vec<u8>> {
    let block = format!("{BEGIN}\n\"{program}\" daemon kick --project-id \"{project}\" 2>/dev/null || true\n{END}\n");
    let mut out = match existing {
        Some(c) if has_block(c) => return None,
        Some(c) if !c.trim_ascii().is_empty() => c.to_vec(),
        _ => b"#!/bin/sh".to_vec(),
    };
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend(block.bytes());
    Some(out)
}

/// `stripMarkerBlock`. Runs of blank lines anywhere in the file shrink to one, as today.
fn without_block(content: &[u8]) -> Vec<u8> {
    let mut inside = false;
    let mut kept: Vec<&[u8]> = vec![];
    for line in content.split(|b| *b == b'\n') {
        match line.trim_ascii_end() {
            l if l == BEGIN.as_bytes() => inside = true,
            l if l == END.as_bytes() => inside = false,
            _ if !inside => kept.push(line),
            _ => {}
        }
    }
    let mut out: Vec<u8> = vec![];
    for b in kept.join(&b'\n') {
        if b != b'\n' || !out.ends_with(b"\n\n") {
            out.push(b);
        }
    }
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out
}

fn install(dir: &Path, project: &str) -> Result<(Vec<&'static str>, Vec<&'static str>)> {
    let program = std::env::current_exe()?;
    std::fs::create_dir_all(dir)?;
    let (mut installed, mut skipped) = (vec![], vec![]);
    for name in NAMES {
        let path = dir.join(name);
        let existing = if path.exists() { Some(std::fs::read(&path)?) } else { None };
        let Some(content) = with_block(existing.as_deref(), &program.to_string_lossy(), project) else {
            skipped.push(name);
            continue;
        };
        std::fs::write(&path, content)?;
        make_executable(&path);
        installed.push(name);
    }
    Ok((installed, skipped))
}

pub fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The hooks of a repo that hold the block; one that can't be read doesn't count.
pub fn installed_in(repo: &Path) -> Vec<PathBuf> {
    let dir = hooks_dir(repo);
    NAMES.iter().map(|n| dir.join(n)).filter(|p| std::fs::read(p).is_ok_and(|c| has_block(&c))).collect()
}

/// Takes the block out of every hook that has it: each hook with its backup, and the hooks without one.
pub fn uninstall(repo: &Path) -> Result<(Vec<(PathBuf, PathBuf)>, Vec<&'static str>)> {
    let dir = hooks_dir(repo);
    let (mut removed, mut not_found) = (vec![], vec![]);
    for name in NAMES {
        let path = dir.join(name);
        let content = if path.exists() { std::fs::read(&path)? } else { vec![] };
        if !has_block(&content) {
            not_found.push(name);
            continue;
        }
        let backup = create_backup(&path)?;
        std::fs::write(&path, without_block(&content))?;
        removed.push((path, backup));
    }
    Ok((removed, not_found))
}

pub fn run(action: HookAction) -> Result<()> {
    let root = |repo: Option<PathBuf>| repo.map_or_else(std::env::current_dir, Ok);
    match action {
        HookAction::Install { project_id, repo } => {
            let (installed, skipped) = install(&hooks_dir(&root(repo)?), &project_id)?;
            if !installed.is_empty() {
                say(&format!("Installed hooks: {}", installed.join(", ")));
            }
            if !skipped.is_empty() {
                say(&format!("Already installed (skipped): {}", skipped.join(", ")));
            }
        }
        HookAction::Uninstall { repo } => {
            let (removed, not_found) = uninstall(&root(repo)?)?;
            if !removed.is_empty() {
                let list = |of: fn(&(PathBuf, PathBuf)) -> &PathBuf| removed.iter().map(|r| of(r).display().to_string()).collect::<Vec<_>>().join(", ");
                say(&format!("Removed scrybe block from: {}", list(|r| &r.0)));
                say(&format!("Backups: {}", list(|r| &r.1)));
            }
            if !not_found.is_empty() {
                say(&format!("No scrybe block found in: {}", not_found.join(", ")));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_keeps_what_it_had_and_gets_it_back() {
        let add = |c: Option<&str>| with_block(c.map(str::as_bytes), "/bin/scrybe", "p 1").map(|v| String::from_utf8(v).unwrap());
        let block = "# >>> scrybe >>>\n\"/bin/scrybe\" daemon kick --project-id \"p 1\" 2>/dev/null || true\n# <<< scrybe <<<\n";
        assert_eq!(add(None).unwrap(), format!("#!/bin/sh\n{block}"));
        assert_eq!(add(Some(" \n")).unwrap(), format!("#!/bin/sh\n{block}"));
        let own = "#!/bin/bash\necho hi";
        let both = add(Some(own)).unwrap();
        assert_eq!(both, format!("{own}\n{block}"));
        assert_eq!(add(Some(&both)), None);
        assert_eq!(without_block(both.as_bytes()), format!("{own}\n").as_bytes());
        assert_eq!(without_block(b"a\n\n# >>> scrybe >>>  \nx\n# <<< scrybe <<<\r\n\n\nb\n\n\n\nc\xff"), b"a\n\nb\n\nc\xff\n");
    }

    #[test]
    fn the_folder_is_worked_out_as_node_does() {
        let sep = |p: &str| PathBuf::from(p);
        assert_eq!(hooks_dir(Path::new(".")), sep(".git/hooks"));
        assert_eq!(hooks_dir(Path::new("./a/../b/")), sep("b/.git/hooks"));
        assert_eq!(hooks_dir(Path::new("../b")), sep("../b/.git/hooks"));
    }
}
