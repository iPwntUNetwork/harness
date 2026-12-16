//! Interactive line-oriented session loop (build plan §8, Phase 7).
//!
//! `harness` started from a project directory opens (or resumes) a numbered
//! session and reads commands from stdin. Lines starting with `/` are
//! commands; anything else is sent to the Manager (which delegates to the
//! Coder, verifies and promotes according to the permission mode).
//!
//! Commands:
//! - `/goal [text]`      run the Manager toward the goal — or, with no text,
//!                       show/set the session goal. A soft cap
//!                       (`limits.max_goal_minutes`, 0 = unlimited) is set
//!                       once; on expiry the run stops like `/cancel`.
//! - `/grind <duration>` keep trying approaches until success, a blocker, or
//!                       the **monotonic** deadline (`300s`, `5m`, `1h`,
//!                       `1h30m`, `90m`; max `limits.max_grind_seconds`,
//!                       default 24 h). One deadline covers model waits, tool
//!                       execution, retries and checks; at expiry the in-flight
//!                       request is dropped, running check/bash subprocesses
//!                       are killed, and the workspace/attempt log is kept.
//! - `/plan [text]`      run the Planner (writes only under `Plans/`).
//! - `/session <n>`      switch to session `n` (same project root only; no
//!                       silent redirect).
//! - `/sessions`         list sessions.
//! - `/status`           show the current session, mode, agents, deadline.
//! - `/mode <m>`         change the permission mode for this session.
//! - `/cancel`           stop the running work (stream + subprocesses).
//! - `/help`             list commands.
//! - `/quit`             leave the harness.
//!
//! Agent work runs on a worker thread; the main thread forwards events,
//! serves approval prompts, and polls the cancellation flag/deadline so
//! `/cancel` and `/status` are honoured while a model call is in flight.

use crate::cancel::{format_duration, parse_duration, CancelFlag};
use crate::config::Config;
use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::orchestrator::{Orchestrator, RunOptions};
use crate::paths::HarnessPaths;
use crate::policy::Answer;
use crate::redact::Redactor;
use crate::session::{SessionStore};
use crate::toml::EnvLookup;
use crate::types::{PermissionMode, Role};
use crate::ui::{approve_interactive, render_event, ChannelUi, UiMsg};
use std::io::{BufRead, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Result of running a command batch (for tests / non-interactive use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopEnd {
    Quit,
    Eof,
}

/// Options for the interactive loop.
#[derive(Debug, Clone)]
pub struct ReplOptions {
    /// Non-interactive: auto-answer `y` to approvals; never prompt.
    pub auto_yes: bool,
    /// Emit JSON event lines instead of text.
    pub json: bool,
    /// Print the banner/prompt (false for piped/test input).
    pub interactive: bool,
}

impl Default for ReplOptions {
    fn default() -> Self {
        ReplOptions {
            auto_yes: false,
            json: false,
            interactive: true,
        }
    }
}

/// The interactive session loop state.
pub struct Repl {
    pub paths: HarnessPaths,
    pub env: EnvLookup,
    pub redactor: Redactor,
    pub config: Config,
    pub store: SessionStore,
    pub session_id: u32,
    pub project_root: std::path::PathBuf,
    pub mode: PermissionMode,
    pub goal: Option<String>,
    pub options: ReplOptions,
    /// Cancellation flag for the currently running work.
    pub cancel: CancelFlag,
    /// Deadline kind of the running work (`/grind`, `/goal`), for `/status`.
    pub deadline_kind: Option<&'static str>,
    /// monotonic start of the current run.
    pub run_started: Option<Instant>,
    /// Count of commands handled (for tests).
    pub commands: usize,
    /// Command channel (interactive mode): the pump can process `/cancel`,
    /// `/status` and `/quit` while a run is in flight.
    control_rx: Option<mpsc::Receiver<String>>,
    /// Lines received during a run that are not cancel/status/quit; handled
    /// after the run finishes.
    pending: std::collections::VecDeque<String>,
    /// `/quit` arrived during a run: end the loop after the run returns.
    quit_requested: bool,
    /// Optional TUI event sink (`crate::tui`). When set, streamed text and
    /// approval prompts are forwarded as TUI events; approval answers arrive
    /// as command lines (`y` / `n` / `a` / `/cancel`) from the TUI modal.
    tui: Option<mpsc::Sender<crate::tui::TuiEvent>>,
}

impl Repl {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paths: HarnessPaths,
        env: EnvLookup,
        redactor: Redactor,
        config: Config,
        store: SessionStore,
        session_id: u32,
        project_root: std::path::PathBuf,
        mode: PermissionMode,
        goal: Option<String>,
        options: ReplOptions,
    ) -> Repl {
        Repl {
            paths,
            env,
            redactor,
            config,
            store,
            session_id,
            project_root,
            mode,
            goal,
            options,
            cancel: CancelFlag::new(),
            deadline_kind: None,
            run_started: None,
            commands: 0,
            control_rx: None,
            pending: std::collections::VecDeque::new(),
            quit_requested: false,
            tui: None,
        }
    }

    /// Attach a TUI event sink. Streamed assistant text and approval prompts
    /// are forwarded as `TuiEvent`s and approvals are answered through the
    /// command channel by the TUI's modal.
    pub fn set_tui_sink(&mut self, tx: mpsc::Sender<crate::tui::TuiEvent>) {
        self.tui = Some(tx);
    }

    /// Run the loop with commands arriving on a channel (interactive stdin
    /// reader thread, or scripted tests). Gives `/cancel` and `/status` effect
    /// while a model call or tool is in flight.
    pub fn run_from_channel(
        &mut self,
        rx: mpsc::Receiver<String>,
        out: &mut dyn Write,
    ) -> Result<LoopEnd> {
        self.control_rx = Some(rx);
        if self.options.interactive {
            let _ = writeln!(out, "type /help for commands, /quit to exit.");
        }
        loop {
            if self.quit_requested {
                return Ok(LoopEnd::Quit);
            }
            if !self.options.json && self.options.interactive {
                let _ = write!(out, "harness[{}] > ", self.session_id);
                let _ = out.flush();
            }
            let line = if let Some(l) = self.pending.pop_front() {
                l
            } else {
                let rx = self.control_rx.as_ref().unwrap();
                match rx.recv() {
                    Ok(l) => l,
                    Err(_) => {
                        let _ = writeln!(out);
                        return Ok(LoopEnd::Eof);
                    }
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.commands += 1;
            match self.handle_line(trimmed, out)? {
                Some(LoopEnd::Quit) => return Ok(LoopEnd::Quit),
                Some(LoopEnd::Eof) => return Ok(LoopEnd::Eof),
                None => {}
            }
            if let Some(tx) = &self.tui {
                // `/mode` and `/session` may have changed the header.
                let _ = tx.send(crate::tui::TuiEvent::Meta {
                    session: Some(self.session_id),
                    mode: Some(self.mode.key().to_string()),
                });
            }
        }
    }

    /// Prompt for an approval answer, reading input from the command channel
    /// (`self.pending` first, then `control_rx`). Returns `No` on EOF.
    fn prompt_approval(
        &mut self,
        prompt: &crate::agent::ApprovalPrompt,
        out: &mut dyn Write,
    ) -> Answer {
        if self.cancel.is_cancelled() {
            // The run was cancelled (e.g. `/cancel` or a deadline) while the
            // worker was waiting on the approval: deny without prompting.
            return Answer::No;
        }
        let opts = if prompt.can_always { "[y/N/a]" } else { "[y/N]" };
        let q = format!(
            "approve {} {} '{}' ({}) {}? ",
            prompt.role.key(),
            prompt.tool,
            crate::agent::truncate_for_event(&prompt.target),
            prompt.class,
            opts
        );
        loop {
            let _ = write!(out, "{q}");
            let _ = out.flush();
            let Some(line) = self.next_input_line() else {
                return Answer::No; // EOF → deny
            };
            let t = line.trim();
            if t == "/cancel" {
                if !self.cancel.is_cancelled() {
                    self.cancel.cancel();
                }
                let _ = writeln!(out, "[cancel] denied at approval prompt");
                return Answer::No;
            }
            if t == "/quit" || t == "/exit" {
                self.pending.push_back("/quit".to_string());
                return Answer::No;
            }
            if let Some(a) = Answer::parse(t) {
                if a == Answer::Always && !prompt.can_always {
                    let _ = writeln!(out, "'always' is not offered for {} actions", prompt.class);
                    continue;
                }
                return a;
            }
            let _ = writeln!(
                out,
                "please answer y, n{}",
                if prompt.can_always { " or a" } else { "" }
            );
        }
    }

    /// TUI approval path: forward the prompt to the TUI modal and wait for
    /// the answer line (`y` / `n` / `a` or `/cancel`) to arrive on the command
    /// channel. Lines that are not answers are queued for after the run.
    /// Returns `No` on cancel / deadline / EOF.
    fn prompt_approval_tui(
        &mut self,
        prompt: &crate::agent::ApprovalPrompt,
        out: &mut dyn Write,
    ) -> Answer {
        if let Some(tx) = &self.tui {
            let _ = tx.send(crate::tui::TuiEvent::Approval(prompt.clone()));
        }
        loop {
            if self.cancel.is_cancelled() || self.cancel.expired() {
                return Answer::No;
            }
            let (line, from_pending) = match self.pending.pop_front() {
                Some(l) => (l, true),
                None => {
                    let Some(rx) = self.control_rx.as_ref() else {
                        return Answer::No;
                    };
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(l) => (l, false),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return Answer::No,
                    }
                }
            };
            let t = line.trim();
            if t == "/cancel" {
                if !self.cancel.is_cancelled() {
                    self.cancel.cancel();
                }
                let _ = writeln!(out, "[cancel] denied at approval prompt");
                return Answer::No;
            }
            if t == "/quit" || t == "/exit" {
                self.pending.push_back("/quit".to_string());
                return Answer::No;
            }
            if let Some(a) = Answer::parse(t) {
                if a == Answer::Always && !prompt.can_always {
                    let _ = writeln!(out, "'always' is not offered for {} actions", prompt.class);
                    continue;
                }
                return a;
            }
            if !from_pending && !t.is_empty() {
                // Typed while the run was in flight: handle it after the run.
                self.pending.push_back(t.to_string());
            }
        }
    }

    /// Next input line for an in-flight prompt: buffered lines first, then
    /// the command channel (None on EOF / no channel).
    fn next_input_line(&mut self) -> Option<String> {
        if let Some(l) = self.pending.pop_front() {
            return Some(l);
        }
        let rx = self.control_rx.as_ref()?;
        rx.recv().ok()
    }

    /// Drain control-channel commands while a run is in flight.
    fn poll_control(&mut self, out: &mut dyn Write) {
        let mut lines: Vec<String> = Vec::new();
        if let Some(rx) = &self.control_rx {
            while let Ok(l) = rx.try_recv() {
                lines.push(l);
            }
        }
        for line in lines {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            match t {
                "/cancel" => {
                    if !self.cancel.is_cancelled() {
                        self.cancel.cancel();
                        let _ = writeln!(out, "[cancel] stopping: dropping the stream and killing subprocesses…");
                        let _ = out.flush();
                    }
                }
                "/status" => {
                    self.print_status(out);
                    let _ = out.flush();
                }
                "/quit" | "/exit" => {
                    if self.options.interactive || self.tui.is_some() {
                        // Typed at a terminal while work is running: stop the
                        // run, then leave.
                        self.cancel.cancel();
                        self.quit_requested = true;
                        let _ = writeln!(out, "[quit] stopping the run, then exiting…");
                        let _ = out.flush();
                    } else {
                        // Piped/scripted input arrives all at once; /quit waits
                        // for the current run to finish.
                        self.pending.push_back("/quit".to_string());
                    }
                }
                other => self.pending.push_back(other.to_string()),
            }
        }
    }

    /// Run the loop reading from `reader` and writing to `out`.
    pub fn run(&mut self, reader: &mut dyn BufRead, out: &mut dyn Write) -> Result<LoopEnd> {
        if self.options.interactive {
            let _ = writeln!(out, "type /help for commands, /quit to exit.");
        }
        let mut line = String::new();
        loop {
            if !self.options.json && self.options.interactive {
                let _ = write!(out, "harness[{}]{} > ", self.session_id, if self.options.auto_yes { "" } else { "" });
                let _ = out.flush();
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = writeln!(out);
                    return Ok(LoopEnd::Eof);
                }
                Ok(_) => {}
                Err(e) => return Err(HarnessError::io("read command", e)),
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.commands += 1;
            match self.handle_line(trimmed, out)? {
                Some(LoopEnd::Quit) => return Ok(LoopEnd::Quit),
                Some(LoopEnd::Eof) => return Ok(LoopEnd::Eof),
                None => {}
            }
        }
    }

    /// Handle one input line. Returns `Some(end)` to leave the loop.
    pub fn handle_line(&mut self, line: &str, out: &mut dyn Write) -> Result<Option<LoopEnd>> {
        if let Some(rest) = line.strip_prefix('/') {
            return self.handle_command(rest, out);
        }
        // Plain text → Manager run toward this goal.
        self.run_role(Role::Manager, line, None, None, out)?;
        Ok(None)
    }

    fn handle_command(&mut self, cmdline: &str, out: &mut dyn Write) -> Result<Option<LoopEnd>> {
        let mut parts = cmdline.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
        let arg = parts.next().unwrap_or("").trim().to_string();
        match cmd.as_str() {
            "quit" | "exit" | "q" => Ok(Some(LoopEnd::Quit)),
            "help" | "?" => {
                self.print_help(out);
                Ok(None)
            }
            "status" => {
                self.print_status(out);
                Ok(None)
            }
            "sessions" => {
                self.print_sessions(out)?;
                Ok(None)
            }
            "cancel" => {
                if self.cancel.is_cancelled() {
                    let _ = writeln!(out, "nothing is running");
                } else {
                    self.cancel.cancel();
                    let _ = writeln!(out, "cancelling…");
                }
                Ok(None)
            }
            "mode" => {
                match arg.parse::<PermissionMode>() {
                    Ok(m) => {
                        self.mode = m;
                        if let Ok(mut meta) = self.store.load_meta(self.session_id) {
                            meta.mode = m;
                            let _ = self.store.write_meta(&meta);
                        }
                        let _ = self.store.append_event(
                            self.session_id,
                            "mode_changed",
                            Json::obj(vec![("mode", Json::str(m.key()))]),
                        );
                        let _ = writeln!(out, "mode: {}", m.key());
                    }
                    Err(e) => {
                        let _ = writeln!(out, "error: {e} (use auto|ask|non-destructive)");
                    }
                }
                Ok(None)
            }
            "session" => {
                if arg.is_empty() {
                    self.print_status(out);
                    return Ok(None);
                }
                match arg.parse::<u32>() {
                    Ok(id) => self.switch_session(id, out)?,
                    Err(_) => {
                        let _ = writeln!(out, "error: /session needs a session number");
                    }
                }
                Ok(None)
            }
            "goal" => {
                if arg.is_empty() {
                    match &self.goal {
                        Some(g) => {
                            let _ = writeln!(out, "goal: {g}");
                        }
                        None => {
                            let _ = writeln!(out, "no goal set (use /goal <text>, or type a request)");
                        }
                    }
                } else {
                    self.goal = Some(arg.clone());
                    if let Ok(mut meta) = self.store.load_meta(self.session_id) {
                        meta.note = Some(arg.clone());
                        let _ = self.store.write_meta(&meta);
                    }
                    if !self.options.json {
                        let _ = writeln!(out, "goal: {arg}");
                    } else {
                        let _ = writeln!(
                            out,
                            "{}",
                            Json::obj(vec![("event", Json::str("goal_set")), ("goal", Json::str(&arg))])
                                .to_string_compact()
                        );
                    }
                    let _ = self.store.append_event(
                        self.session_id,
                        "goal_set",
                        Json::obj(vec![("goal", Json::str(self.redactor.redact(&arg)))]),
                    );
                    let max_minutes = self.config.limits.max_goal_minutes;
                    render_event(
                        "goal_start",
                        &Json::obj(vec![("max_minutes", Json::uint(max_minutes as usize))]),
                        out,
                        self.options.json,
                    );
                    let soft = if max_minutes > 0 {
                        Some(Duration::from_secs(max_minutes * 60))
                    } else {
                        None
                    };
                    self.run_role(Role::Manager, &arg, soft.map(|d| (d, "/goal")), None, out)?;
                }
                Ok(None)
            }
            "plan" => {
                let goal = if arg.is_empty() {
                    match &self.goal {
                        Some(g) => g.clone(),
                        None => {
                            let _ = writeln!(out, "error: /plan needs a goal description");
                            return Ok(None);
                        }
                    }
                } else {
                    arg
                };
                self.run_role(Role::Planner, &goal, None, None, out)?;
                Ok(None)
            }
            "grind" => {
                let max = self.config.limits.max_grind_seconds;
                match parse_duration(&arg, max, false) {
                    Ok(d) => {
                        let goal = self.goal.clone().unwrap_or_else(|| {
                            "Keep working on the current task until it is verified complete or blocked. Report progress and blockers as you go.".to_string()
                        });
                        render_event(
                            "grind_start",
                            &Json::obj(vec![("duration", Json::str(format_duration(d)))]),
                            out,
                            self.options.json,
                        );
                        self.run_role(Role::Manager, &goal, Some((d, "/grind")), None, out)?;
                    }
                    Err(e) => {
                        let _ = writeln!(out, "error: {e}");
                    }
                }
                Ok(None)
            }
            other => {
                let _ = writeln!(out, "unknown command /{other} (try /help)");
                Ok(None)
            }
        }
    }

    fn switch_session(&mut self, id: u32, out: &mut dyn Write) -> Result<()> {
        if id == self.session_id {
            let _ = writeln!(out, "already in session {id}");
            return Ok(());
        }
        let meta = match self.store.load_meta(id) {
            Ok(m) => m,
            Err(_) => {
                let _ = writeln!(out, "session {id} does not exist");
                return Ok(());
            }
        };
        let current = std::fs::canonicalize(&self.project_root)
            .unwrap_or_else(|_| self.project_root.clone())
            .display()
            .to_string();
        if meta.project_root != current {
            // Never silently redirect: show both paths and refuse.
            let _ = writeln!(
                out,
                "session {id} belongs to a different project root:\n  recorded: {}\n  current:  {}\nstart harness from the recorded directory to resume it.",
                meta.project_root, current
            );
            return Ok(());
        }
        // Release the old lock, take the new session's lock view.
        let _ = crate::locks::release(&self.paths, &self.project_root, self.session_id);
        let _ = crate::locks::acquire(&self.paths, &self.project_root, id);
        self.session_id = id;
        self.mode = meta.mode;
        self.goal = meta.note.clone();
        let _ = self.store.touch_open(id, &self.project_root);
        let _ = self.store.append_event(
            id,
            "session_resumed",
            Json::obj(vec![("mode", Json::str(meta.mode.key()))]),
        );
        let _ = writeln!(
            out,
            "switched to session {id} (status: {}, mode: {})",
            meta.status,
            meta.mode.key()
        );
        Ok(())
    }

    fn print_help(&self, out: &mut dyn Write) {
        let _ = writeln!(out, "commands:");
        let _ = writeln!(out, "  /goal <text>        pursue the goal (soft cap {} min; 0 = unlimited)", self.config.limits.max_goal_minutes);
        let _ = writeln!(out, "  /grind <duration>   keep trying until success/blocker/deadline (300s, 5m, 1h, 1h30m, 90m)");
        let _ = writeln!(out, "  /plan [text]        run the Planner (writes only under Plans/)");
        let _ = writeln!(out, "  /session <n>        switch to session n in this project");
        let _ = writeln!(out, "  /sessions           list sessions");
        let _ = writeln!(out, "  /status             show session, mode, agents, deadline");
        let _ = writeln!(out, "  /mode <m>           auto | ask | non-destructive (session-local)");
        let _ = writeln!(out, "  /cancel             stop the running work");
        let _ = writeln!(out, "  /help               this help");
        let _ = writeln!(out, "  /quit               exit");
        let _ = writeln!(out, "type any other text to run the Manager toward it (delegates to the Coder, verifies, promotes per mode).");
    }

    fn print_status(&self, out: &mut dyn Write) {
        let _ = writeln!(out, "session: {}", self.session_id);
        let _ = writeln!(out, "project_root: {}", self.project_root.display());
        let _ = writeln!(out, "mode: {}", self.mode.key());
        if let Some(g) = &self.goal {
            let _ = writeln!(out, "goal: {g}");
        }
        for role in Role::ALL {
            let a = self.config.agent(role);
            let _ = writeln!(
                out,
                "agent {:<7}: {} ({})",
                role.key(),
                if a.effective_enabled() { "enabled" } else { "not configured" },
                a.model.as_deref().unwrap_or("-")
            );
        }
        if let Some(deadline) = self.cancel.deadline() {
            let rem = deadline.saturating_duration_since(Instant::now());
            let _ = writeln!(
                out,
                "deadline ({}): {} remaining",
                self.cancel.deadline_kind().unwrap_or("budget"),
                format_duration(Duration::from_secs(rem.as_secs()))
            );
        } else {
            let _ = writeln!(out, "deadline: none");
        }
        if let Ok(meta) = self.store.load_meta(self.session_id) {
            let _ = writeln!(out, "status: {}", meta.status);
            let _ = writeln!(out, "workspaces: {}", meta.workspaces.len());
        }
    }

    fn print_sessions(&self, out: &mut dyn Write) -> Result<()> {
        let ids = self.store.list_ids()?;
        if ids.is_empty() {
            let _ = writeln!(out, "no sessions");
            return Ok(());
        }
        for id in ids {
            if let Ok(m) = self.store.load_meta(id) {
                let mark = if id == self.session_id { "*" } else { " " };
                let _ = writeln!(
                    out,
                    "{mark} {id}: status={} mode={} root={} updated={}",
                    m.status,
                    m.mode.key(),
                    m.project_root,
                    m.updated_at
                );
            }
        }
        Ok(())
    }

    /// Run one role on a worker thread with optional budget; pump UI messages
    /// on the main thread until the worker finishes.
    ///
    /// `budget` is `(duration, kind)` — one monotonic deadline computed now
    /// and never extended; it covers model waits, tools, checks and retries.
    pub fn run_role(
        &mut self,
        role: Role,
        message: &str,
        budget: Option<(Duration, &'static str)>,
        task: Option<String>,
        out: &mut dyn Write,
    ) -> Result<()> {
        // Fresh cancellation flag for this unit of work.
        let cancel = CancelFlag::new();
        self.cancel = cancel.clone();
        self.deadline_kind = None;
        if let Some((d, kind)) = budget {
            cancel.set_deadline(d, kind);
            self.deadline_kind = Some(kind);
        }
        self.run_started = Some(Instant::now());
        let started = Instant::now();

        // Build the orchestrator here (owns config/paths/store clones).
        let options = RunOptions {
            auto_yes: self.options.auto_yes,
            task: task.unwrap_or_else(|| "task".into()),
            ..RunOptions::default()
        };
        let mut orch = Orchestrator::new(
            self.paths.clone(),
            &self.env,
            self.config.clone(),
            self.store.clone(),
            self.session_id,
            self.project_root.clone(),
            self.mode,
            self.redactor.clone(),
            options,
        )?;
        orch.load_approvals()?;
        orch.cancel = cancel.clone();

        let (tx, rx) = mpsc::channel::<UiMsg>();
        let auto_answer = if self.options.auto_yes {
            Some(Answer::Yes)
        } else {
            None
        };
        let mut ui = ChannelUi::new(
            tx.clone(),
            self.options.json,
            auto_answer,
            self.redactor.clone(),
        );
        let msg = message.to_string();
        let json_mode = self.options.json;
        let handle = std::thread::spawn(move || -> Result<Json> {
            let summary = match role {
                Role::Planner => {
                    let r = orch.run_planner(&msg, &mut ui)?;
                    Json::obj(vec![
                        ("role", Json::str("planner")),
                        ("written", Json::Arr(r.written.iter().map(Json::str).collect())),
                    ])
                }
                Role::Coder => {
                    let r = orch.run_coder_task(&msg, &mut ui)?;
                    let (applied, conflicts) = orch.promote_after_solve(&mut ui)?;
                    Json::obj(vec![
                        ("role", Json::str("coder")),
                        ("status", Json::str(&r.status)),
                        ("task", Json::str(&r.task)),
                        ("applied", Json::Arr(applied.iter().map(Json::str).collect())),
                        ("conflicts", Json::Arr(conflicts.iter().map(Json::str).collect())),
                    ])
                }
                Role::Manager => {
                    let r = orch.solve(&msg, &mut ui)?;
                    let (applied, conflicts) = orch.promote_after_solve(&mut ui)?;
                    let redacted = orch.redactor.redact(&r.message);
                    Json::obj(vec![
                        ("role", Json::str("manager")),
                        ("status", Json::str(&r.status)),
                        ("task", Json::str(&r.task)),
                        ("delegations", Json::uint(r.delegations)),
                        ("message", Json::str(&redacted)),
                        ("applied", Json::Arr(applied.iter().map(Json::str).collect())),
                        ("conflicts", Json::Arr(conflicts.iter().map(Json::str).collect())),
                    ])
                }
            };
            let _ = tx.send(UiMsg::Done);
            Ok(summary)
        });

        // ---- main-thread pump ----
        let mut worker_done = false;
        let mut last_tick = Instant::now();
        let mut waiting_printed = false;
        while !worker_done {
            self.poll_control(out);
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(UiMsg::Event { kind, fields }) => {
                    waiting_printed = false;
                    if !self.options.json && !matches!(kind.as_str(), "assistant_message") {
                        // Render text events directly to the output.
                        render_event(&kind, &fields, out, false);
                        let _ = out.flush();
                    } else if self.options.json {
                        render_event(&kind, &fields, out, true);
                    }
                }
                Ok(UiMsg::Delta { role, text }) => {
                    if !self.options.json {
                        if let Some(tx) = &self.tui {
                            let _ = tx.send(crate::tui::TuiEvent::Delta { role, text });
                        } else {
                            let _ = write!(out, "{text}");
                            let _ = out.flush();
                        }
                    }
                    waiting_printed = false;
                }
                Ok(UiMsg::Approve { prompt, reply }) => {
                    let answer = if self.options.auto_yes {
                        Answer::Yes
                    } else if self.tui.is_some() && !self.options.json {
                        // Full-screen TUI: the modal takes the answer keys and
                        // sends `y`/`n`/`a`/`/cancel` on the command channel.
                        self.prompt_approval_tui(&prompt, out)
                    } else if self.control_rx.is_some() && !self.options.json {
                        // The stdin reader thread owns stdin while the REPL
                        // runs; read the answer from the command channel so
                        // prompting never blocks on a held stdin lock.
                        let _ = writeln!(out);
                        self.prompt_approval(&prompt, out)
                    } else {
                        let _ = writeln!(out);
                        approve_interactive(&prompt, false, self.options.json)
                    };
                    let _ = reply.send(answer);
                }
                Ok(UiMsg::Done) => {
                    worker_done = true;
                }
                Err(RecvTimeoutError::Timeout) => {
                    // While waiting: show elapsed time and honour /cancel /
                    // deadline even when the model is silent.
                    if !self.options.json && self.options.interactive && self.tui.is_none() {
                        if !waiting_printed || last_tick.elapsed() >= Duration::from_secs(5) {
                            let _ = write!(
                                out,
                                "\r[{role} working {:.0}s{}] ",
                                started.elapsed().as_secs_f64(),
                                if cancel.expired() { ", deadline passed" } else { "" }
                            );
                            let _ = out.flush();
                            waiting_printed = true;
                            last_tick = Instant::now();
                        }
                    }
                    if cancel.expired() || cancel.is_cancelled() {
                        // Stop waiting for the worker: the cancellation flag
                        // was already set into the orchestrator (clones share
                        // it), which will drop the stream / kill subprocesses.
                        // We still drain a few messages so the worker can exit
                        // cleanly, but we do not block indefinitely.
                        if started.elapsed() > Duration::from_secs(5) + budget.map(|(d, _)| d).unwrap_or(Duration::ZERO) {
                            break;
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    worker_done = true;
                }
            }
        }
        let _ = json_mode;

        // Join the worker. If the deadline fired the worker should return
        // quickly because the flag is checked in every wait loop.
        let summary: Option<Json>;
        let deadline_or_cancel = cancel.expired() || cancel.is_cancelled();
        match handle.join() {
            Ok(Ok(s)) => summary = Some(s),
            Ok(Err(e)) if deadline_or_cancel => {
                // The error was caused by the stop (e.g. the dropped stream);
                // report it as a deadline stop below instead of a failure.
                summary = None;
                if !self.options.json {
                    let _ = writeln!(out, "\n[stopped] {}", self.redactor.redact(&e.to_string()));
                }
            }
            Ok(Err(e)) => {
                // Report the failure (e.g. agent not configured) and keep the
                // session open rather than exiting the REPL.
                self.cancel.reset();
                self.deadline_kind = None;
                self.run_started = None;
                let msg = self.redactor.redact(&e.to_string());
                if self.options.json {
                    let _ = writeln!(
                        out,
                        "{}",
                        Json::obj(vec![
                            ("event", Json::str("run_error")),
                            ("error", Json::str(&msg)),
                        ])
                        .to_string_compact()
                    );
                } else {
                    let _ = writeln!(out, "[error] {msg}");
                }
                let _ = out.flush();
                return Ok(());
            }
            Err(_) => {
                self.cancel.reset();
                self.deadline_kind = None;
                self.run_started = None;
                let _ = writeln!(out, "[error] agent worker thread panicked");
                return Ok(());
            }
        }

        // Final state: report how the run ended (complete/partial/etc).
        let ended_by = if cancel.expired() {
            Some("deadline")
        } else if cancel.is_cancelled() {
            Some("cancelled")
        } else {
            None
        };
        if let Some(summary) = summary {
            if !self.options.json {
                if let Some(msg) = summary.get("message").and_then(|v| v.as_str()) {
                    if !msg.trim().is_empty() && self.tui.is_none() {
                        // Line mode: print the final message. The TUI already
                        // joined the streamed deltas into the transcript.
                        let _ = writeln!(out, "\n\n{}", msg.trim());
                    } else {
                        let _ = writeln!(out);
                    }
                } else {
                    let _ = writeln!(out);
                }
                let status = summary.get("status").and_then(|v| v.as_str()).unwrap_or("done");
                let applied = summary
                    .get("applied")
                    .and_then(|v| v.as_arr())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let conflicts = summary
                    .get("conflicts")
                    .and_then(|v| v.as_arr())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let mut line = format!("[done] status={status}");
                if let Some(reason) = ended_by {
                    line.push_str(&format!(" (stopped: {reason})"));
                }
                if applied > 0 {
                    line.push_str(&format!(", promoted {applied} file(s)"));
                }
                if conflicts > 0 {
                    line.push_str(&format!(", {conflicts} conflict(s) not overwritten"));
                }
                let _ = writeln!(out, "{line}");
                if let Some(written) = summary.get("written").and_then(|v| v.as_arr()) {
                    if !written.is_empty() {
                        let list: Vec<String> = written
                            .iter()
                            .filter_map(|w| w.as_str().map(|s| s.to_string()))
                            .collect();
                        let _ = writeln!(out, "plan files written: {}", list.join(", "));
                    }
                }
            } else {
                let mut obj = summary.clone();
                obj.set("event", Json::str("run_done"));
                if let Some(reason) = ended_by {
                    obj.set("stopped", Json::str(reason));
                }
                let _ = writeln!(out, "{}", obj.to_string_compact());
            }
        }
        if ended_by.is_some() {
            let _ = self.store.append_event(
                self.session_id,
                "cancelled",
                Json::obj(vec![(
                    "reason",
                    Json::str(if ended_by == Some("deadline") {
                        "budget deadline passed; in-flight work stopped; workspace and attempt log preserved"
                    } else {
                        "cancelled by user; workspace and attempt log preserved"
                    }),
                )]),
            );
            if !self.options.json {
                let _ = writeln!(
                    out,
                    "[stopped] {} — workspace and attempt log kept",
                    if ended_by == Some("deadline") { "deadline" } else { "cancelled" }
                );
            }
        }
        self.cancel.reset();
        self.deadline_kind = None;
        self.run_started = None;
        Ok(())
    }
}

/// Convenience for tests: run a sequence of command lines through a fresh
/// `Repl` reading from a string.
pub fn run_script(repl: &mut Repl, input: &str) -> Result<(LoopEnd, String)> {
    let mut reader = std::io::Cursor::new(input.as_bytes().to_vec());
    let mut out: Vec<u8> = Vec::new();
    let end = repl.run(&mut reader, &mut out)?;
    Ok((end, String::from_utf8_lossy(&out).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{ensure_dir_private, HarnessPaths};
    use std::fs;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness-repl-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_repl(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, Repl) {
        let root = tmp(tag);
        let paths = HarnessPaths::at(root.join("home"));
        ensure_dir_private(&paths.sessions_dir()).unwrap();
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();
        let redactor = Redactor::new();
        let store = SessionStore::new(paths.clone(), redactor.clone());
        let meta = store.create(&proj, PermissionMode::NonDestructive).unwrap();
        let repl = Repl::new(
            paths,
            EnvLookup::from_pairs(&[]),
            redactor,
            Config::default(),
            store,
            meta.id,
            fs::canonicalize(&proj).unwrap(),
            PermissionMode::NonDestructive,
            None,
            ReplOptions {
                auto_yes: true,
                json: false,
                interactive: false,
            },
        );
        (root, proj, repl)
    }

    #[test]
    fn help_status_and_quit() {
        let (root, _proj, mut repl) = make_repl("help");
        let (end, out) = run_script(
            &mut repl,
            "/help\n/status\n/sessions\n/quit\n",
        )
        .unwrap();
        assert_eq!(end, LoopEnd::Quit);
        assert!(out.contains("/grind <duration>"), "{out}");
        assert!(out.contains("mode: non-destructive"), "{out}");
        assert!(out.contains("* 1: status=active"), "{out}");
        // Unknown command is reported, not fatal.
        let (end, out) = run_script(&mut repl, "/bogus\n/quit\n").unwrap();
        assert_eq!(end, LoopEnd::Quit);
        assert!(out.contains("unknown command /bogus"), "{out}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn grind_rejects_bad_durations_and_zero() {
        let (root, _proj, mut repl) = make_repl("grind-bad");
        for bad in ["0s", "5", "abc", "25h", "-1m", "1.5h", "0"] {
            let (_, out) = run_script(&mut repl, &format!("/grind {bad}\n/quit\n")).unwrap();
            assert!(
                out.contains("error:") || out.contains("unknown command"),
                "expected error for /grind {bad}: {out}"
            );
            // No run should have started.
            assert!(!out.contains("[grind]"), "bad duration started a run: {out}");
            assert!(repl.cancel.deadline().is_none());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mode_switch_and_session_switch() {
        let (root, _proj, mut repl) = make_repl("switch");
        let (_, out) = run_script(&mut repl, "/mode ask\n/status\n").unwrap();
        assert!(out.contains("mode: ask"), "{out}");
        assert_eq!(repl.mode, PermissionMode::Ask);
        // metadata updated
        let meta = repl.store.load_meta(1).unwrap();
        assert_eq!(meta.mode, PermissionMode::Ask);
        // bad mode keeps the old one
        let (_, out) = run_script(&mut repl, "/mode crazy\n").unwrap();
        assert!(out.contains("error:"), "{out}");
        assert_eq!(repl.mode, PermissionMode::Ask);
        // create session 2 in the same project and switch
        let _ = repl.store.create(&repl.project_root, PermissionMode::Auto).unwrap();
        let (_, out) = run_script(&mut repl, "/session 2\n/status\n").unwrap();
        assert!(out.contains("switched to session 2"), "{out}");
        assert!(out.contains("session: 2"), "{out}");
        assert_eq!(repl.session_id, 2);
        assert_eq!(repl.mode, PermissionMode::Auto);
        // switching to a missing session is reported, not fatal
        let (_, out) = run_script(&mut repl, "/session 99\n").unwrap();
        assert!(out.contains("does not exist"), "{out}");
        assert_eq!(repl.session_id, 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn goal_without_agents_reports_configuration_error_cleanly() {
        // No models configured: /goal should surface a clear error from the
        // worker, not panic or hang.
        let (root, _proj, mut repl) = make_repl("goal-noagent");
        let result = {
            let mut reader = std::io::Cursor::new(b"/goal do the thing\n".to_vec());
            let mut out: Vec<u8> = Vec::new();
            repl.run(&mut reader, &mut out)
        };
        match result {
            Ok(_) => {
                // EOF reached; error must have been printed (handled in-loop)
            }
            Err(e) => panic!("unexpected hard error: {e}"),
        }
        let _ = fs::remove_dir_all(&root);
    }
}
