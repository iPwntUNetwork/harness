//! Terminal activity view and UI plumbing (build plan §8 "Activity view",
//! Phase 7).
//!
//! The activity view is a **line-based event stream** showing delegation
//! briefs, concise rationale (assistant text), tool/MCP calls, files/diffs,
//! verification results, retries and status. It never displays raw private
//! reasoning (`thinking`/`reasoning` fields are only counted as
//! `assistant_thinking` events).
//!
//! Two UI implementations share this module:
//! - [`LineUi`] — used by `harness run` (plain text or `--json` event lines).
//! - [`ChannelUi`] — runs an agent loop on a worker thread and forwards
//!   events/approval prompts to the interactive REPL on the main thread, so
//!   the user can type `/cancel` and `/status` while work is in flight.

use crate::agent::{ApprovalPrompt, Ui};
use crate::json::Json;
use crate::types::Role;
use std::io::Write;
use std::sync::mpsc::Sender;

/// Format one activity event as a human-readable line (or JSON object when
/// `json` is true).
pub fn render_event(kind: &str, fields: &Json, out: &mut dyn Write, json: bool) {
    if json {
        let mut obj = fields.clone();
        if !matches!(obj, Json::Obj(_)) {
            obj = Json::obj(vec![("value", obj)]);
        }
        obj.set("event", Json::str(kind));
        let _ = writeln!(out, "{}", obj.to_string_compact());
        let _ = out.flush();
        return;
    }
    let s = |key: &str| -> String {
        fields
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let n = |key: &str| -> i64 {
        fields
            .get(key)
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    };
    match kind {
        "assistant_thinking" => {
            let role = s("role");
            let _ = write!(out, "[{role} thinking…]");
            let _ = out.flush();
        }
        "tool_call" => {
            let role = s("role");
            let tool = s("tool");
            let args = s("args");
            let _ = writeln!(
                out,
                "[tool] {role}: {tool} {}",
                crate::agent::truncate_for_event(&args)
            );
        }
        "tool_requested" => {}
        "tool_result" => {
            let tool = s("tool");
            let ok = fields.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let denied = fields
                .get("denied")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let summary = s("summary");
            let status = if denied {
                "denied"
            } else if ok {
                "ok"
            } else {
                "failed"
            };
            let _ = writeln!(
                out,
                "  {status} {tool}: {}",
                crate::agent::truncate_for_event(&summary)
            );
        }
        "approval" => {
            // Prompts are rendered interactively; the recorded answer is shown
            // concisely so the activity log is auditable.
            let tool = s("tool");
            let target = s("target");
            let answer = s("answer");
            let class = s("class");
            let _ = writeln!(
                out,
                "  approved? {tool} '{}' ({class}) → {answer}",
                crate::agent::truncate_for_event(&target)
            );
        }
        "delegation" => {
            let d = n("n");
            let task = s("task");
            let brief = s("brief");
            let _ = writeln!(out, "[delegate #{d}] task '{task}'");
            if !brief.is_empty() {
                let _ = writeln!(
                    out,
                    "  brief: {}",
                    crate::agent::truncate_for_event(&brief)
                );
            }
            let criteria = s("acceptance_criteria");
            if !criteria.is_empty() {
                let _ = writeln!(
                    out,
                    "  acceptance: {}",
                    crate::agent::truncate_for_event(&criteria)
                );
            }
        }
        "check_start" => {
            let name = s("name");
            let _ = writeln!(out, "[check] running {name}…");
        }
        "check_result" => {
            let name = s("name");
            let ok = fields.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let cancelled = fields
                .get("cancelled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let timed_out = fields
                .get("timed_out")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let code = fields.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(-1);
            let dur = fields
                .get("duration_s")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let status = if timed_out {
                "TIMEOUT".to_string()
            } else if cancelled {
                "CANCELLED".to_string()
            } else if ok {
                "ok".to_string()
            } else {
                format!("exit {code}")
            };
            let _ = writeln!(out, "[check] {name}: {status} ({dur:.1}s)");
        }
        "promotion_plan" => {
            let changes = fields.get("changes").and_then(|v| v.as_arr()).map(|a| a.len()).unwrap_or(0);
            let conflicts = fields.get("conflicts").and_then(|v| v.as_arr()).map(|a| a.len()).unwrap_or(0);
            let _ = writeln!(out, "[promotion] {changes} change(s), {conflicts} conflict(s)");
            if let Some(arr) = fields.get("changes").and_then(|v| v.as_arr()) {
                for c in arr {
                    if let Some(p) = c.as_str() {
                        let mark = fields
                            .get("conflicts")
                            .and_then(|v| v.as_arr())
                            .map(|cs| cs.iter().any(|x| x.as_str() == Some(p)))
                            .unwrap_or(false);
                        let _ = writeln!(out, "  {} {p}", if mark { "CONFLICT" } else { "changed" });
                    }
                }
            }
        }
        "promotion" => {
            let applied = fields.get("applied").and_then(|v| v.as_arr()).map(|a| a.len()).unwrap_or(0);
            let _ = writeln!(out, "[promotion] applied {applied} file(s)");
            if let Some(arr) = fields.get("applied").and_then(|v| v.as_arr()) {
                for f in arr {
                    if let Some(p) = f.as_str() {
                        let _ = writeln!(out, "  applied {p}");
                    }
                }
            }
        }
        "diff" => {
            // Diff preview event: capped unified diff text.
            let text = s("text");
            if !text.is_empty() {
                for line in text.lines().take(80) {
                    let _ = writeln!(out, "  {line}");
                }
                let total = text.lines().count();
                if total > 80 {
                    let _ = writeln!(out, "  … ({} more diff lines)", total - 80);
                }
            }
        }
        "retry" => {
            let role = s("role");
            let attempt = n("attempt");
            let max = n("max");
            let delay = n("delay_ms");
            let err = s("error");
            let _ = writeln!(
                out,
                "[retry] {role}: attempt {attempt}/{max} in {delay}ms ({})",
                crate::agent::truncate_for_event(&err)
            );
        }
        "repair_cap_reached" => {
            let _ = writeln!(out, "[repair] cap reached — reporting blocked");
        }
        "workspace_created" => {
            let wd = s("work_dir");
            let _ = writeln!(out, "[workspace] {wd}");
        }
        "workspace_error" => {
            let msg = s("message");
            let _ = writeln!(out, "[workspace] error: {msg}");
        }
        "status" => {
            let msg = s("message");
            let _ = writeln!(out, "[status] {msg}");
        }
        "grind_start" => {
            let dur = s("duration");
            let _ = writeln!(out, "[grind] deadline in {dur} (monotonic)");
        }
        "goal_start" => {
            let cap = n("max_minutes");
            if cap > 0 {
                let _ = writeln!(out, "[goal] soft cap {cap} min");
            } else {
                let _ = writeln!(out, "[goal] no soft cap");
            }
        }
        "cancelled" => {
            let why = s("reason");
            let _ = writeln!(out, "[cancelled] {why}");
        }
        "solve_done" => {
            let status = s("status");
            let _ = writeln!(out, "[status] {status}");
        }
        "planner_done" => {
            let written = fields
                .get("written")
                .and_then(|v| v.as_arr())
                .map(|a| a.len())
                .unwrap_or(0);
            if written == 0 {
                let _ = writeln!(out, "[planner done] no plan files written");
            }
        }
        _ => {}
    }
    let _ = out.flush();
}

/// Render a pending-model-call hint (elapsed time while waiting).
pub fn render_elapsed(out: &mut dyn Write, role: Role, elapsed_ms: u64) {
    let _ = write!(out, "\r[{role} waiting {:.1}s…]", elapsed_ms as f64 / 1000.0);
    let _ = out.flush();
}

/// UI for `harness run` / non-interactive use.
pub struct LineUi {
    pub json: bool,
    pub auto_yes: bool,
    /// Redactor applied to streamed text and events before they reach stdout.
    redactor: crate::redact::Redactor,
    /// Remember which role last streamed so deltas from another role start a
    /// fresh line.
    last_role: Option<Role>,
    /// Whether any assistant text was printed without a trailing newline.
    pending_text: bool,
    /// Unflushed stream tail (held back so a split secret is caught).
    stream_buf: String,
}

impl LineUi {
    pub fn new(json: bool, auto_yes: bool, redactor: crate::redact::Redactor) -> LineUi {
        LineUi {
            json,
            auto_yes,
            redactor,
            last_role: None,
            pending_text: false,
            stream_buf: String::new(),
        }
    }

    /// Print the pending buffered text (redacted), optionally the held tail.
    fn flush_stream(&mut self, force: bool) {
        if self.stream_buf.is_empty() {
            return;
        }
        let out = self.redactor.take_stream(&mut self.stream_buf, force);
        if !out.is_empty() {
            print!("{out}");
            let _ = std::io::stdout().flush();
            self.pending_text = true;
        }
    }

    /// Break the current streamed-text line before printing an event line.
    pub fn ensure_newline(&mut self) {
        self.flush_stream(true);
        if self.pending_text && !self.json {
            println!();
            self.pending_text = false;
        }
    }
}

impl Ui for LineUi {
    fn event(&mut self, kind: &str, fields: Json) {
        if kind == "assistant_message" {
            // The streamed text already showed the message; just flush any
            // held-back tail and keep the existing line state.
            self.flush_stream(true);
            return;
        }
        self.ensure_newline();
        let mut out = std::io::stdout();
        let safe = crate::session::redact_json(&fields, &self.redactor);
        render_event(kind, &safe, &mut out, self.json);
    }

    fn delta(&mut self, role: Role, text: &str) {
        if self.json {
            return;
        }
        if self.last_role != Some(role) {
            self.flush_stream(true);
            if self.pending_text {
                println!();
                self.pending_text = false;
            }
            self.last_role = Some(role);
        }
        self.stream_buf.push_str(text);
        self.flush_stream(false);
    }

    fn approve(&mut self, prompt: &ApprovalPrompt) -> crate::policy::Answer {
        self.ensure_newline();
        approve_interactive(prompt, self.auto_yes, self.json)
    }
}

/// Shared approval prompt logic (used by `LineUi` and the REPL).
///
/// In JSON mode, never blocks on stdin: returns `Yes` with `auto_yes`, else
/// `No` (and prints one `approval_prompt` JSON line).
pub fn approve_interactive(prompt: &ApprovalPrompt, auto_yes: bool, json: bool) -> crate::policy::Answer {
    use crate::policy::Answer;
    if json {
        let answer = if auto_yes { Answer::Yes } else { Answer::No };
        println!(
            "{}",
            Json::obj(vec![
                ("event", Json::str("approval_prompt")),
                ("role", Json::str(prompt.role.key())),
                ("tool", Json::str(&prompt.tool)),
                ("target", Json::str(&prompt.target)),
                ("class", Json::str(prompt.class)),
                ("can_always", Json::bool(prompt.can_always)),
                (
                    "answer",
                    Json::str(match answer {
                        Answer::Yes | Answer::YesOnce => "y",
                        Answer::No => "n",
                        Answer::Always => "a",
                    })
                ),
            ])
            .to_string_compact()
        );
        return answer;
    }
    if auto_yes {
        return Answer::Yes;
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
        print!("{q}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => return Answer::No, // EOF → deny
            Ok(_) => {}
            Err(_) => return Answer::No,
        }
        if let Some(a) = Answer::parse(&line) {
            if a == Answer::Always && !prompt.can_always {
                eprintln!("'always' is not offered for {} actions", prompt.class);
                continue;
            }
            return a;
        }
        eprintln!(
            "please answer y, n{}",
            if prompt.can_always { " or a" } else { "" }
        );
    }
}

// ---------------------------------------------------------------------------
// Channel UI for the threaded REPL
// ---------------------------------------------------------------------------

/// Messages from the worker thread (agent loop) to the REPL main thread.
pub enum UiMsg {
    Event { kind: String, fields: Json },
    Delta { role: Role, text: String },
    Approve {
        prompt: ApprovalPrompt,
        reply: Sender<crate::policy::Answer>,
    },
    Done,
}

/// UI implementation that forwards events to a channel; approval prompts
/// block on a reply channel served by the main thread (which can also process
/// `/cancel` and `/status` while waiting).
pub struct ChannelUi {
    tx: Sender<UiMsg>,
    json: bool,
    /// Non-interactive shortcut: answer every approval with this.
    auto_answer: Option<crate::policy::Answer>,
    /// Redactor applied to events/deltas before they reach the main thread.
    redactor: crate::redact::Redactor,
    /// Unflushed stream tail (held back so a split secret is caught).
    stream_buf: String,
    /// Role of the currently buffered stream chunk.
    stream_role: Option<Role>,
}

impl ChannelUi {
    pub fn new(
        tx: Sender<UiMsg>,
        json: bool,
        auto_answer: Option<crate::policy::Answer>,
        redactor: crate::redact::Redactor,
    ) -> ChannelUi {
        ChannelUi {
            tx,
            json,
            auto_answer,
            redactor,
            stream_buf: String::new(),
            stream_role: None,
        }
    }

    fn flush_stream(&mut self, force: bool) {
        if self.stream_buf.is_empty() {
            return;
        }
        let out = self.redactor.take_stream(&mut self.stream_buf, force);
        if !out.is_empty() {
            let role = self.stream_role.unwrap_or(Role::Coder);
            let _ = self.tx.send(UiMsg::Delta { role, text: out });
        }
    }
}

impl Ui for ChannelUi {
    fn event(&mut self, kind: &str, fields: Json) {
        self.flush_stream(true);
        let safe = crate::session::redact_json(&fields, &self.redactor);
        let _ = self.tx.send(UiMsg::Event {
            kind: kind.to_string(),
            fields: safe,
        });
    }

    fn delta(&mut self, role: Role, text: &str) {
        if self.json {
            return;
        }
        if self.stream_role != Some(role) {
            self.flush_stream(true);
            self.stream_role = Some(role);
        }
        self.stream_buf.push_str(text);
        self.flush_stream(false);
    }

    fn approve(&mut self, prompt: &ApprovalPrompt) -> crate::policy::Answer {
        if let Some(a) = self.auto_answer {
            return a;
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        if self
            .tx
            .send(UiMsg::Approve {
                prompt: prompt.clone(),
                reply: reply_tx,
            })
            .is_err()
        {
            return crate::policy::Answer::No;
        }
        loop {
            match reply_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(a) => return a,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return crate::policy::Answer::No
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(kind: &str, fields: Json, json: bool) -> String {
        let mut buf: Vec<u8> = Vec::new();
        render_event(kind, &fields, &mut buf, json);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn activity_view_lines_never_show_thinking_text() {
        // assistant_thinking only shows the event marker, never content.
        let line = render(
            "assistant_thinking",
            Json::obj(vec![("role", Json::str("manager"))]),
            false,
        );
        assert_eq!(line, "[manager thinking…]");
        // tool calls show role, tool and capped args.
        let line = render(
            "tool_call",
            Json::obj(vec![
                ("role", Json::str("coder")),
                ("tool", Json::str("bash")),
                ("args", Json::str("{\"command\":\"cargo test\"}")),
            ]),
            false,
        );
        assert!(line.contains("[tool] coder: bash"), "{line}");
        // tool results show ok/denied/failed status.
        let line = render(
            "tool_result",
            Json::obj(vec![
                ("tool", Json::str("write")),
                ("ok", Json::bool(true)),
                ("summary", Json::str("write src/main.rs")),
            ]),
            false,
        );
        assert_eq!(line.trim(), "ok write: write src/main.rs");
        let line = render(
            "tool_result",
            Json::obj(vec![
                ("tool", Json::str("bash")),
                ("ok", Json::bool(false)),
                ("denied", Json::bool(true)),
                ("summary", Json::str("DENIED (forbidden-git): …")),
            ]),
            false,
        );
        assert!(line.contains("denied bash:"), "{line}");
        // delegation brief + acceptance criteria.
        let line = render(
            "delegation",
            Json::obj(vec![
                ("n", Json::uint(1)),
                ("task", Json::str("greet")),
                ("brief", Json::str("Add hello.txt")),
                ("acceptance_criteria", Json::str("hello.txt exists")),
            ]),
            false,
        );
        assert!(line.contains("[delegate #1] task 'greet'"), "{line}");
        assert!(line.contains("brief: Add hello.txt"), "{line}");
        assert!(line.contains("acceptance: hello.txt exists"), "{line}");
        // check results show status + duration.
        let line = render(
            "check_result",
            Json::obj(vec![
                ("name", Json::str("test")),
                ("ok", Json::bool(false)),
                ("exit_code", Json::int(2)),
                ("duration_s", Json::Num(1.25)),
            ]),
            false,
        );
        assert_eq!(line.trim(), "[check] test: exit 2 (1.2s)");
        let line = render(
            "check_result",
            Json::obj(vec![
                ("name", Json::str("test")),
                ("ok", Json::bool(false)),
                ("cancelled", Json::bool(true)),
                ("duration_s", Json::Num(0.5)),
            ]),
            false,
        );
        assert!(line.contains("CANCELLED"), "{line}");
        // JSON mode includes event kind and all fields.
        let line = render(
            "check_result",
            Json::obj(vec![("name", Json::str("test")), ("ok", Json::bool(true))]),
            true,
        );
        let parsed = crate::json::parse(line.trim()).unwrap();
        assert_eq!(parsed.get("event").unwrap().as_str(), Some("check_result"));
        assert_eq!(parsed.get("name").unwrap().as_str(), Some("test"));
    }

    #[test]
    fn promotion_and_diff_lines() {
        let line = render(
            "promotion_plan",
            Json::obj(vec![
                ("changes", Json::Arr(vec![Json::str("a.txt"), Json::str("b.txt")])),
                ("conflicts", Json::Arr(vec![Json::str("b.txt")])),
            ]),
            false,
        );
        assert!(line.contains("2 change(s), 1 conflict(s)"), "{line}");
        assert!(line.contains("changed a.txt"), "{line}");
        assert!(line.contains("CONFLICT b.txt"), "{line}");
        let text: String = (1..=100).map(|i| format!("+line {i}\n")).collect();
        let line = render("diff", Json::obj(vec![("text", Json::str(&text))]), false);
        assert!(line.contains("+line 1"), "{line}");
        assert!(line.contains("… (20 more diff lines)"), "{line}");
    }
}
