//! Full-screen interactive terminal UI (TUI) for the session loop.
//!
//! An opencode-style chat window: a header with session/mode/agents, a
//! scrollable transcript of the activity stream (user messages, streamed
//! assistant text, tool calls/results, delegations, checks, promotions), an
//! input box with history and editing, a status line, and an approval modal
//! for `Ask`-class decisions.
//!
//! The crate has no external dependencies, so terminal handling is a small
//! amount of libc FFI (`tcgetattr`/`tcsetattr`/`cfmakeraw`/`ioctl`) plus ANSI
//! escape sequences. Linux/glibc only (matching the binary target).
//!
//! The REPL engine (`crate::repl::Repl`) keeps running on a worker thread;
//! this module consumes its output as [`TuiEvent`]s and feeds keystrokes back
//! as command lines, so `/cancel`, `/status`, `/quit`, approvals and the
//! existing `/goal`/`/grind`/`/plan` machinery all work unchanged.

use crate::agent::ApprovalPrompt;
use crate::error::{HarnessError, Result};
use crate::types::Role;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Events from the REPL worker thread
// ---------------------------------------------------------------------------

/// Messages sent from the REPL worker thread to the TUI main loop.
#[derive(Debug)]
pub enum TuiEvent {
    /// Plain text written to the REPL's `out` stream (rendered event lines,
    /// command results, errors, …).
    Output(String),
    /// Streamed assistant text for a role.
    Delta { role: Role, text: String },
    /// An approval prompt is pending: show the modal and send the answer
    /// (`y` / `n` / `a` / `/cancel`) back through the command channel.
    Approval(ApprovalPrompt),
    /// Session header changed (`/session N`, `/mode M`).
    Meta {
        session: Option<u32>,
        mode: Option<String>,
    },
    /// The REPL loop finished; the TUI should exit and restore the terminal.
    Exited,
}

/// `Write` adaptor that turns the REPL's text output into [`TuiEvent::Output`]
/// chunks (UTF-8 safe across split writes).
pub struct TuiWriter {
    tx: Sender<TuiEvent>,
    buf: Vec<u8>,
}

impl TuiWriter {
    pub fn new(tx: Sender<TuiEvent>) -> TuiWriter {
        TuiWriter {
            tx,
            buf: Vec::new(),
        }
    }
}

impl Write for TuiWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        let text = match std::str::from_utf8(&self.buf) {
            Ok(s) => {
                let t = s.to_string();
                self.buf.clear();
                t
            }
            Err(e) if e.error_len().is_none() => {
                // Incomplete multi-byte char at the end: flush the valid prefix.
                let valid = e.valid_up_to();
                let t = String::from_utf8_lossy(&self.buf[..valid]).into_owned();
                self.buf.drain(..valid);
                t
            }
            Err(_) => {
                let t = String::from_utf8_lossy(&self.buf).into_owned();
                self.buf.clear();
                t
            }
        };
        if !text.is_empty() {
            let _ = self.tx.send(TuiEvent::Output(text));
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Keyboard input
// ---------------------------------------------------------------------------

/// Decoded terminal key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Tab,
    Esc,
    CtrlA,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlK,
    CtrlL,
    CtrlN,
    CtrlP,
    CtrlU,
    CtrlW,
}

/// Incremental byte-stream → key decoder (handles UTF-8 and ANSI escape
/// sequences split across reads).
#[derive(Debug, Default)]
pub struct KeyParser {
    buf: Vec<u8>,
}

impl KeyParser {
    pub fn new() -> KeyParser {
        KeyParser { buf: Vec::new() }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.buf.extend_from_slice(bytes);
        let mut keys = Vec::new();
        loop {
            if self.buf.is_empty() {
                break;
            }
            let b = self.buf[0];
            if b == 0x1b {
                if self.buf.len() == 1 {
                    keys.push(Key::Esc);
                    self.buf.remove(0);
                    continue;
                }
                let second = self.buf[1];
                if second == b'[' || second == b'O' {
                    // Find the final byte of the CSI/SS3 sequence.
                    let mut end = None;
                    for (i, byte) in self.buf.iter().enumerate().skip(2) {
                        if (0x40..=0x7e).contains(byte) {
                            end = Some(i);
                            break;
                        }
                    }
                    let Some(end) = end else {
                        if self.buf.len() > 16 {
                            self.buf.clear(); // malformed sequence: drop it
                        }
                        break; // wait for the rest of the sequence
                    };
                    let seq: Vec<u8> = self.buf[..=end].to_vec();
                    self.buf.drain(..=end);
                    if let Some(k) = decode_csi(&seq) {
                        keys.push(k);
                    }
                    continue;
                }
                // ESC followed by an ordinary key: treat as Esc, then the key.
                keys.push(Key::Esc);
                self.buf.remove(0);
                continue;
            }
            match b {
                b'\r' | b'\n' => {
                    keys.push(Key::Enter);
                    self.buf.remove(0);
                }
                0x7f | 0x08 => {
                    keys.push(Key::Backspace);
                    self.buf.remove(0);
                }
                b'\t' => {
                    keys.push(Key::Tab);
                    self.buf.remove(0);
                }
                0x03 => {
                    keys.push(Key::CtrlC);
                    self.buf.remove(0);
                }
                0x04 => {
                    keys.push(Key::CtrlD);
                    self.buf.remove(0);
                }
                0x0c => {
                    keys.push(Key::CtrlL);
                    self.buf.remove(0);
                }
                0x15 => {
                    keys.push(Key::CtrlU);
                    self.buf.remove(0);
                }
                0x17 => {
                    keys.push(Key::CtrlW);
                    self.buf.remove(0);
                }
                0x01 => {
                    keys.push(Key::CtrlA);
                    self.buf.remove(0);
                }
                0x05 => {
                    keys.push(Key::CtrlE);
                    self.buf.remove(0);
                }
                0x0b => {
                    keys.push(Key::CtrlK);
                    self.buf.remove(0);
                }
                0x10 => {
                    keys.push(Key::CtrlP);
                    self.buf.remove(0);
                }
                0x0e => {
                    keys.push(Key::CtrlN);
                    self.buf.remove(0);
                }
                0..=0x1f => {
                    self.buf.remove(0); // ignore other control bytes
                }
                _ => {
                    let len = utf8_len(b);
                    if self.buf.len() < len {
                        break; // wait for the rest of the character
                    }
                    let chunk = self.buf[..len].to_vec();
                    match std::str::from_utf8(&chunk) {
                        Ok(s) => {
                            if let Some(c) = s.chars().next() {
                                keys.push(Key::Char(c));
                            }
                            self.buf.drain(..len);
                        }
                        Err(_) => {
                            self.buf.remove(0);
                        }
                    }
                }
            }
        }
        keys
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

fn decode_csi(seq: &[u8]) -> Option<Key> {
    // seq = ESC [ ... final   or   ESC O final
    if seq.len() < 3 {
        return None;
    }
    let final_byte = *seq.last()?;
    let body = &seq[2..seq.len() - 1];
    match final_byte {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'~' => {
            let params = std::str::from_utf8(body).ok()?;
            let n = params.split(';').next()?.parse::<u32>().ok()?;
            match n {
                1 | 7 => Some(Key::Home),
                4 | 8 => Some(Key::End),
                5 => Some(Key::PageUp),
                6 => Some(Key::PageDown),
                3 => Some(Key::Delete),
                _ => None,
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Terminal control (libc FFI + ANSI escapes)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 32],
    c_ispeed: u32,
    c_ospeed: u32,
}

#[repr(C)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

extern "C" {
    fn tcgetattr(fd: i32, termios: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, optional_actions: i32, termios: *const Termios) -> i32;
    fn cfmakeraw(termios: *mut Termios);
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
}

const TCSANOW: i32 = 0;
const TCSAFLUSH: i32 = 2;
const TIOCGWINSZ: u64 = 0x5413;
const SIGHUP: i32 = 1;
const SIGTERM: i32 = 15;

static STOP_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: i32) {
    STOP_SIGNAL.store(true, Ordering::SeqCst);
}

/// RAII guard for raw mode + alternate screen. Restores the terminal on drop.
pub struct Terminal {
    saved: Option<Termios>,
    active: bool,
}

impl Terminal {
    /// Enter raw mode, the alternate screen, disable auto-wrap and hide the
    /// cursor. Fails when stdin is not a terminal.
    pub fn enter() -> Result<Terminal> {
        unsafe {
            let mut t: Termios = std::mem::zeroed();
            if tcgetattr(0, &mut t) != 0 {
                return Err(HarnessError::other(
                    "the TUI needs an interactive terminal (stdin is not a tty); use --repl for scripted input",
                ));
            }
            let saved = t;
            cfmakeraw(&mut t);
            if tcsetattr(0, TCSAFLUSH, &t) != 0 {
                return Err(HarnessError::other("failed to switch the terminal to raw mode"));
            }
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x1b[?1049h\x1b[?7l\x1b[2J\x1b[H\x1b[?25l");
            let _ = out.flush();
            signal(SIGTERM, handle_stop_signal as *const () as usize);
            signal(SIGHUP, handle_stop_signal as *const () as usize);
            STOP_SIGNAL.store(false, Ordering::SeqCst);
            Ok(Terminal {
                saved: Some(saved),
                active: true,
            })
        }
    }

    /// Restore the terminal (idempotent).
    pub fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b[0m\x1b[?25h\x1b[?7h\x1b[?1049l");
        let _ = out.flush();
        if let Some(t) = self.saved {
            unsafe {
                tcsetattr(0, TCSANOW, &t);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Current terminal size as `(cols, rows)`; falls back to 80×24.
pub fn term_size() -> (usize, usize) {
    let mut ws = WinSize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let r = unsafe { ioctl(1, TIOCGWINSZ, &mut ws) };
    if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (80, 24)
    }
}

// ---------------------------------------------------------------------------
// TUI state and rendering
// ---------------------------------------------------------------------------

/// Visual style for one transcript line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    User,
    Role(Role),
    Tool,
    ToolOk,
    ToolDeny,
    Delegate,
    Check,
    Promotion,
    Error,
    Dim,
    Bold,
}

fn style_sgr(style: Style, color: bool) -> &'static str {
    if !color {
        return "";
    }
    match style {
        Style::Plain => "",
        Style::User => "\x1b[1;36m",
        Style::Role(Role::Planner) => "\x1b[1;35m",
        Style::Role(Role::Manager) => "\x1b[1;34m",
        Style::Role(Role::Coder) => "\x1b[1;32m",
        Style::Tool => "\x1b[36m",
        Style::ToolOk => "\x1b[32m",
        Style::ToolDeny => "\x1b[31m",
        Style::Delegate => "\x1b[1;35m",
        Style::Check => "\x1b[33m",
        Style::Promotion => "\x1b[32m",
        Style::Error => "\x1b[1;31m",
        Style::Dim => "\x1b[2m",
        Style::Bold => "\x1b[1m",
    }
}

const SGR_RESET: &str = "\x1b[0m";

/// One transcript entry.
#[derive(Debug, Clone)]
enum Entry {
    /// Text the user submitted from the input box.
    User(String),
    /// Streamed assistant text for a role.
    Stream { role: Role, text: String },
    /// One rendered activity line (tool call, check, status, …).
    Line { style: Style, text: String },
}

/// Pending approval prompt shown as a modal band.
#[derive(Debug, Clone)]
pub struct ApprovalModal {
    pub prompt: ApprovalPrompt,
}

/// What the main loop should do after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    /// Send a line to the REPL command channel.
    Send(String),
}

/// The TUI's view state. Pure state machine: no terminal I/O happens here,
/// so it is unit-testable without a pty.
pub struct TuiState {
    pub version: String,
    pub session: u32,
    pub project_root: String,
    pub mode: String,
    entries: Vec<Entry>,
    out_buf: String,
    input: String,
    /// Byte index into `input` (always on a char boundary).
    cursor: usize,
    history: Vec<String>,
    hist_idx: Option<usize>,
    draft: String,
    /// Lines scrolled up from the bottom (0 = follow the tail).
    scroll: usize,
    modal: Option<ApprovalModal>,
    running_since: Option<Instant>,
    active_role: Option<Role>,
    last_ctrl_c: Option<Instant>,
    exited: bool,
    width: usize,
    height: usize,
    color: bool,
}

impl TuiState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        version: &str,
        session: u32,
        project_root: &str,
        mode: &str,
        agent_lines: Vec<String>,
        goal: Option<&str>,
    ) -> TuiState {
        let mut s = TuiState {
            version: version.to_string(),
            session,
            project_root: project_root.to_string(),
            mode: mode.to_string(),
            entries: Vec::new(),
            out_buf: String::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            hist_idx: None,
            draft: String::new(),
            scroll: 0,
            modal: None,
            running_since: None,
            active_role: None,
            last_ctrl_c: None,
            exited: false,
            width: 80,
            height: 24,
            color: std::env::var_os("NO_COLOR").is_none(),
        };
        s.entries.push(Entry::Line {
            style: Style::Bold,
            text: format!("harness {version} — session {session} · mode {mode}"),
        });
        s.entries.push(Entry::Line {
            style: Style::Dim,
            text: format!("project_root: {project_root}"),
        });
        for line in agent_lines {
            s.entries.push(Entry::Line {
                style: Style::Plain,
                text: format!("  {line}"),
            });
        }
        if let Some(g) = goal {
            s.entries.push(Entry::Line {
                style: Style::Bold,
                text: format!("goal: {g}"),
            });
        }
        s.entries.push(Entry::Line {
            style: Style::Dim,
            text: "type a message to run the Manager, or /help for commands".into(),
        });
        s
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(10);
        self.height = height.max(4);
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn exited(&self) -> bool {
        self.exited
    }

    pub fn mark_exited(&mut self) {
        self.exited = true;
    }

    pub fn is_running(&self) -> bool {
        self.running_since.is_some()
    }

    pub fn modal(&self) -> Option<&ApprovalModal> {
        self.modal.as_ref()
    }

    /// True when the status line shows something that will expire on its own
    /// (Ctrl-C quit hint, pending-approval reminder), so the loop redraws.
    pub fn has_transient_status(&self) -> bool {
        if self.modal.is_some() {
            return true;
        }
        self.last_ctrl_c
            .map(|t| t.elapsed() < Duration::from_secs(2))
            .unwrap_or(false)
    }

    /// Feed one event from the REPL worker thread.
    pub fn push_event(&mut self, ev: TuiEvent) {
        match ev {
            TuiEvent::Output(text) => self.feed_output(&text),
            TuiEvent::Delta { role, text } => {
                if text.is_empty() {
                    return;
                }
                self.active_role = Some(role);
                let append = matches!(
                    self.entries.last(),
                    Some(Entry::Stream { role: r, .. }) if *r == role
                );
                if append {
                    if let Some(Entry::Stream { text: t, .. }) = self.entries.last_mut() {
                        t.push_str(&text);
                    }
                } else {
                    self.entries.push(Entry::Stream { role, text });
                }
            }
            TuiEvent::Approval(prompt) => {
                if self.running_since.is_none() {
                    self.running_since = Some(Instant::now());
                }
                self.modal = Some(ApprovalModal { prompt });
            }
            TuiEvent::Meta { session, mode } => {
                if let Some(s) = session {
                    self.session = s;
                }
                if let Some(m) = mode {
                    self.mode = m;
                }
            }
            TuiEvent::Exited => {
                self.exited = true;
            }
        }
    }

    fn feed_output(&mut self, text: &str) {
        self.out_buf.push_str(text);
        while let Some(pos) = self.out_buf.find('\n') {
            let raw: String = self.out_buf.drain(..=pos).collect();
            let line = raw.trim_end_matches('\n').trim_end_matches('\r');
            let clean = sanitize(line);
            if clean.starts_with("[done]")
                || clean.starts_with("[stopped]")
                || clean.starts_with("[error]")
                || clean.starts_with("error:")
            {
                self.running_since = None;
                self.active_role = None;
            }
            let style = classify_line(&clean);
            self.entries.push(Entry::Line {
                style,
                text: clean,
            });
        }
    }

    /// Handle one decoded key. Returns actions for the main loop (sending a
    /// line to the REPL command channel).
    pub fn handle_key(&mut self, key: Key) -> Vec<TuiAction> {
        // ---- approval modal captures all input --------------------------
        if self.modal.is_some() {
            let can_always = self
                .modal
                .as_ref()
                .map(|m| m.prompt.can_always)
                .unwrap_or(false);
            let answer = match key {
                Key::Char('y') | Key::Char('Y') => Some("y".to_string()),
                Key::Char('n') | Key::Char('N') | Key::Esc => Some("n".to_string()),
                Key::Char('a') | Key::Char('A') if can_always => Some("a".to_string()),
                Key::CtrlC => Some("/cancel".to_string()),
                _ => None,
            };
            if let Some(a) = answer {
                self.modal = None;
                return vec![TuiAction::Send(a)];
            }
            return Vec::new();
        }

        match key {
            Key::Char(c) => {
                self.input.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            Key::Enter => {
                let line = self.input.trim().to_string();
                if line.is_empty() {
                    return Vec::new();
                }
                self.push_history(&line);
                self.input.clear();
                self.cursor = 0;
                self.entries.push(Entry::User(line.clone()));
                self.scroll = 0;
                if starts_run(&line) {
                    self.running_since = Some(Instant::now());
                    self.active_role = None;
                }
                return vec![TuiAction::Send(line)];
            }
            Key::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.input, self.cursor);
                    self.input.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                }
            }
            Key::Delete => {
                if self.cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.cursor);
                    self.input.replace_range(self.cursor..next, "");
                }
            }
            Key::Left => {
                self.cursor = prev_char_boundary(&self.input, self.cursor);
            }
            Key::Right => {
                self.cursor = next_char_boundary(&self.input, self.cursor);
            }
            Key::Home | Key::CtrlA => self.cursor = 0,
            Key::End | Key::CtrlE => self.cursor = self.input.len(),
            Key::CtrlU => {
                self.input.clear();
                self.cursor = 0;
            }
            Key::CtrlK => {
                self.input.truncate(self.cursor);
            }
            Key::CtrlW => {
                let mut end = self.cursor;
                while end > 0
                    && self.input[..end]
                        .chars()
                        .next_back()
                        .map(|c| c.is_whitespace())
                        .unwrap_or(false)
                {
                    end = prev_char_boundary(&self.input, end);
                }
                while end > 0
                    && !self.input[..end]
                        .chars()
                        .next_back()
                        .map(|c| c.is_whitespace())
                        .unwrap_or(true)
                {
                    end = prev_char_boundary(&self.input, end);
                }
                self.input.replace_range(end..self.cursor, "");
                self.cursor = end;
            }
            Key::Up | Key::CtrlP => self.history_prev(),
            Key::Down | Key::CtrlN => self.history_next(),
            Key::PageUp => {
                let page = self.height.saturating_sub(4).max(1);
                self.scroll = self.scroll.saturating_add(page);
            }
            Key::PageDown => {
                let page = self.height.saturating_sub(4).max(1);
                self.scroll = self.scroll.saturating_sub(page);
            }
            Key::Esc => {
                // Esc at the top level jumps back to the live tail.
                self.scroll = 0;
            }
            Key::CtrlC => {
                if self.running_since.is_some() {
                    return vec![TuiAction::Send("/cancel".into())];
                }
                if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    return Vec::new();
                }
                let repeat = self
                    .last_ctrl_c
                    .map(|t| t.elapsed() < Duration::from_secs(2))
                    .unwrap_or(false);
                if repeat {
                    self.last_ctrl_c = None;
                    return vec![TuiAction::Send("/quit".into())];
                }
                self.last_ctrl_c = Some(Instant::now());
            }
            Key::CtrlD => {
                if self.input.is_empty() {
                    return vec![TuiAction::Send("/quit".into())];
                }
                if self.cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.cursor);
                    self.input.replace_range(self.cursor..next, "");
                }
            }
            Key::CtrlL => { /* full-frame redraw happens every frame anyway */ }
            Key::Tab => {}
        }
        Vec::new()
    }

    fn push_history(&mut self, line: &str) {
        if self.history.last().map(|l| l.as_str()) != Some(line) {
            self.history.push(line.to_string());
        }
        self.hist_idx = None;
        self.draft.clear();
    }

    fn set_input(&mut self, s: String) {
        self.input = s;
        self.cursor = self.input.len();
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.hist_idx {
            None => {
                self.draft = self.input.clone();
                Some(self.history.len() - 1)
            }
            Some(i) => Some(i.saturating_sub(1)),
        };
        if let Some(i) = next {
            self.hist_idx = Some(i);
            let s = self.history[i].clone();
            self.set_input(s);
        }
    }

    fn history_next(&mut self) {
        match self.hist_idx {
            Some(i) if i + 1 < self.history.len() => {
                self.hist_idx = Some(i + 1);
                let s = self.history[i + 1].clone();
                self.set_input(s);
            }
            Some(_) => {
                self.hist_idx = None;
                let d = self.draft.clone();
                self.set_input(d);
            }
            None => {}
        }
    }

    /// Build the transcript's visual lines (wrapped to `width`).
    fn build_transcript(&self, width: usize) -> Vec<VisLine> {
        let mut out = Vec::new();
        for entry in &self.entries {
            match entry {
                Entry::User(text) => {
                    let inner = width.saturating_sub(4).max(1);
                    let chunks = wrap_text(text, inner);
                    for (i, chunk) in chunks.iter().enumerate() {
                        let lead = if i == 0 { "› " } else { "  " };
                        out.push(VisLine {
                            lead: Some((Style::User, lead.to_string())),
                            text: chunk.clone(),
                            style: Style::User,
                        });
                    }
                }
                Entry::Stream { role, text } => {
                    let prefix = format!("{} › ", role.key());
                    let pw = prefix.chars().count();
                    let inner = width.saturating_sub(pw + 2).max(1);
                    let chunks = wrap_text(text, inner);
                    for (i, chunk) in chunks.iter().enumerate() {
                        if i == 0 {
                            out.push(VisLine {
                                lead: Some((Style::Role(*role), prefix.clone())),
                                text: chunk.clone(),
                                style: Style::Plain,
                            });
                        } else {
                            out.push(VisLine {
                                lead: None,
                                text: format!("  {chunk}"),
                                style: Style::Plain,
                            });
                        }
                    }
                }
                Entry::Line { style, text } => {
                    for chunk in wrap_text(text, width) {
                        out.push(VisLine {
                            lead: None,
                            text: chunk,
                            style: *style,
                        });
                    }
                }
            }
        }
        out
    }

    fn status_text(&self) -> String {
        if self.modal.is_some() {
            return " approval pending — y allow once · n deny · a always · Esc deny · Ctrl-C cancel run".into();
        }
        if let Some(started) = self.running_since {
            const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
            let elapsed = started.elapsed();
            let idx = ((elapsed.as_millis() / 100) % 4) as usize;
            let role = self.active_role.map(|r| r.key()).unwrap_or("agent");
            return format!(
                " {} {role} working {:.1}s · Ctrl-C cancels · PgUp/PgDn scroll",
                FRAMES[idx],
                elapsed.as_secs_f64()
            );
        }
        if self.scroll > 0 {
            return format!(
                " scrolled up {} line(s) · PgDn/PgUp scroll · Esc follow tail",
                self.scroll
            );
        }
        if let Some(t) = self.last_ctrl_c {
            if t.elapsed() < Duration::from_secs(2) {
                return " press Ctrl-C again to quit (or Ctrl-D on an empty prompt)".into();
            }
        }
        " Enter send · /help commands · PgUp/PgDn scroll · Ctrl-C twice to quit".into()
    }

    /// Render the full frame as ANSI escape output (rows positioned with
    /// cursor addressing, cursor placed in the input box).
    pub fn frame(&mut self) -> String {
        let width = self.width.max(10);
        let height = self.height.max(4);
        let body_h = height.saturating_sub(3).max(1);
        let mut rows: Vec<String> = Vec::with_capacity(height);

        // ---- header row --------------------------------------------------
        let title = format!(" harness {} · session {} ", self.version, self.session);
        let meta = format!(" mode {} · {} ", self.mode, self.project_root);
        let tw = title.chars().count();
        let mw = meta.chars().count();
        let header_text = if tw + mw <= width {
            format!("{title}{}{meta}", " ".repeat(width - tw - mw))
        } else {
            title.chars().take(width).collect()
        };
        let mut row = Row::new(width, self.color);
        row.push_reverse(&header_text);
        rows.push(row.finish());

        // ---- transcript rows --------------------------------------------
        let lines = self.build_transcript(width);
        let total = lines.len();
        let max_scroll = total.saturating_sub(body_h);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        let end = total - self.scroll;
        let start = end.saturating_sub(body_h);
        for i in 0..body_h {
            let mut row = Row::new(width, self.color);
            if let Some(line) = lines.get(start + i) {
                if let Some((st, lead)) = &line.lead {
                    row.push_styled(*st, lead);
                }
                row.push_styled(line.style, &line.text);
            }
            rows.push(row.finish());
        }

        // ---- approval modal band over the bottom of the transcript -------
        if let Some(modal) = &self.modal {
            let band_h = 4usize.min(body_h);
            let band_start = 1 + body_h - band_h; // index into `rows`
            let p = &modal.prompt;
            let always = if p.can_always { " · [a] always" } else { "" };
            let content = [
                format!(
                    " APPROVAL REQUIRED — {} wants to call {} ({})",
                    p.role.key(),
                    p.tool,
                    p.class
                ),
                format!(
                    " target: {}",
                    sanitize(&crate::agent::truncate_for_event(&p.target))
                ),
                String::new(),
                format!(" [y] allow once · [n] deny{always} · Esc deny · Ctrl-C cancel run"),
            ];
            for (i, text) in content.iter().enumerate() {
                let idx = band_start + i;
                if idx < 1 + body_h {
                    let mut row = Row::new(width, self.color);
                    row.push_reverse(text);
                    rows[idx] = row.finish();
                }
            }
        }

        // ---- input row ---------------------------------------------------
        let prompt_str = "› ";
        let prompt_w = prompt_str.chars().count();
        let avail = width.saturating_sub(prompt_w).max(1);
        let input_chars: Vec<char> = self.input.chars().collect();
        let cursor_chars = self.input[..self.cursor].chars().count();
        let start_char = if cursor_chars >= avail {
            cursor_chars + 1 - avail
        } else {
            0
        };
        let visible_input: String = input_chars.iter().skip(start_char).take(avail).collect();
        let mut row = Row::new(width, self.color);
        row.push_styled(Style::User, prompt_str);
        if self.input.is_empty() {
            row.push_styled(Style::Dim, "type a message, or /help for commands");
        } else {
            row.push_styled(Style::Plain, &visible_input);
        }
        rows.push(row.finish());

        // ---- status row --------------------------------------------------
        let status = self.status_text();
        let mut row = Row::new(width, self.color);
        row.push_reverse(&status);
        rows.push(row.finish());

        // ---- compose frame ----------------------------------------------
        let mut out = String::new();
        for (i, r) in rows.iter().enumerate() {
            out.push_str(&format!("\x1b[{};1H{}", i + 1, r));
            out.push_str("\x1b[K");
        }
        if self.modal.is_none() {
            let row_no = 1 + body_h + 1; // header + body + input row (1-based)
            let col = (1 + prompt_w + (cursor_chars - start_char)).min(width);
            out.push_str(&format!("\x1b[{};{}H\x1b[?25h", row_no, col));
        } else {
            out.push_str("\x1b[?25l");
        }
        out
    }
}

struct VisLine {
    lead: Option<(Style, String)>,
    text: String,
    style: Style,
}

/// Row builder: tracks visible char width, truncates and pads to full width.
struct Row {
    s: String,
    used: usize,
    width: usize,
    color: bool,
}

impl Row {
    fn new(width: usize, color: bool) -> Row {
        Row {
            s: String::new(),
            used: 0,
            width,
            color,
        }
    }

    fn push_styled(&mut self, style: Style, text: &str) {
        if self.used >= self.width {
            return;
        }
        let sgr = style_sgr(style, self.color);
        let mut started = false;
        for ch in sanitize(text).chars() {
            if self.used >= self.width {
                break;
            }
            if !started && !sgr.is_empty() {
                self.s.push_str(sgr);
                started = true;
            }
            self.s.push(ch);
            self.used += 1;
        }
        if started {
            self.s.push_str(SGR_RESET);
        }
    }

    /// Full-width reverse-video band (header, status, modal).
    fn push_reverse(&mut self, text: &str) {
        if self.color {
            self.s.push_str("\x1b[7m");
        }
        let mut n = 0usize;
        for ch in sanitize(text).chars() {
            if n >= self.width {
                break;
            }
            self.s.push(ch);
            n += 1;
        }
        while n < self.width {
            self.s.push(' ');
            n += 1;
        }
        if self.color {
            self.s.push_str(SGR_RESET);
        }
        self.used = self.width;
    }

    fn finish(mut self) -> String {
        while self.used < self.width {
            self.s.push(' ');
            self.used += 1;
        }
        self.s
    }
}

fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\t' => out.push_str("    "),
            c if (c as u32) < 0x20 || c == '\x7f' => {}
            c => out.push(c),
        }
    }
    out
}

fn classify_line(line: &str) -> Style {
    if line.starts_with("[error]") || line.starts_with("error:") {
        Style::Error
    } else if line.starts_with("[tool]") {
        Style::Tool
    } else if line.starts_with("  ok ") {
        Style::ToolOk
    } else if line.starts_with("  denied ") || line.starts_with("  failed ") {
        Style::ToolDeny
    } else if line.starts_with("[delegate") {
        Style::Delegate
    } else if line.starts_with("  brief:") || line.starts_with("  acceptance:") {
        Style::Dim
    } else if line.starts_with("[check]") {
        Style::Check
    } else if line.starts_with("[promotion") {
        Style::Promotion
    } else if line.starts_with("[done]") {
        Style::Bold
    } else if line.starts_with("[stopped]") || line.starts_with("[cancelled]") {
        Style::Error
    } else if line.starts_with("[goal]") || line.starts_with("[grind]") || line.starts_with("[status]")
    {
        Style::Bold
    } else if line.starts_with("[workspace")
        || line.starts_with("[retry]")
        || line.starts_with("[repair]")
        || line.starts_with("  approved?")
    {
        Style::Dim
    } else {
        Style::Plain
    }
}

/// True when submitting `line` starts a model run (used for the spinner).
fn starts_run(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    if !t.starts_with('/') {
        return true;
    }
    let mut parts = t.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();
    match cmd {
        "/goal" | "/grind" | "/plan" => !arg.is_empty(),
        _ => false,
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Word-wrap `text` to `width` columns (hard-splits words longer than the
/// width). Newlines in `text` force a line break. Leading indentation is
/// preserved on the first visual line (continuation lines wrap flush left so
/// every row stays inside the width).
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.trim_end_matches('\r');
        if raw.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let leading = raw.len() - raw.trim_start_matches(' ').len();
        let indent = &raw[..leading];
        let body = &raw[leading..];
        let wrap_w = if indent.is_empty() {
            width
        } else {
            width.saturating_sub(leading).max(1)
        };
        let mut wrapped: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut cur_len = 0usize;
        for word in body.split(' ') {
            if word.is_empty() {
                continue;
            }
            let wlen = word.chars().count();
            if wlen > wrap_w {
                if !cur.is_empty() {
                    wrapped.push(std::mem::take(&mut cur));
                }
                let mut chunk = String::new();
                let mut chunk_len = 0usize;
                for ch in word.chars() {
                    chunk.push(ch);
                    chunk_len += 1;
                    if chunk_len == wrap_w {
                        wrapped.push(std::mem::take(&mut chunk));
                        chunk_len = 0;
                    }
                }
                cur = chunk;
                cur_len = chunk_len;
                continue;
            }
            if cur.is_empty() {
                cur.push_str(word);
                cur_len = wlen;
            } else if cur_len + 1 + wlen <= wrap_w {
                cur.push(' ');
                cur.push_str(word);
                cur_len += 1 + wlen;
            } else {
                wrapped.push(std::mem::take(&mut cur));
                cur.push_str(word);
                cur_len = wlen;
            }
        }
        wrapped.push(cur);
        for (i, mut l) in wrapped.into_iter().enumerate() {
            if i == 0 && !indent.is_empty() {
                l = format!("{indent}{l}");
            }
            lines.push(l);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

/// Spawn a thread that reads raw bytes from stdin and forwards them to the
/// TUI. It must only be started *after* [`Terminal::enter`] put the terminal
/// into raw mode (so a canonical-mode line buffer never swallows keys).
pub fn spawn_stdin_reader(tx: Sender<Vec<u8>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut in_ = std::io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match std::io::Read::read(&mut in_, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

/// Run the TUI until the REPL exits (or the terminal goes away / SIGTERM).
///
/// `events` carries [`TuiEvent`]s from the REPL worker thread; sent lines go
/// to `cmd_tx`. Raw stdin is read here, after raw mode is active.
pub fn run_tui(
    state: &mut TuiState,
    events: Receiver<TuiEvent>,
    cmd_tx: Sender<String>,
) -> Result<()> {
    let mut term = Terminal::enter()?;
    let (keys_tx, keys) = std::sync::mpsc::channel::<Vec<u8>>();
    let _reader = spawn_stdin_reader(keys_tx);
    let mut parser = KeyParser::new();
    let (w, h) = term_size();
    state.resize(w, h);
    let mut need_render = true;
    let mut last_anim = Instant::now();
    let mut quit_sent = false;
    let result = (|| -> Result<()> {
        loop {
            if STOP_SIGNAL.load(Ordering::SeqCst) || state.exited() {
                break;
            }
            let (w, h) = term_size();
            if (w, h) != state.size() {
                state.resize(w, h);
                need_render = true;
            }
            let mut got = false;
            while let Ok(ev) = events.try_recv() {
                state.push_event(ev);
                got = true;
            }
            match keys.recv_timeout(Duration::from_millis(30)) {
                Ok(bytes) => {
                    for k in parser.feed(&bytes) {
                        for act in state.handle_key(k) {
                            match act {
                                TuiAction::Send(line) => {
                                    if line == "/quit" {
                                        quit_sent = true;
                                    }
                                    let _ = cmd_tx.send(line);
                                }
                            }
                        }
                    }
                    got = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    state.mark_exited();
                }
            }
            // Re-drain events that arrived while waiting for keys.
            while let Ok(ev) = events.try_recv() {
                state.push_event(ev);
                got = true;
            }
            if got {
                need_render = true;
            }
            if state.is_running() && last_anim.elapsed() >= Duration::from_millis(100) {
                need_render = true;
                last_anim = Instant::now();
            } else if !state.is_running() && last_anim.elapsed() >= Duration::from_millis(500) {
                // Expiring transient status hints (the Ctrl-C twice-to-quit
                // notice, modal reminders) need a redraw to clear.
                if state.has_transient_status() {
                    need_render = true;
                }
                last_anim = Instant::now();
            }
            if state.exited() {
                break;
            }
            if need_render {
                let frame = state.frame();
                let mut out = std::io::stdout();
                let _ = out.write_all(frame.as_bytes());
                let _ = out.flush();
                need_render = false;
            }
        }
        Ok(())
    })();
    // Leave the REPL promptly if we are exiting without a user `/quit`.
    if !quit_sent {
        if state.is_running() {
            let _ = cmd_tx.send("/cancel".into());
        }
        let _ = cmd_tx.send("/quit".into());
    }
    term.restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_state() -> TuiState {
        let mut s = TuiState::new(
            "0.1.1",
            1,
            "/tmp/proj",
            "ask",
            vec!["agent manager: enabled (m)".into()],
            None,
        );
        s.resize(80, 24);
        s
    }

    fn prompt(can_always: bool) -> ApprovalPrompt {
        ApprovalPrompt {
            role: Role::Coder,
            tool: "bash".into(),
            target: "ls".into(),
            class: "shell",
            can_always,
        }
    }

    /// Remove SGR escapes and cursor addressing so assertions can look at
    /// plain cell text.
    fn plain(frame: &str) -> String {
        let mut out = String::new();
        let mut chars = frame.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                continue;
            }
            out.push(c);
        }
        out
    }

    #[test]
    fn parser_decodes_chars_controls_and_arrows() {
        let mut p = KeyParser::new();
        let keys = p.feed(b"hi\r\x7f\x03\x04\x15");
        assert_eq!(
            keys,
            vec![
                Key::Char('h'),
                Key::Char('i'),
                Key::Enter,
                Key::Backspace,
                Key::CtrlC,
                Key::CtrlD,
                Key::CtrlU
            ]
        );
        // Arrow keys and mixed bytes in one chunk.
        let keys = p.feed(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[5~\x1b[6~\x1b[3~");
        assert_eq!(
            keys,
            vec![
                Key::Up,
                Key::Down,
                Key::Right,
                Key::Left,
                Key::Home,
                Key::End,
                Key::PageUp,
                Key::PageDown,
                Key::Delete
            ]
        );
        // UTF-8 char split across reads.
        let mut p = KeyParser::new();
        let euro = "€".as_bytes();
        assert!(p.feed(&euro[..2]).is_empty());
        assert_eq!(p.feed(&euro[2..]), vec![Key::Char('€')]);
        // Lone ESC (possibly the first byte of a split sequence) decodes as Esc.
        let mut p = KeyParser::new();
        assert_eq!(p.feed(b"\x1b"), vec![Key::Esc]);
    }

    #[test]
    fn typing_enter_sends_and_history_recalls() {
        let mut s = make_state();
        for c in "hello".chars() {
            assert!(s.handle_key(Key::Char(c)).is_empty());
        }
        assert_eq!(s.handle_key(Key::Enter), vec![TuiAction::Send("hello".into())]);
        for c in "world".chars() {
            s.handle_key(Key::Char(c));
        }
        assert_eq!(s.handle_key(Key::Enter), vec![TuiAction::Send("world".into())]);
        // Enter on an empty input does nothing.
        assert!(s.handle_key(Key::Enter).is_empty());
        // Up recalls the previous line, Up again the one before, Down goes forward.
        s.handle_key(Key::Up);
        assert_eq!(s.input, "world");
        s.handle_key(Key::Up);
        assert_eq!(s.input, "hello");
        s.handle_key(Key::Down);
        assert_eq!(s.input, "world");
        s.handle_key(Key::Down);
        assert_eq!(s.input, "");
        // Editing: backspace, left/right, Ctrl-U.
        for c in "abc".chars() {
            s.handle_key(Key::Char(c));
        }
        s.handle_key(Key::Backspace);
        assert_eq!(s.input, "ab");
        s.handle_key(Key::Left);
        s.handle_key(Key::Char('X'));
        assert_eq!(s.input, "aXb");
        s.handle_key(Key::CtrlU);
        assert_eq!(s.input, "");
    }

    #[test]
    fn ctrl_c_cancels_while_running_and_double_press_quits_when_idle() {
        let mut s = make_state();
        // Starting a plain-text run arms the spinner.
        for c in "do it".chars() {
            s.handle_key(Key::Char(c));
        }
        s.handle_key(Key::Enter);
        assert!(s.is_running());
        // Ctrl-C while running sends /cancel.
        assert_eq!(s.handle_key(Key::CtrlC), vec![TuiAction::Send("/cancel".into())]);
        // A [done] line ends the run.
        s.push_event(TuiEvent::Output("[done] status=complete\n".into()));
        assert!(!s.is_running());
        // Idle: first Ctrl-C arms, second quits.
        assert!(s.handle_key(Key::CtrlC).is_empty());
        assert_eq!(s.handle_key(Key::CtrlC), vec![TuiAction::Send("/quit".into())]);
        // Ctrl-D on empty input also quits.
        assert_eq!(s.handle_key(Key::CtrlD), vec![TuiAction::Send("/quit".into())]);
    }

    #[test]
    fn approval_modal_answers_with_keys() {
        let mut s = make_state();
        s.push_event(TuiEvent::Approval(prompt(true)));
        assert!(s.modal().is_some());
        assert!(s.frame().contains("APPROVAL REQUIRED"));
        // 'a' is accepted when can_always is true.
        assert_eq!(s.handle_key(Key::Char('a')), vec![TuiAction::Send("a".into())]);
        assert!(s.modal().is_none());

        // When 'always' is not offered, 'a' is ignored and the modal stays up.
        s.push_event(TuiEvent::Approval(prompt(false)));
        assert!(s.handle_key(Key::Char('a')).is_empty());
        assert!(s.modal().is_some());
        assert_eq!(s.handle_key(Key::Char('y')), vec![TuiAction::Send("y".into())]);
        assert!(s.modal().is_none());

        // Esc denies; Ctrl-C cancels the run.
        s.push_event(TuiEvent::Approval(prompt(false)));
        assert_eq!(s.handle_key(Key::Esc), vec![TuiAction::Send("n".into())]);
        s.push_event(TuiEvent::Approval(prompt(false)));
        assert_eq!(s.handle_key(Key::CtrlC), vec![TuiAction::Send("/cancel".into())]);
    }

    #[test]
    fn transcript_renders_header_input_and_stream_wraps() {
        let mut s = make_state();
        s.resize(40, 12);
        // Streamed deltas for the same role join into one block.
        s.push_event(TuiEvent::Delta {
            role: Role::Coder,
            text: "hello ".into(),
        });
        s.push_event(TuiEvent::Delta {
            role: Role::Coder,
            text: "world".into(),
        });
        s.push_event(TuiEvent::Output(
            "[tool] coder: bash {\"command\":\"ls\"}\n  ok bash: a.txt\n".into(),
        ));
        for c in "abc".chars() {
            s.handle_key(Key::Char(c));
        }
        let frame = s.frame();
        let flat = plain(&frame);
        assert!(flat.contains("harness 0.1.1"), "{frame}");
        assert!(flat.contains("session 1"), "{frame}");
        assert!(flat.contains("coder › hello world"), "{frame}");
        assert!(flat.contains("[tool] coder: bash"), "{frame}");
        assert!(flat.contains("› abc"), "{frame}");
        // Long output wraps and stays within the width on each row.
        let mut s = make_state();
        s.resize(30, 10);
        let long = format!("{} tailmarker", "x".repeat(70));
        s.push_event(TuiEvent::Output(format!("{long}\n")));
        let frame = s.frame();
        assert!(plain(&frame).contains("tailmarker"), "{frame}");
        let rows: Vec<&str> = frame.split("\x1b[").collect();
        assert!(rows.len() > 3);
        // Every visible row must fit the 30-column terminal.
        for seg in frame.split("\x1b[").skip(1) {
            // Drop the leading CSI final byte (e.g. "5;1H", "0m", "K").
            let mut rest = seg;
            if let Some(idx) = rest
                .char_indices()
                .find(|(_, c)| !(c.is_ascii_digit() || *c == ';'))
                .map(|(i, _)| i)
            {
                rest = &rest[idx + 1..];
            }
            let visible = plain(rest);
            let len = visible.trim_end_matches('\n').chars().count();
            assert!(len <= 31, "row too wide ({len}): {visible:?}");
        }
    }

    #[test]
    fn scrolling_clamps_and_shows_indicator() {
        let mut s = make_state();
        s.resize(60, 8);
        for i in 0..30 {
            s.push_event(TuiEvent::Output(format!("line {i}\n")));
        }
        let frame = s.frame();
        assert!(frame.contains("line 29"), "tail should be visible: {frame}");
        assert!(!frame.contains("line 0"), "{frame}");
        s.handle_key(Key::PageUp);
        let frame = s.frame();
        assert!(frame.contains("scrolled up"), "{frame}");
        assert!(!frame.contains("line 29"), "{frame}");
        s.handle_key(Key::Esc);
        let frame = s.frame();
        assert!(frame.contains("line 29"), "{frame}");
    }

    #[test]
    fn output_split_across_writes_joins_lines() {
        let mut s = make_state();
        s.push_event(TuiEvent::Output("[de".into()));
        s.push_event(TuiEvent::Output("legate #1] task 't'\n".into()));
        let frame = s.frame();
        assert!(frame.contains("[delegate #1] task 't'"), "{frame}");
    }
}
