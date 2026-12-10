//! `scrybe status --watch`: the server's state, its projects and its latest events, redrawn as they change. Mirrors
//! `src/daemon/status-cli.tsx`.
use crate::prompt::{self, Key, BLUE, BOLD, CYAN, DIM, GREEN, RED, UNDERLINE, WHITE, YELLOW};
use chrono::{DateTime, Local};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::IsTerminal;
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const EVENTS: usize = 10;

type Style = Vec<(u8, u8)>;
/// One line: pieces of text, each with its own look.
type Line = Vec<(Style, String)>;

enum Msg {
    Status(Result<Value, String>),
    Event(Value),
    Key(Key),
}

#[derive(Default)]
struct View {
    status: Option<Value>,
    lost: Option<String>,
    events: VecDeque<Value>,
    frame: usize,
}

fn uptime(ms: i64) -> String {
    let s = ms / 1000;
    match (s / 60, s / 3600) {
        (0, _) => format!("{s}s"),
        (m, 0) => format!("{m}m {}s", s % 60),
        (m, h) => format!("{h}h {}m", m % 60),
    }
}

/// `new Date(iso).toLocaleTimeString()` in English.
fn clock(iso: &str) -> String {
    DateTime::parse_from_rfc3339(iso).map_or("Invalid Date".into(), |t| t.with_timezone(&Local).format("%-I:%M:%S %p").to_string())
}

fn event_text(e: &Value) -> String {
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
    let project = text(&e["projectId"]).map_or(String::new(), |p| format!(" [{p}]"));
    let phase = text(&e["detail"]["phase"]).map_or(String::new(), |p| format!(" ({p})"));
    format!("{} {:<5} {}{project}{phase}", clock(e["ts"].as_str().unwrap_or("")), e["level"].as_str().unwrap_or("").to_uppercase(), e["event"].as_str().unwrap_or(""))
}

/// `s.slice(0, n).padEnd(n)`.
fn cell(s: &str, n: usize) -> String {
    format!("{:<n$}", s.chars().take(n).collect::<String>())
}

/// Puts `gap` spaces between the parts of a row.
fn row(gap: usize, parts: Vec<(Style, String)>) -> Line {
    let mut line: Line = vec![];
    for p in parts {
        if !line.is_empty() {
            line.push((vec![], " ".repeat(gap)));
        }
        line.push(p);
    }
    line
}

impl View {
    /// Blocks of lines, a blank line between two blocks.
    fn blocks(&self) -> Vec<Vec<Line>> {
        let dim = |s: String| (vec![DIM], s);
        if let Some(why) = &self.lost {
            return vec![vec![vec![(vec![RED], format!("Lost connection to daemon: {why}"))]], vec![vec![dim("[q] quit".into())]]];
        }
        let Some(s) = &self.status else {
            return vec![vec![row(1, vec![(vec![GREEN], SPINNER[self.frame % SPINNER.len()].into()), (vec![], "Connecting to daemon...".into())])]];
        };
        let state = s["state"].as_str().unwrap_or("");
        let colour = match state {
            "hot" => GREEN,
            "cold" => BLUE,
            "paused" => YELLOW,
            _ => WHITE,
        };
        let active = s["queue"]["active"].as_i64().unwrap_or(0);
        let mut head = row(2, vec![
            (vec![BOLD], "scrybe".into()),
            (vec![colour, BOLD], state.to_uppercase()),
            dim(format!("up {}", uptime(s["uptimeMs"].as_f64().unwrap_or(0.0) as i64))),
            dim(format!(":{}", s["port"])),
            dim(format!("v{}", s["version"].as_str().unwrap_or(""))),
            dim("queue: ".into()),
        ]);
        head.push((vec![DIM, if active > 0 { CYAN } else { WHITE }], active.to_string()));
        head.push(dim(format!(" active / {} pending", s["queue"]["pending"])));

        let title = |t: &str| vec![(vec![BOLD, UNDERLINE], t.to_string())];
        let mut projects = vec![title("Projects")];
        let listed = s["projects"].as_array().map_or(&[][..], Vec::as_slice);
        if listed.is_empty() {
            projects.push(vec![dim("  No projects registered.".into())]);
        }
        for p in listed {
            let light = |key: &str, name: &str| if p[key] == true { (vec![GREEN], format!("● {name}")) } else { (vec![RED], format!("○ {name}")) };
            let waiting = p["queueDepth"].as_i64().unwrap_or(0);
            projects.push(row(2, vec![
                (vec![BOLD], cell(p["projectId"].as_str().unwrap_or(""), 18)),
                dim(cell(p["currentBranch"].as_str().unwrap_or("—"), 22)),
                light("watcherHealthy", "fs"),
                light("gitWatcherHealthy", "git"),
                dim(if waiting > 0 { format!("{waiting} queued") } else { "idle".into() }),
                dim(p["lastIndexedAt"].as_str().filter(|t| !t.is_empty()).map_or("never".into(), clock)),
            ]));
        }

        let mut events = vec![title("Recent events")];
        if self.events.is_empty() {
            events.push(vec![dim("  No events yet.".into())]);
        }
        for e in &self.events {
            let look = match e["level"].as_str() {
                Some("error") => vec![RED],
                Some("warn") => vec![YELLOW],
                Some("info") => vec![DIM],
                _ => vec![],
            };
            events.push(vec![(look, format!("  {}", event_text(e)))]);
        }
        let toggle = if state == "paused" { "resume" } else { "pause" };
        vec![vec![head], projects, events, vec![vec![dim(format!("[q] quit  [p] {toggle}  [r] reindex all"))]]]
    }

    /// The screen's lines, none wider than `cols`.
    fn lines(&self, cols: usize) -> Vec<String> {
        let mut out = vec![];
        for (i, block) in self.blocks().iter().enumerate() {
            if i > 0 {
                out.push(String::new());
            }
            for line in block {
                let (mut text, mut used) = (String::new(), 0);
                for (look, piece) in line {
                    let chars: Vec<char> = piece.chars().collect();
                    let mut from = 0;
                    while from < chars.len() {
                        if used == cols {
                            out.push(std::mem::take(&mut text));
                            used = 0;
                        }
                        let to = chars.len().min(from + cols - used);
                        text.push_str(&prompt::style(look, &chars[from..to].iter().collect::<String>()));
                        used += to - from;
                        from = to;
                    }
                }
                out.push(text);
            }
        }
        out
    }
}

/// Why a request to the server failed, in the words Node uses.
async fn status(client: &reqwest::Client, base: &str) -> Result<Value, String> {
    let lost = |_| "TypeError: fetch failed".to_string();
    let res = client.get(format!("{base}/status")).send().await.map_err(lost)?;
    if !res.status().is_success() {
        return Err(format!("Error: GET /status returned {}", res.status().as_u16()));
    }
    res.json().await.map_err(lost)
}

/// Passes on each event until the connection ends.
async fn follow(client: reqwest::Client, url: String, to: UnboundedSender<Msg>) {
    let Ok(mut res) = client.get(url).header("Accept", "text/event-stream").send().await else { return };
    if !res.status().is_success() {
        return;
    }
    let mut buffer: Vec<u8> = vec![];
    while let Ok(Some(bytes)) = res.chunk().await {
        buffer.extend_from_slice(&bytes);
        while let Some(at) = buffer.windows(2).position(|w| w == b"\n\n") {
            let message: Vec<u8> = buffer.drain(..at + 2).collect();
            if let Some(e) = message.strip_prefix(b"data: ").and_then(|d| serde_json::from_slice(d).ok()) {
                let _ = to.send(Msg::Event(e));
            }
        }
    }
}

/// Draws until `q`, Escape or Ctrl-C, then leaves the last frame on screen.
pub async fn watch(port: i64) -> ! {
    if !std::io::stdin().is_terminal() {
        eprintln!("[scrybe] The live dashboard needs a terminal. Use 'scrybe status' without --watch.");
        std::process::exit(1);
    }
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder().no_proxy().build().unwrap_or_default();
    let (tx, mut rx) = unbounded_channel();
    prompt::begin();
    prompt::out("\x1b[?25l");
    tokio::spawn(follow(client.clone(), format!("{base}/events"), tx.clone()));
    tokio::spawn({
        let (client, base, tx) = (client.clone(), base.clone(), tx.clone());
        async move {
            let mut every = tokio::time::interval(Duration::from_secs(2));
            loop {
                every.tick().await;
                if tx.send(Msg::Status(status(&client, &base).await)).is_err() {
                    return;
                }
            }
        }
    });
    std::thread::spawn(move || while tx.send(Msg::Key(prompt::next_key())).is_ok() {});

    let mut view = View::default();
    let mut shown: Vec<String> = vec![];
    let mut spin = tokio::time::interval(Duration::from_millis(80));
    loop {
        let (cols, rows) = prompt::size();
        let lines = view.lines(cols);
        if lines != shown {
            // A frame taller than the terminal can't be redrawn in place.
            let back = match shown.len() {
                0 => String::new(),
                n if n >= rows => "\x1b[2J\x1b[3J\x1b[H".into(),
                n => format!("\x1b[{n}A\r\x1b[J"),
            };
            prompt::out(&format!("{back}{}\n", lines.join("\n")));
            shown = lines;
        }
        let msg = tokio::select! {
            m = rx.recv() => m,
            _ = spin.tick(), if view.status.is_none() && view.lost.is_none() => {
                view.frame += 1;
                continue;
            }
        };
        match msg {
            Some(Msg::Status(Ok(s))) => (view.status, view.lost) = (Some(s), None),
            Some(Msg::Status(Err(why))) => view.lost = Some(why),
            Some(Msg::Event(e)) => {
                view.events.push_front(e);
                view.events.truncate(EVENTS);
            }
            Some(Msg::Key(Key::Char('q') | Key::Escape | Key::CtrlC)) | None => {
                prompt::out("\x1b[?25h");
                prompt::restore_and_exit(0);
            }
            Some(Msg::Key(key)) => {
                let ask = match (key, &view.status) {
                    (Key::Char('p'), Some(s)) => Some((if s["state"] == "paused" { "/resume" } else { "/pause" }, json!({}))),
                    (Key::Char('r'), _) => Some(("/kick", json!({ "manual": true }))),
                    _ => None,
                };
                if let Some((path, body)) = ask {
                    let sent = client.post(format!("{base}{path}")).json(&body).send();
                    tokio::spawn(async move { drop(sent.await) });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(view: &View, cols: usize) -> Vec<String> {
        // Tests run without a terminal, so nothing is coloured.
        view.lines(cols)
    }

    #[test]
    fn uptimes_read_as_they_do_today() {
        assert_eq!([0, 59_999, 60_000, 3_599_000, 3_600_000, 90_061_000].map(uptime), ["0s", "59s", "1m 0s", "59m 59s", "1h 0m", "25h 1m"]);
    }

    #[test]
    fn a_frame_lists_projects_and_events() {
        let mut v = View::default();
        assert_eq!(plain(&v, 80), ["⠋ Connecting to daemon..."]);
        v.status = Some(json!({ "state": "hot", "uptimeMs": 61_000, "port": 5, "version": "1.2.3", "queue": { "active": 1, "pending": 2 }, "projects": [{ "projectId": "a-project-with-a-long-name", "currentBranch": null, "watcherHealthy": true, "gitWatcherHealthy": false, "queueDepth": 3, "lastIndexedAt": null }] }));
        v.events.push_front(json!({ "ts": "bad", "level": "warn", "event": "x.y", "projectId": "p", "detail": { "phase": "scan" } }));
        assert_eq!(plain(&v, 120), [
            "scrybe  HOT  up 1m 1s  :5  v1.2.3  queue: 1 active / 2 pending",
            "",
            "Projects",
            "a-project-with-a-l  —                       ● fs  ○ git  3 queued  never",
            "",
            "Recent events",
            "  Invalid Date WARN  x.y [p] (scan)",
            "",
            "[q] quit  [p] pause  [r] reindex all",
        ]);
        assert!(plain(&v, 20).iter().all(|l| l.chars().count() <= 20));
        assert_eq!(plain(&v, 20).concat(), plain(&v, 120).concat());
        v.lost = Some("TypeError: fetch failed".into());
        assert_eq!(plain(&v, 120), ["Lost connection to daemon: TypeError: fetch failed", "", "[q] quit"]);
    }
}
