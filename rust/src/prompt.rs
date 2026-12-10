//! Terminal prompts that look and answer like `@clack/prompts`: the same symbols, keys and defaults.
//! Keys are read straight from stdin, so piped keystrokes drive them as they drive clack; at the end of
//! stdin the process leaves with code 0, as Node does when nothing is left to wait for.
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ─── Style ───────────────────────────────────────────────────────────────────

/// `isUnicodeSupported`.
fn unicode() -> bool {
    let env = |k: &str| std::env::var(k).ok();
    if !cfg!(windows) {
        return env("TERM").as_deref() != Some("linux");
    }
    env("CI").is_some_and(|v| !v.is_empty())
        || env("WT_SESSION").is_some_and(|v| !v.is_empty())
        || env("TERMINUS_SUBLIME").is_some_and(|v| !v.is_empty())
        || env("ConEmuTask").as_deref() == Some("{cmd::Cmder}")
        || matches!(env("TERM_PROGRAM").as_deref(), Some("Terminus-Sublime" | "vscode"))
        || matches!(env("TERM").as_deref(), Some("xterm-256color" | "alacritty"))
        || env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm")
}

fn pick(u: &'static str, plain: &'static str) -> &'static str {
    if unicode() {
        u
    } else {
        plain
    }
}

struct Symbols {
    active: &'static str,
    cancel: &'static str,
    error: &'static str,
    submit: &'static str,
    bar_start: &'static str,
    bar: &'static str,
    bar_end: &'static str,
    radio_on: &'static str,
    radio_off: &'static str,
    box_active: &'static str,
    box_selected: &'static str,
    box_off: &'static str,
    mask: &'static str,
    info: &'static str,
    success: &'static str,
    warn: &'static str,
    frames: [&'static str; 4],
}

fn sym() -> &'static Symbols {
    static S: std::sync::OnceLock<Symbols> = std::sync::OnceLock::new();
    S.get_or_init(|| Symbols {
        active: pick("◆", "*"),
        cancel: pick("■", "x"),
        error: pick("▲", "x"),
        submit: pick("◇", "o"),
        bar_start: pick("┌", "T"),
        bar: pick("│", "|"),
        bar_end: pick("└", "—"),
        radio_on: pick("●", ">"),
        radio_off: pick("○", " "),
        box_active: pick("◻", "[•]"),
        box_selected: pick("◼", "[+]"),
        box_off: pick("◻", "[ ]"),
        mask: pick("▪", "•"),
        info: pick("●", "•"),
        success: pick("◆", "*"),
        warn: pick("▲", "!"),
        frames: if unicode() { ["◒", "◐", "◓", "◑"] } else { ["•", "o", "O", "0"] },
    })
}

/// `util.styleText` colours only a terminal, and honours the usual switches.
fn colour() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| {
        if let Ok(f) = std::env::var("FORCE_COLOR") {
            return f != "0";
        }
        use std::io::IsTerminal;
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() && std::env::var_os("NODE_DISABLE_COLORS").is_none() && std::env::var("TERM").as_deref() != Ok("dumb")
    })
}

pub fn style(codes: &[(u8, u8)], s: &str) -> String {
    if !colour() {
        return s.to_string();
    }
    let open: String = codes.iter().map(|(o, _)| format!("\x1b[{o}m")).collect();
    let close: String = codes.iter().rev().map(|(_, c)| format!("\x1b[{c}m")).collect();
    format!("{open}{s}{close}")
}

pub const CYAN: (u8, u8) = (36, 39);
pub const GREEN: (u8, u8) = (32, 39);
pub const RED: (u8, u8) = (31, 39);
pub const YELLOW: (u8, u8) = (33, 39);
pub const BLUE: (u8, u8) = (34, 39);
const GRAY: (u8, u8) = (90, 39);
const MAGENTA: (u8, u8) = (35, 39);
pub const WHITE: (u8, u8) = (37, 39);
pub const BOLD: (u8, u8) = (1, 22);
pub const UNDERLINE: (u8, u8) = (4, 24);
pub const DIM: (u8, u8) = (2, 22);
const INVERSE: (u8, u8) = (7, 27);
const HIDDEN: (u8, u8) = (8, 28);
const STRIKE: (u8, u8) = (9, 29);

fn gray(s: &str) -> String {
    style(&[GRAY], s)
}
fn dim(s: &str) -> String {
    style(&[DIM], s)
}

pub fn out(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}

// ─── Plain output ────────────────────────────────────────────────────────────

/// `p.intro`.
pub fn intro(title: &str) {
    out(&format!("{}  {title}\n", gray(sym().bar_start)));
}

/// `p.outro`.
pub fn outro(message: &str) {
    out(&format!("{}\n{}  {message}\n\n", gray(sym().bar), gray(sym().bar_end)));
}

/// `p.cancel`.
pub fn cancel(message: &str) {
    out(&format!("{}  {}\n\n", gray(sym().bar_end), style(&[RED], message)));
}

/// `p.log.message` with a symbol: a spacer line, then the first line after the symbol and the rest after the bar.
fn log_with(symbol: &str, message: &str) {
    let bar = gray(sym().bar);
    let mut lines = vec![bar.clone()];
    let mut parts = message.split('\n');
    if let Some(first) = parts.next() {
        lines.push(if first.is_empty() { symbol.to_string() } else { format!("{symbol}  {first}") });
        for p in parts {
            lines.push(if p.is_empty() { bar.clone() } else { format!("{bar}  {p}") });
        }
    }
    out(&(lines.join("\n") + "\n"));
}

pub fn message(m: &str) {
    log_with(&gray(sym().bar), m);
}
pub fn info(m: &str) {
    log_with(&style(&[BLUE], sym().info), m);
}
pub fn success(m: &str) {
    log_with(&style(&[GREEN], sym().success), m);
}
pub fn warn(m: &str) {
    log_with(&style(&[YELLOW], sym().warn), m);
}

// ─── Keys ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    /// `\r`: what Enter sends from a terminal.
    Return,
    /// `\n`: readline names it `enter`, which no prompt submits on.
    Enter,
    Space,
    Backspace,
    Delete,
    Home,
    End,
    Escape,
    CtrlC,
    /// Ctrl-U: delete back to the start of the line.
    KillBack,
    /// Ctrl-K: delete to the end of the line.
    KillForward,
    Tab,
    Char(char),
    Other,
}

/// Splits what one read returned into keys, as readline's `emitKeys` does for the keys the prompts know.
fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let text = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = text.chars().collect();
    let mut keys = vec![];
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        keys.push(match c {
            '\r' => Key::Return,
            '\n' => Key::Enter,
            '\t' => Key::Tab,
            ' ' => Key::Space,
            '\x7f' | '\x08' => Key::Backspace,
            '\x03' => Key::CtrlC,
            '\x01' => Key::Home,
            '\x05' => Key::End,
            '\x15' => Key::KillBack,
            '\x0b' => Key::KillForward,
            '\x1b' => {
                if i < chars.len() && (chars[i] == '[' || chars[i] == 'O') {
                    i += 1;
                    let mut seq = String::new();
                    while i < chars.len() {
                        let d = chars[i];
                        i += 1;
                        seq.push(d);
                        if d.is_ascii_alphabetic() || d == '~' {
                            break;
                        }
                    }
                    match seq.as_str() {
                        "A" => Key::Up,
                        "B" => Key::Down,
                        "C" => Key::Right,
                        "D" => Key::Left,
                        "H" | "1~" | "7~" => Key::Home,
                        "F" | "4~" | "8~" => Key::End,
                        "3~" => Key::Delete,
                        _ => Key::Other,
                    }
                } else if i < chars.len() {
                    // Meta plus a key: nothing the prompts act on.
                    i += 1;
                    Key::Other
                } else {
                    Key::Escape
                }
            }
            c if (c as u32) < 0x20 => Key::Other,
            c => Key::Char(c),
        });
    }
    keys
}

/// Puts the terminal in raw mode while a prompt reads, and back as it was after.
struct Raw {
    #[cfg(unix)]
    saved: Option<libc::termios>,
    #[cfg(windows)]
    saved: Option<u32>,
}

impl Raw {
    #[cfg(unix)]
    fn enter() -> Raw {
        // SAFETY: tcgetattr/tcsetattr on stdin with a zeroed struct they fill in.
        unsafe {
            if libc::isatty(0) != 1 {
                return Raw { saved: None };
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Raw { saved: None };
            }
            let saved = t;
            t.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
            t.c_oflag |= libc::OPOST;
            t.c_cflag |= libc::CS8;
            t.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Raw { saved: Some(saved) }
        }
    }

    #[cfg(windows)]
    fn enter() -> Raw {
        use windows_sys::Win32::System::Console::*;
        // SAFETY: console mode calls on the process's own standard handles.
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut om = 0;
            if GetConsoleMode(out, &mut om) != 0 {
                SetConsoleMode(out, om | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
            let h = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode = 0;
            if GetConsoleMode(h, &mut mode) == 0 {
                return Raw { saved: None };
            }
            SetConsoleMode(h, (mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT)) | ENABLE_VIRTUAL_TERMINAL_INPUT);
            Raw { saved: Some(mode) }
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn enter() -> Raw {
        Raw {}
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(t) = self.saved {
            // SAFETY: restores the attributes read in `enter`.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        }
        #[cfg(windows)]
        if let Some(m) = self.saved {
            use windows_sys::Win32::System::Console::*;
            // SAFETY: restores the mode read in `enter`.
            unsafe { SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), m) };
        }
    }
}

/// Keys read but not yet handled: one read can carry several.
static PENDING: Mutex<Vec<Key>> = Mutex::new(Vec::new());

/// The next key; at the end of stdin the process leaves as Node's would, with code 0.
pub fn next_key() -> Key {
    loop {
        {
            let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if !p.is_empty() {
                return p.remove(0);
            }
        }
        let mut buf = [0u8; 256];
        match std::io::stdin().read(&mut buf) {
            Ok(0) | Err(_) => {
                out("\x1b[?25h");
                restore_and_exit(0);
            }
            Ok(n) => PENDING.lock().unwrap_or_else(|e| e.into_inner()).extend(parse_keys(&buf[..n])),
        }
    }
}

/// The raw-mode settings to put back before leaving from inside a prompt.
static RESTORE: Mutex<Option<Raw>> = Mutex::new(None);

pub fn restore_and_exit(code: i32) -> ! {
    drop(RESTORE.lock().unwrap_or_else(|e| e.into_inner()).take());
    std::process::exit(code)
}

// ─── Frames ──────────────────────────────────────────────────────────────────

fn columns() -> usize {
    size().0
}

/// The terminal's columns and rows, 80 by 24 when they can't be read.
pub fn size() -> (usize, usize) {
    #[cfg(unix)]
    // SAFETY: TIOCGWINSZ fills a zeroed winsize.
    unsafe {
        let mut w: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut w) == 0 && w.ws_col > 0 {
            return (w.ws_col as usize, w.ws_row as usize);
        }
    }
    #[cfg(windows)]
    // SAFETY: fills a zeroed screen-buffer info for the output handle.
    unsafe {
        use windows_sys::Win32::System::Console::*;
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) != 0 {
            let w = (info.srWindow.Right - info.srWindow.Left + 1) as usize;
            if w > 0 {
                return (w, (info.srWindow.Bottom - info.srWindow.Top + 1) as usize);
            }
        }
    }
    (80, 24)
}

fn visible_width(s: &str) -> usize {
    let mut n = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for d in chars.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        n += 1;
    }
    n
}

/// Rows a frame takes above the line the cursor ends on.
fn rows_above(frame: &str, cols: usize) -> usize {
    let lines: Vec<&str> = frame.split('\n').collect();
    let mut rows = 0;
    for (i, l) in lines.iter().enumerate() {
        let r = visible_width(l).max(1).div_ceil(cols.max(1));
        rows += if i + 1 == lines.len() { r - 1 } else { r };
    }
    rows
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Active,
    Error,
    Submit,
    Cancel,
}

/// One prompt's drawing: the first frame hides the cursor, later ones redraw over the last.
struct Painter {
    prev: Option<String>,
}

impl Painter {
    fn draw(&mut self, frame: &str) {
        use std::io::IsTerminal;
        // The whole frame is wrapped to the terminal, as clack's render does; a pipe has no width to wrap to.
        let wrapped = if std::io::stdout().is_terminal() { wrap(frame, columns()) } else { frame.to_string() };
        let frame = wrapped.as_str();
        if self.prev.as_deref() == Some(frame) {
            return;
        }
        let mut s = String::new();
        match &self.prev {
            None => s.push_str("\x1b[?25l"),
            Some(p) => {
                let up = rows_above(p, columns());
                s.push_str("\x1b[999D");
                if up > 0 {
                    s.push_str(&format!("\x1b[{up}A"));
                }
                s.push_str("\x1b[J");
            }
        }
        s.push_str(frame);
        out(&s);
        self.prev = Some(frame.to_string());
    }

    fn close(&self) {
        out("\n\x1b[?25h");
    }
}

/// `wrapAnsi(text, columns, { hard: true, trim: false })`: words move down whole, a word longer than a row is broken.
fn wrap(text: &str, columns: usize) -> String {
    let columns = columns.max(1);
    let mut out: Vec<String> = vec![];
    for line in text.split('\n') {
        let mut rows: Vec<String> = vec![String::new()];
        for (i, word) in line.split(' ').enumerate() {
            let mut len = visible_width(rows.last().map_or("", String::as_str));
            if i != 0 {
                if len >= columns {
                    rows.push(String::new());
                    len = 0;
                }
                rows.last_mut().map(|r| r.push(' '));
                len += 1;
            }
            let wl = visible_width(word);
            if wl > columns {
                let remaining = columns as i64 - len as i64;
                let this_line = 1 + (wl as i64 - remaining - 1).div_euclid(columns as i64);
                let next_line = (wl as i64 - 1).div_euclid(columns as i64);
                if next_line < this_line {
                    rows.push(String::new());
                }
                let mut visible = visible_width(rows.last().map_or("", String::as_str));
                for c in word.chars() {
                    if visible < columns {
                        rows.last_mut().map(|r| r.push(c));
                    } else {
                        rows.push(c.to_string());
                        visible = 0;
                    }
                    visible += 1;
                }
                continue;
            }
            if len + wl > columns && len > 0 && wl > 0 {
                rows.push(String::new());
            }
            rows.last_mut().map(|r| r.push_str(word));
        }
        out.push(rows.join("\n"));
    }
    out.join("\n")
}

/// `wrapTextWithPrefix`: wraps to the width left beside the prefix, counted as clack counts it, colour codes included.
fn with_prefix(text: &str, first: &str, rest: &str) -> String {
    let width = columns().saturating_sub(crate::jsstr::js_len(rest));
    wrap(text, width).split('\n').enumerate().map(|(i, l)| if i == 0 { format!("{first}{l}") } else { format!("{rest}{l}") }).collect::<Vec<_>>().join("\n")
}

fn header(state: State, message: &str) -> String {
    let (s, bar) = match state {
        State::Active => (style(&[CYAN], sym().active), style(&[CYAN], sym().bar)),
        State::Cancel => (style(&[RED], sym().cancel), style(&[RED], sym().bar)),
        State::Error => (style(&[YELLOW], sym().error), style(&[YELLOW], sym().bar)),
        State::Submit => (style(&[GREEN], sym().submit), style(&[GREEN], sym().bar)),
    };
    format!("{}\n{}\n", gray(sym().bar), with_prefix(message, &format!("{s}  "), &format!("{bar}  ")))
}

/// The header text and password prompts draw: the message as it is.
fn plain_header(state: State, message: &str) -> String {
    let s = match state {
        State::Active => style(&[CYAN], sym().active),
        State::Cancel => style(&[RED], sym().cancel),
        State::Error => style(&[YELLOW], sym().error),
        State::Submit => style(&[GREEN], sym().submit),
    };
    format!("{}\n{s}  {message}\n", gray(sym().bar))
}

fn footer(items: &[&str]) -> String {
    format!("{}  {}\n{}", style(&[CYAN], sym().bar), items.join(" • "), style(&[CYAN], sym().bar_end))
}

/// What a prompt returns: the answer, or None when it was cancelled (`isCancel`).
pub type Answer<T> = Option<T>;

pub struct Choice {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

impl Choice {
    pub fn new(value: &str, label: &str, hint: Option<&str>) -> Choice {
        Choice { value: value.into(), label: label.into(), hint: hint.map(String::from) }
    }
}

fn hint_of(c: &Choice) -> String {
    c.hint.as_ref().map_or(String::new(), |h| format!(" {}", dim(&format!("({h})"))))
}

pub fn begin() {
    let mut r = RESTORE.lock().unwrap_or_else(|e| e.into_inner());
    if r.is_none() {
        *r = Some(Raw::enter());
    }
}

/// After an answer, keys left from the same read are dropped: readline hands them to no listener.
fn end() {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(RESTORE.lock().unwrap_or_else(|e| e.into_inner()).take());
}

/// `p.select`.
pub fn select(message: &str, options: &[Choice], initial: &str) -> Answer<String> {
    begin();
    let mut cursor = options.iter().position(|o| o.value == initial).unwrap_or(0);
    let mut painter = Painter { prev: None };
    let mut state = State::Active;
    loop {
        let head = header(state, message);
        let frame = match state {
            State::Submit => format!("{head}{}", with_prefix(&dim(&options[cursor].label), &format!("{}  ", gray(sym().bar)), &format!("{}  ", gray(sym().bar)))),
            State::Cancel => format!("{head}{}  {}\n{}", gray(sym().bar), style(&[STRIKE, DIM], &options[cursor].label), gray(sym().bar)),
            _ => {
                let bar = format!("{}  ", style(&[CYAN], sym().bar));
                let lines: Vec<String> = options
                    .iter()
                    .enumerate()
                    .map(|(i, o)| if i == cursor { format!("{} {}{}", style(&[GREEN], sym().radio_on), o.label, hint_of(o)) } else { format!("{} {}", dim(sym().radio_off), dim(&o.label)) })
                    .collect();
                format!("{head}{bar}{}\n{}\n", lines.join(&format!("\n{bar}")), footer(&[&format!("{} to navigate", dim("↑/↓")), &format!("{} confirm", dim("Enter:"))]))
            }
        };
        painter.draw(&frame);
        if matches!(state, State::Submit | State::Cancel) {
            painter.close();
            end();
            return (state == State::Submit).then(|| options[cursor].value.clone());
        }
        match next_key() {
            Key::Up | Key::Left | Key::Char('k' | 'h') => cursor = if cursor == 0 { options.len() - 1 } else { cursor - 1 },
            Key::Down | Key::Right | Key::Char('j' | 'l') => cursor = if cursor + 1 == options.len() { 0 } else { cursor + 1 },
            Key::Return => state = State::Submit,
            Key::Escape | Key::CtrlC => state = State::Cancel,
            _ => {}
        }
    }
}

/// `p.multiselect` with `required: false`.
pub fn multiselect(message: &str, options: &[Choice]) -> Answer<Vec<String>> {
    begin();
    let mut cursor = 0;
    let mut chosen: Vec<String> = vec![];
    let mut painter = Painter { prev: None };
    let mut state = State::Active;
    loop {
        let head = header(state, message);
        let frame = match state {
            State::Submit => {
                let picked: Vec<String> = options.iter().filter(|o| chosen.contains(&o.value)).map(|o| dim(&o.label)).collect();
                let text = if picked.is_empty() { dim("none") } else { picked.join(&dim(", ")) };
                format!("{head}{}", with_prefix(&text, &format!("{}  ", gray(sym().bar)), &format!("{}  ", gray(sym().bar))))
            }
            State::Cancel => {
                let picked: Vec<String> = options.iter().filter(|o| chosen.contains(&o.value)).map(|o| style(&[STRIKE, DIM], &o.label)).collect();
                if picked.is_empty() {
                    format!("{head}{}", gray(sym().bar))
                } else {
                    format!("{head}{}  {}\n{}", gray(sym().bar), picked.join(&dim(", ")), gray(sym().bar))
                }
            }
            _ => {
                let bar = format!("{}  ", style(&[CYAN], sym().bar));
                let lines: Vec<String> = options
                    .iter()
                    .enumerate()
                    .map(|(i, o)| {
                        let on = chosen.contains(&o.value);
                        match (i == cursor, on) {
                            (true, true) => format!("{} {}{}", style(&[GREEN], sym().box_selected), o.label, hint_of(o)),
                            (false, true) => format!("{} {}{}", style(&[GREEN], sym().box_selected), dim(&o.label), hint_of(o)),
                            (true, false) => format!("{} {}{}", style(&[CYAN], sym().box_active), o.label, hint_of(o)),
                            (false, false) => format!("{} {}", dim(sym().box_off), dim(&o.label)),
                        }
                    })
                    .collect();
                format!("{head}{bar}{}\n{}\n", lines.join(&format!("\n{bar}")), footer(&[&format!("{} to navigate", dim("↑/↓")), &format!("{} select", dim("Space:")), &format!("{} confirm", dim("Enter:"))]))
            }
        };
        painter.draw(&frame);
        if matches!(state, State::Submit | State::Cancel) {
            painter.close();
            end();
            return (state == State::Submit).then_some(chosen);
        }
        match next_key() {
            Key::Up | Key::Left | Key::Char('k' | 'h') => cursor = if cursor == 0 { options.len() - 1 } else { cursor - 1 },
            Key::Down | Key::Right | Key::Char('j' | 'l') => cursor = if cursor + 1 == options.len() { 0 } else { cursor + 1 },
            Key::Space => {
                let v = &options[cursor].value;
                if let Some(at) = chosen.iter().position(|c| c == v) {
                    chosen.remove(at);
                } else {
                    chosen.push(v.clone());
                }
            }
            Key::Char('a' | 'A') => chosen = if chosen.len() == options.len() { vec![] } else { options.iter().map(|o| o.value.clone()).collect() },
            Key::Char('i' | 'I') => chosen = options.iter().filter(|o| !chosen.contains(&o.value)).map(|o| o.value.clone()).collect(),
            Key::Return => state = State::Submit,
            Key::Escape | Key::CtrlC => state = State::Cancel,
            _ => {}
        }
    }
}

/// `p.confirm`. Y and N answer at once; any movement key flips the choice.
pub fn confirm(message: &str, initial: bool) -> Answer<bool> {
    begin();
    let mut value = initial;
    let mut painter = Painter { prev: None };
    let mut state = State::Active;
    loop {
        let head = header(state, message);
        let word = if value { "Yes" } else { "No" };
        let frame = match state {
            State::Submit => format!("{head}{}  {}", gray(sym().bar), dim(word)),
            State::Cancel => format!("{head}{}  {}\n{}", gray(sym().bar), style(&[STRIKE, DIM], word), gray(sym().bar)),
            _ => {
                let yes = if value { format!("{} Yes", style(&[GREEN], sym().radio_on)) } else { format!("{} {}", dim(sym().radio_off), dim("Yes")) };
                let no = if value { format!("{} {}", dim(sym().radio_off), dim("No")) } else { format!("{} No", style(&[GREEN], sym().radio_on)) };
                format!("{head}{}  {yes} {} {no}\n{}\n", style(&[CYAN], sym().bar), dim("/"), style(&[CYAN], sym().bar_end))
            }
        };
        painter.draw(&frame);
        if matches!(state, State::Submit | State::Cancel) {
            painter.close();
            end();
            return (state == State::Submit).then_some(value);
        }
        match next_key() {
            Key::Char(c) if c.eq_ignore_ascii_case(&'y') || c.eq_ignore_ascii_case(&'n') => {
                value = c.eq_ignore_ascii_case(&'y');
                state = State::Submit;
            }
            Key::Up | Key::Down | Key::Left | Key::Right | Key::Space | Key::Enter | Key::Char('k' | 'j' | 'h' | 'l') => value = !value,
            Key::Return => state = State::Submit,
            Key::Escape | Key::CtrlC => state = State::Cancel,
            _ => {}
        }
    }
}

/// A line being typed, with a cursor, edited as readline edits it.
struct Line {
    text: Vec<char>,
    at: usize,
}

impl Line {
    /// True when the key changed or moved through the line.
    fn edit(&mut self, k: &Key) -> bool {
        match k {
            Key::Char(c) => {
                self.text.insert(self.at, *c);
                self.at += 1;
            }
            Key::Space => {
                self.text.insert(self.at, ' ');
                self.at += 1;
            }
            Key::Backspace if self.at > 0 => {
                self.at -= 1;
                self.text.remove(self.at);
            }
            Key::Delete if self.at < self.text.len() => {
                self.text.remove(self.at);
            }
            Key::Left if self.at > 0 => self.at -= 1,
            Key::Right if self.at < self.text.len() => self.at += 1,
            Key::Home => self.at = 0,
            Key::End => self.at = self.text.len(),
            Key::KillBack => {
                self.text.drain(..self.at);
                self.at = 0;
            }
            Key::KillForward => self.text.truncate(self.at),
            _ => return false,
        }
        true
    }

    fn value(&self) -> String {
        self.text.iter().collect()
    }

    fn with_cursor(&self, shown: &[char]) -> String {
        if self.at >= shown.len() {
            return shown.iter().collect::<String>() + "█";
        }
        let before: String = shown[..self.at].iter().collect();
        let after: String = shown[self.at + 1..].iter().collect();
        format!("{before}{}{after}", style(&[INVERSE], &shown[self.at].to_string()))
    }
}

/// `p.text` and `p.password`: Enter runs `validate`, whose message keeps the prompt open.
fn typed(message: &str, masked: bool, validate: &dyn Fn(&str) -> Option<String>) -> Answer<String> {
    begin();
    let mut line = Line { text: vec![], at: 0 };
    let mut painter = Painter { prev: None };
    let mut state = State::Active;
    let mut error = String::new();
    loop {
        let head = plain_header(state, message);
        let value = line.value();
        let shown: Vec<char> = if masked { line.text.iter().map(|_| sym().mask.chars().next().unwrap_or('•')).collect() } else { line.text.clone() };
        let shown_text: String = shown.iter().collect();
        let empty = style(&[INVERSE, HIDDEN], "_");
        let frame = match state {
            State::Submit if masked => format!("{head}{}  {}", gray(sym().bar), if shown_text.is_empty() { String::new() } else { dim(&shown_text) }),
            State::Submit => format!("{head}{}{}", gray(sym().bar), if value.is_empty() { String::new() } else { format!("  {}", dim(&value)) }),
            State::Cancel => format!("{head}{}{}", gray(sym().bar), if value.is_empty() { String::new() } else { format!("  {}\n{}", style(&[STRIKE, DIM], &shown_text), gray(sym().bar)) }),
            State::Error => {
                let typed = if masked { shown_text.clone() } else if value.is_empty() { empty } else { line.with_cursor(&shown) };
                format!("{}\n{}  {typed}\n{}  {}\n", head.trim(), style(&[YELLOW], sym().bar), style(&[YELLOW], sym().bar_end), style(&[YELLOW], &error))
            }
            State::Active => {
                let typed = if value.is_empty() && !masked { empty } else if masked && value.is_empty() { empty } else { line.with_cursor(&shown) };
                format!("{head}{}  {typed}\n{}\n", style(&[CYAN], sym().bar), style(&[CYAN], sym().bar_end))
            }
        };
        painter.draw(&frame);
        if matches!(state, State::Submit | State::Cancel) {
            painter.close();
            end();
            return (state == State::Submit).then_some(value);
        }
        let k = next_key();
        if state == State::Error {
            state = State::Active;
        }
        match k {
            Key::Return => match validate(&value) {
                Some(e) => {
                    error = e;
                    state = State::Error;
                }
                None => state = State::Submit,
            },
            Key::Escape | Key::CtrlC => state = State::Cancel,
            k => {
                line.edit(&k);
            }
        }
    }
}

pub fn text(message: &str, validate: &dyn Fn(&str) -> Option<String>) -> Answer<String> {
    typed(message, false, validate)
}

pub fn password(message: &str, validate: &dyn Fn(&str) -> Option<String>) -> Answer<String> {
    typed(message, true, validate)
}

// ─── Spinner ─────────────────────────────────────────────────────────────────

/// `p.spinner`: frames every 80 ms beside a message whose trailing dots are drawn as they grow.
pub struct Spinner {
    message: Arc<Mutex<String>>,
    running: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Clears what the spinner last drew.
fn erase_line(last: &str, cols: usize) {
    let up = rows_above(last, cols);
    let mut s = String::new();
    if up > 0 {
        s.push_str(&format!("\x1b[{up}A"));
    }
    s.push_str("\x1b[G\x1b[J");
    out(&s);
}

impl Spinner {
    pub fn start(message: &str) -> Spinner {
        out(&format!("{}\n", gray(sym().bar)));
        let msg = Arc::new(Mutex::new(message.trim_end_matches('.').to_string()));
        let running = Arc::new(AtomicBool::new(true));
        let (m, r) = (msg.clone(), running.clone());
        let worker = std::thread::spawn(move || {
            let mut i = 0usize;
            let mut dots = 0.0f64;
            let mut last: Option<String> = None;
            let cols = columns();
            while r.load(Ordering::SeqCst) {
                if let Some(l) = &last {
                    erase_line(l, cols);
                }
                let text = format!("{}  {}{}", style(&[MAGENTA], sym().frames[i]), m.lock().unwrap_or_else(|e| e.into_inner()), ".".repeat((dots.floor() as usize).min(3)));
                out(&text);
                last = Some(text);
                i = (i + 1) % 4;
                dots = if dots < 4.0 { dots + 0.125 } else { 0.0 };
                std::thread::sleep(Duration::from_millis(80));
            }
            if let Some(l) = &last {
                erase_line(l, cols);
            }
        });
        Spinner { message: msg, running, worker: Mutex::new(Some(worker)) }
    }

    pub fn message(&self, m: &str) {
        *self.message.lock().unwrap_or_else(|e| e.into_inner()) = m.trim_end_matches('.').to_string();
    }

    /// Clears the spinner and writes the final line. Only the first call writes.
    pub fn stop(&self, m: &str) {
        self.running.store(false, Ordering::SeqCst);
        let Some(w) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let _ = w.join();
        out(&format!("{}  {m}\n", style(&[GREEN], sym().submit)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_split_like_readline_names_them() {
        assert_eq!(parse_keys(b"\r\r"), vec![Key::Return, Key::Return]);
        assert_eq!(parse_keys(b"\x1b[B \n"), vec![Key::Down, Key::Space, Key::Enter]);
        assert_eq!(parse_keys(b"\x1b"), vec![Key::Escape]);
        assert_eq!(parse_keys(b"y\x03\x7f"), vec![Key::Char('y'), Key::CtrlC, Key::Backspace]);
        assert_eq!(parse_keys(b"\x1b[3~"), vec![Key::Delete]);
    }

    #[test]
    fn text_wraps_by_word_and_breaks_a_word_longer_than_a_row() {
        assert_eq!(wrap("aaa bbb", 5), "aaa \nbbb");
        assert_eq!(wrap("ab cdefghij", 4), "ab \ncdef\nghij");
        assert_eq!(wrap("short\nlines", 80), "short\nlines");
    }

    #[test]
    fn a_frame_counts_the_rows_a_long_line_wraps_into() {
        assert_eq!(rows_above("a\nb\n", 80), 2);
        assert_eq!(rows_above(&format!("{}\n", "x".repeat(100)), 80), 2);
        assert_eq!(rows_above("\x1b[36mab\x1b[39m", 80), 0);
    }
}
