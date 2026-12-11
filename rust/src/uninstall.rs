//! `scrybe uninstall`: everything scrybe put on this machine except the program itself. Mirrors `src/uninstall.ts`.
use crate::mcp_config::{self, ConfigFile};
use crate::{autostart, config, hooks, ops, registry};
use clap::Args;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Args)]
pub struct UninstallArgs {
    /// Show the plan and exit without making any changes
    #[arg(long = "dry-run")]
    dry_run: bool,
    /// Skip confirmation prompt (for CI/scripting)
    #[arg(short = 'y', long)]
    yes: bool,
}

struct Plan {
    /// The server's process and how many jobs it has.
    server: Option<(i64, i64)>,
    autostart: Option<&'static str>,
    /// Every client config, and whether it names scrybe.
    configs: Vec<(ConfigFile, bool)>,
    hooks: Vec<(PathBuf, Vec<PathBuf>)>,
    data: PathBuf,
    data_bytes: u64,
    projects: usize,
}

async fn jobs_of(port: i64) -> Option<i64> {
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build().ok()?;
    let status: serde_json::Value = client.get(format!("http://127.0.0.1:{port}/status")).send().await.ok()?.error_for_status().ok()?.json().await.ok()?;
    Some(status["queue"]["active"].as_i64()? + status["queue"]["pending"].as_i64()?)
}

async fn plan() -> Plan {
    let server = match ops::pidfile().filter(|(_, port)| *port > 0) {
        Some(_) => match ops::running().await {
            Some((pid, port)) => Some((pid, jobs_of(port).await.unwrap_or(0))),
            None => None,
        },
        None => None,
    };
    let projects = registry::list_projects();
    let roots = projects.iter().filter_map(|p| p.sources.iter().find(|s| s.source_config["type"] == "code")?.source_config["root_path"].as_str());
    let hooks = roots.map(|r| (PathBuf::from(r), hooks::installed_in(Path::new(r)))).filter(|(_, files)| !files.is_empty()).collect();
    let data = config::data_dir();
    Plan {
        server,
        autostart: autostart::status().map(|a| a.method),
        configs: mcp_config::detect().into_iter().map(|f| { let named = mcp_config::names_scrybe(&f); (f, named) }).collect(),
        hooks,
        data_bytes: crate::doctor::dir_size(&data),
        data,
        projects: projects.len(),
    }
}

fn size(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 {
        format!("{} KB", (kb + 0.5).floor())
    } else if kb < 1024.0 * 1024.0 {
        format!("{} MB", crate::tools::fixed(kb / 1024.0, 1))
    } else {
        format!("{} GB", crate::tools::fixed(kb / 1024.0 / 1024.0, 2))
    }
}

/// `padEnd`, then where the copy goes.
fn with_backup(path: &Path, width: usize, epoch: i64) -> String {
    let p = path.display().to_string();
    let pad = " ".repeat(width.saturating_sub(p.encode_utf16().count()));
    format!("    {p}{pad}→ backup: {p}.scrybe-backup-{epoch}")
}

fn epoch() -> i64 {
    crate::jobs::now_ms() / 1000
}

fn print_plan(plan: &Plan) {
    println!("\nScrybe uninstall plan:\n");
    match plan.server {
        Some((pid, jobs)) if jobs > 0 => println!("  Daemon\n    ● Running (PID {pid}) — will stop, cancels {jobs} active reindex job(s)"),
        Some((pid, _)) => println!("  Daemon\n    ● Running (PID {pid}) — will stop"),
        None => println!("  Daemon\n    ○ Not running"),
    }
    println!();
    let named: Vec<&ConfigFile> = plan.configs.iter().filter(|c| c.1).map(|c| &c.0).collect();
    if named.is_empty() {
        println!("  MCP entries       none detected");
    } else {
        println!("  MCP entries to remove ({} client(s))", named.len());
        for f in &named {
            println!("{}", with_backup(&f.path, 50, epoch()));
        }
    }
    println!();
    if plan.hooks.is_empty() {
        println!("  Git hook blocks   none detected");
    } else {
        println!("  Git hook blocks to remove ({} repo(s), {} hook file(s))", plan.hooks.len(), plan.hooks.iter().map(|h| h.1.len()).sum::<usize>());
        for f in plan.hooks.iter().flat_map(|h| &h.1) {
            println!("{}", with_backup(f, 60, epoch()));
        }
    }
    println!();
    match plan.autostart {
        Some(method) => println!("  Always-on autostart entry to remove ({method})"),
        None => println!("  Autostart         not installed"),
    }
    println!("\n  Data directory");
    if plan.data.exists() {
        println!("    {} — {}, {} project(s)\n    Will be deleted. This removes all indexes and credentials stored inside.", plan.data.display(), size(plan.data_bytes), plan.projects);
    } else {
        println!("    {} — not present", plan.data.display());
    }
}

/// `accessSync(path, W_OK)`.
fn writable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
        // SAFETY: `c` is a NUL-terminated string that outlives the call.
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(unix))]
    std::fs::metadata(path).is_ok_and(|m| m.is_dir() || !m.permissions().readonly())
}

fn preflight(plan: &Plan) -> Vec<String> {
    let mut errors = vec![];
    for (f, _) in plan.configs.iter().filter(|c| c.1 && !writable(&c.0.path)) {
        errors.push(format!("MCP config not writable: {}", f.path.display()));
    }
    for f in plan.hooks.iter().flat_map(|h| &h.1).filter(|f| !writable(f)) {
        errors.push(format!("Git hook not writable: {}", f.display()));
    }
    if plan.data.exists() && !writable(&crate::jsstr::node_join(&plan.data, &[".."])) {
        errors.push(format!("DATA_DIR parent not writable: {}", plan.data.display()));
    }
    errors
}

/// Prints one line of the summary.
fn report(icon: &str, kind: &str, target: impl std::fmt::Display, message: &str) {
    let message = if message.is_empty() { String::new() } else { format!(" ({message})") };
    println!("  {icon} {kind}: {target}{message}");
}

/// Carries the plan out. False when a part of it failed.
async fn execute(plan: &Plan) -> bool {
    let mut good = true;
    let mut alive = false;
    let mut done = |kind: &str, target: String, result: anyhow::Result<String>| match result {
        Ok(message) => report("✓", kind, target, &message),
        Err(e) => {
            good = false;
            report("✗", kind, target, &e.to_string());
        }
    };
    if let Some((pid, jobs)) = plan.server {
        let stopped = ops::stop_gracefully(pid, true).await;
        alive = stopped.is_err();
        done("daemon", format!("PID {pid}"), stopped.map(|()| format!("stopped ({jobs} jobs cancelled)")).map_err(|(_, detail)| anyhow::anyhow!(detail)));
    }
    for (f, named) in &plan.configs {
        if *named {
            done("mcp", f.path.display().to_string(), mcp_config::remove(f).map(|()| String::new()));
        } else {
            report("-", "mcp", f.path.display(), "no scrybe entry");
        }
    }
    for (repo, _) in &plan.hooks {
        done("hooks", repo.display().to_string(), hooks::uninstall(repo).map(|(removed, _)| format!("{} hook(s) cleaned", removed.len())));
    }
    if let Some(method) = plan.autostart {
        match autostart::uninstall() {
            Ok(None) => report("-", "autostart", method, "entry not found"),
            r => done("autostart", method.into(), r.map(|_| String::new())),
        }
    }
    // Never from under a live server: it still has the files open.
    if alive {
        report("-", "dataDir", plan.data.display(), "daemon still running — refusing to delete the data dir under a live process. Stop it (kill -9 the PID above) and re-run `scrybe uninstall`.");
    } else if plan.data.exists() {
        done("dataDir", plan.data.display().to_string(), std::fs::remove_dir_all(&plan.data).map(|()| String::new()).map_err(Into::into));
    } else {
        report("-", "dataDir", plan.data.display(), "already absent");
    }
    good
}

pub async fn run(args: UninstallArgs) {
    let plan = plan().await;
    print_plan(&plan);
    let configs = plan.configs.iter().filter(|c| c.1).count();
    if plan.server.is_none() && configs == 0 && plan.hooks.is_empty() && plan.autostart.is_none() && !plan.data.exists() {
        println!("\nNothing to uninstall.");
        return;
    }
    let errors = preflight(&plan);
    if !errors.is_empty() {
        eprintln!("\nPreflight failed:");
        for e in errors {
            eprintln!("  ✗ {e}");
        }
        std::process::exit(2);
    }
    if args.dry_run {
        println!("\n[dry-run] No changes made.");
        return;
    }
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            eprintln!("\n[scrybe] Non-interactive input; pass --yes to skip confirmation.");
            std::process::exit(1);
        }
        print!("\nType 'yes' to proceed (anything else cancels): ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if answer.trim() != "yes" {
            println!("Cancelled.");
            std::process::exit(130);
        }
    }
    let started = epoch();
    println!("\nUninstall summary:");
    let good = execute(&plan).await;
    if !good {
        eprintln!("\nSome actions failed. Check output above for details.");
    }
    let hooked: Vec<&PathBuf> = plan.hooks.iter().flat_map(|h| &h.1).collect();
    if !hooked.is_empty() {
        println!("\nPlease verify these git hook files still work correctly:");
        for f in &hooked {
            println!("  {}", f.display());
        }
    }
    let changed = configs + hooked.len();
    if changed > 0 {
        println!("\nBackups: {changed} file(s) created with `.scrybe-backup-{started}` suffix.\nIf anything breaks, restore the backup and open an issue at https://github.com/siaarzh/scrybe/issues");
    }
    println!("\nRun `npm uninstall -g scrybe-cli` to remove the CLI binary.");
    std::process::exit(i32::from(!good));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_they_do_today() {
        assert_eq!(size(0), "0 KB");
        assert_eq!(size(1536), "2 KB");
        assert_eq!(size(5 * 1024 * 1024 + 512 * 1024), "5.5 MB");
        assert_eq!(size(3 << 30), "3.00 GB");
        // Exact ties round up, as `toFixed` does; answers from Node.
        for (bytes, want) in [(512, "1 KB"), (5505024, "5.3 MB"), (1207959552, "1.13 GB"), (1476395008, "1.38 GB")] {
            assert_eq!(size(bytes), want, "{bytes}");
        }
    }
}
