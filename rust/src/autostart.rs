//! Starting the server at login: a systemd user unit or a crontab line on Linux, launchd on macOS, the Task Scheduler
//! or the Run registry key on Windows. Mirrors `src/daemon/install/`.
use crate::config::data_dir;
use crate::doctor::home_dir;
use crate::ops::in_container;
use anyhow::{anyhow, bail, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TASK: &str = "scrybe-daemon";
const PLIST_ID: &str = "com.scrybe.daemon";
const UNIT: &str = "scrybe.service";
const CRON_MARK: &str = "# scrybe-managed: do not edit this line";
const REG_PATH: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const REG_KEY: &str = "Scrybe";

pub struct Installed {
    pub method: &'static str,
    /// What to show of it: a label and where it is.
    pub detail: Option<(&'static str, String)>,
}

impl Installed {
    fn at(method: &'static str, label: &'static str, path: &Path) -> Self {
        Installed { method, detail: Some((label, path.display().to_string())) }
    }
}

struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
}

/// Runs a system tool without a window. An error when it can't be started or takes too long.
fn run(program: &str, args: &[&str], secs: u64) -> Result<Ran> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| anyhow!("{program}: {e}"))?;
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut buf = vec![];
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    }
    let (out, err) = (child.stdout.take().map(drain), child.stderr.take().map(drain));
    let end = Instant::now() + Duration::from_secs(secs);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} took too long");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = |t: Option<std::thread::JoinHandle<String>>| t.and_then(|t| t.join().ok()).unwrap_or_default();
    Ok(Ran { code: status.code(), out: text(out), err: text(err) })
}

fn worked(r: &Result<Ran>) -> bool {
    r.as_ref().is_ok_and(|r| r.code == Some(0))
}

fn why(r: &Result<Ran>) -> String {
    match r {
        Ok(r) => r.err.trim().to_string(),
        Err(e) => e.to_string(),
    }
}

/// `detectLinuxInitSystem() === "systemd"`: `systemctl --user status` exits below 4.
fn has_systemd() -> bool {
    run("systemctl", &["--user", "--no-pager", "status"], 3).is_ok_and(|r| r.code.is_some_and(|c| c < 4))
}

fn unit_path() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home_dir().join(".config"), PathBuf::from);
    config.join("systemd").join("user").join(UNIT)
}

fn plist_path() -> PathBuf {
    home_dir().join("Library").join("LaunchAgents").join(format!("{PLIST_ID}.plist"))
}

/// `launchctl`'s name for the user's login session.
fn gui() -> String {
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    format!("gui/{uid}")
}

/// The crontab, empty when there is none. One that can't be read is an error: writing it back would lose it.
fn crontab() -> Result<String> {
    let r = run("crontab", &["-l"], 5)?;
    match r.code {
        Some(0) => Ok(r.out),
        Some(_) => Ok(String::new()),
        None => bail!("crontab could not be read"),
    }
}

fn write_crontab(content: &str) -> Result<()> {
    let file = std::env::temp_dir().join(format!("scrybe-cron-{}-{}", std::process::id(), crate::jobs::now_ms()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&file)?, content.as_bytes())?;
    let r = run("crontab", &[&file.to_string_lossy()], 5);
    let _ = std::fs::remove_file(&file);
    if !worked(&r) {
        bail!("crontab write failed: {}", why(&r));
    }
    Ok(())
}

fn cron_with(existing: &str, entry: &str) -> String {
    if !existing.contains(CRON_MARK) {
        return format!("{}\n{entry}\n", existing.trim_end());
    }
    existing.split('\n').map(|l| if l.contains(CRON_MARK) { entry } else { l }).collect::<Vec<_>>().join("\n")
}

fn cron_without(existing: &str) -> String {
    existing.split('\n').filter(|l| !l.contains(CRON_MARK)).collect::<Vec<_>>().join("\n")
}

/// `getInstallStatus`.
pub fn status() -> Option<Installed> {
    if in_container() {
        return None;
    }
    if cfg!(windows) {
        if worked(&run("schtasks", &["/query", "/tn", TASK, "/fo", "LIST"], 5)) {
            return Some(Installed { method: "windows-schtasks", detail: Some(("task", TASK.into())) });
        }
        return worked(&run("reg", &["query", REG_PATH, "/v", REG_KEY], 3)).then_some(Installed { method: "windows-registry", detail: None });
    }
    if cfg!(target_os = "macos") {
        let path = plist_path();
        return path.exists().then(|| Installed::at("macos-launchd", "plist", &path));
    }
    if has_systemd() {
        let path = unit_path();
        return path.exists().then(|| Installed::at("linux-systemd", "unit", &path));
    }
    crontab().is_ok_and(|c| c.contains(CRON_MARK)).then_some(Installed { method: "linux-cron", detail: None })
}

/// `writeLauncherScript`: what every entry runs, so the server knows to stay up with no client around.
fn write_launcher() -> Result<PathBuf> {
    let program = std::env::current_exe()?;
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(if cfg!(windows) { "daemon-autostart.cmd" } else { "daemon-autostart.sh" });
    std::fs::write(&path, launcher(&program.to_string_lossy(), cfg!(windows)))?;
    crate::hooks::make_executable(&path);
    Ok(path)
}

fn launcher(program: &str, windows: bool) -> String {
    if windows {
        format!("@echo off\r\nset SCRYBE_DAEMON_KEEP_ALIVE=1\r\n\"{program}\" daemon start\r\n")
    } else {
        format!("#!/bin/sh\nexport SCRYBE_DAEMON_KEEP_ALIVE=1\nexec \"{program}\" daemon start\n")
    }
}

/// The unit carries its own memory cap, since this server isn't started through `systemd-run`.
fn unit(launcher: &str, cap_mb: i64) -> String {
    let cap = if cap_mb > 0 {
        format!("MemoryMax={}M\nMemorySwapMax=0\n", cap_mb)
    } else {
        "# Memory cap disabled (SCRYBE_DAEMON_CGROUP_MAX_MB=0 at install time)\n".into()
    };
    format!(
        "[Unit]
Description=Scrybe code indexer daemon
After=network.target
# Stops a server that dies as soon as it starts from being restarted forever.
StartLimitIntervalSec=30
StartLimitBurst=6

[Service]
Type=simple
ExecStart={launcher}
Restart=on-failure
RestartSec=5
# A server that restarts itself starts its replacement first; the default would kill that one too.
KillMode=process
{cap}
[Install]
WantedBy=default.target
"
    )
}

fn plist(launcher: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{PLIST_ID}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{launcher}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <false/>
  <key>StandardErrorPath</key>
  <string>/tmp/{PLIST_ID}.err</string>
</dict>
</plist>
"#
    )
}

fn write_entry(path: &Path, content: String) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(std::fs::write(path, content)?)
}

/// `installAutostart`.
pub fn install(force: bool) -> Result<Installed> {
    if in_container() {
        bail!("Container environment — OS-level autostart is not supported");
    }
    if !force {
        if let Some(existing) = status() {
            return Ok(existing);
        }
    }
    let script = write_launcher()?;
    let script = script.to_string_lossy();
    if cfg!(windows) {
        let task = run("schtasks", &["/create", "/tn", TASK, "/tr", &script, "/sc", "ONLOGON", "/f"], 10);
        if worked(&task) {
            return Ok(Installed { method: "windows-schtasks", detail: Some(("task", TASK.into())) });
        }
        let reg = run("reg", &["add", REG_PATH, "/v", REG_KEY, "/t", "REG_SZ", "/d", &script, "/f"], 5);
        if worked(&reg) {
            return Ok(Installed { method: "windows-registry", detail: None });
        }
        bail!("Failed to install autostart on Windows.\nschtasks: {}\nregistry: {}", why(&task), why(&reg));
    }
    if cfg!(target_os = "macos") {
        let path = plist_path();
        write_entry(&path, plist(&script))?;
        // Out first, for a reinstall.
        let _ = run("launchctl", &["bootout", &gui(), &path.to_string_lossy()], 5);
        let _ = run("launchctl", &["bootstrap", &gui(), &path.to_string_lossy()], 10);
        return Ok(Installed::at("macos-launchd", "plist", &path));
    }
    if has_systemd() {
        let path = unit_path();
        write_entry(&path, unit(&script, crate::spawn::configured_cap_mb()))?;
        let _ = run("systemctl", &["--user", "daemon-reload"], 5);
        let _ = run("systemctl", &["--user", "enable", "--now", UNIT], 10);
        return Ok(Installed::at("linux-systemd", "unit", &path));
    }
    write_crontab(&cron_with(&crontab()?, &format!("@reboot {script} {CRON_MARK}")))?;
    Ok(Installed { method: "linux-cron", detail: None })
}

/// `uninstallAutostart`: the method removed, if there was one.
pub fn uninstall() -> Result<Option<&'static str>> {
    if in_container() {
        return Ok(None);
    }
    if cfg!(windows) {
        if worked(&run("schtasks", &["/delete", "/tn", TASK, "/f"], 10)) {
            return Ok(Some("windows-schtasks"));
        }
        return Ok(worked(&run("reg", &["delete", REG_PATH, "/v", REG_KEY, "/f"], 5)).then_some("windows-registry"));
    }
    if cfg!(target_os = "macos") {
        let path = plist_path();
        if !path.exists() {
            return Ok(None);
        }
        let _ = run("launchctl", &["bootout", &gui(), &path.to_string_lossy()], 10);
        let _ = std::fs::remove_file(&path);
        return Ok(Some("macos-launchd"));
    }
    if has_systemd() {
        let path = unit_path();
        if !path.exists() {
            return Ok(None);
        }
        let _ = run("systemctl", &["--user", "disable", "--now", UNIT], 10);
        let _ = std::fs::remove_file(&path);
        let _ = run("systemctl", &["--user", "daemon-reload"], 5);
        return Ok(Some("linux-systemd"));
    }
    let Ok(existing) = crontab() else { return Ok(None) };
    if !existing.contains(CRON_MARK) {
        return Ok(None);
    }
    write_crontab(&cron_without(&existing))?;
    Ok(Some("linux-cron"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crontab_keeps_its_other_lines() {
        let entry = format!("@reboot /d/run.sh {CRON_MARK}");
        assert_eq!(cron_with("", &entry), format!("\n{entry}\n"));
        let with = cron_with("0 1 * * * a\n\n", &entry);
        assert_eq!(with, format!("0 1 * * * a\n{entry}\n"));
        let newer = format!("@reboot /new/run.sh {CRON_MARK}");
        assert_eq!(cron_with(&with, &newer), format!("0 1 * * * a\n{newer}\n"));
        assert_eq!(cron_without(&with), "0 1 * * * a\n");
    }

    #[test]
    fn the_unit_carries_the_memory_cap() {
        assert!(unit("/d/run.sh", 4096).contains("\nExecStart=/d/run.sh\n"));
        assert!(unit("/d/run.sh", 4096).contains("\nMemoryMax=4096M\nMemorySwapMax=0\n\n[Install]"));
        assert!(!unit("/d/run.sh", 0).contains("MemoryMax"));
    }

    #[test]
    fn the_launcher_keeps_the_server_up() {
        assert_eq!(launcher("/a b/scrybe", false), "#!/bin/sh\nexport SCRYBE_DAEMON_KEEP_ALIVE=1\nexec \"/a b/scrybe\" daemon start\n");
        assert_eq!(launcher(r"C:\s.exe", true), "@echo off\r\nset SCRYBE_DAEMON_KEEP_ALIVE=1\r\n\"C:\\s.exe\" daemon start\r\n");
    }

    #[test]
    fn a_tool_that_is_missing_or_hangs_is_an_error() {
        assert!(run("scrybe-no-such-tool", &[], 1).is_err());
        #[cfg(unix)]
        {
            assert!(run("sleep", &["5"], 0).is_err());
            let r = run("sh", &["-c", "echo out; echo err >&2; exit 3"], 5).unwrap();
            assert_eq!((r.code, r.out.as_str(), r.err.as_str()), (Some(3), "out\n", "err\n"));
        }
    }
}
