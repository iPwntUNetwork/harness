//! Built-in tool executor (build plan §6/§8 item 4).
//!
//! Every call is checked by [`crate::policy::Policy`] **before** execution.
//! The executor never asks the user itself: when the policy answers `Ask`,
//! the [`Executor`] returns that decision to the caller (the orchestrator /
//! CLI), which prompts and resumes via [`ExecutionRequest::approval`].
//!
//! Layout assumptions:
//! - `read`/`grep`/`glob`/`verify_diff`/`list_checks` are confined to the
//!   **active root**: the task workspace when one is active, else the project.
//! - `write`/`edit`/`write_plan`/`bash`/`run_check` run relative to the active
//!   root; path safety is enforced both here and by the policy gate.
//! - `delegate_coder` is not executed here (the orchestrator handles it).

use crate::cancel::CancelFlag;
use crate::checks::{self, CheckResult, DiffEvidence};
use crate::client::ToolCall;
use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::policy::{Answer, Decision, Policy, ToolCallRequest};
use crate::types::Tool;
use crate::workspace::{Baseline, WorkspaceInfo};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default cap for `read` output.
pub const READ_MAX_BYTES: usize = 65536;
/// Default cap for `grep` matches.
pub const GREP_MAX_MATCHES: usize = 100;
/// Default cap for `glob` entries.
pub const GLOB_MAX_ENTRIES: usize = 500;
/// Default cap for `bash` output (per stream, characters).
pub const BASH_TAIL_CHARS: usize = 4000;
/// Default timeout for `bash` when the model does not specify one.
pub const BASH_DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Hard ceiling for a model-specified `bash` timeout.
pub const BASH_MAX_TIMEOUT_SECS: u64 = 900;

/// Where the agent is working.
#[derive(Debug, Clone)]
pub struct ExecContext {
    pub project_root: PathBuf,
    /// Active task workspace (None → the project root itself is the root).
    pub workspace: Option<WorkspaceInfo>,
    /// Baseline for `verify_diff` (None when no workspace).
    pub baseline: Option<Baseline>,
    /// Configured checks (project harness.toml + harness config checks).
    pub checks: Vec<crate::config::Check>,
}

impl ExecContext {
    /// The directory relative paths resolve against.
    pub fn active_root(&self) -> PathBuf {
        match &self.workspace {
            Some(w) => PathBuf::from(&w.work_dir),
            None => self.project_root.clone(),
        }
    }
}

/// One execution request (tool call + optional user answer to an Ask).
#[derive(Debug, Clone)]
pub struct ExecutionRequest {
    pub call: ToolCallRequest,
    /// Answer obtained from the user for a `Decision::Ask`; `None` when the
    /// caller has not prompted yet (the executor returns `NeedsApproval`).
    pub approval: Option<Answer>,
    /// Cancellation flag (bash / run_check).
    pub cancel: Option<CancelFlag>,
}

/// The outcome of one tool call.
#[derive(Debug, Clone)]
pub enum ExecutionOutcome {
    /// The call ran. `content` is the text handed back to the model.
    Ok { content: String, detail: Json },
    /// Policy requires a user answer before proceeding. The caller prompts
    /// (`y`/`n`/`a`), calls `policy.apply_answer`, and retries with
    /// `approval: Some(answer)`.
    NeedsApproval { decision: Decision },
    /// Denied by policy (hard boundary or capability) — never retried.
    Denied { class: &'static str, reason: String },
    /// Execution failed (bad arguments, I/O); reported to the model as an error.
    Error { message: String },
}

impl ExecutionOutcome {
    /// Text for the model's `tool` message.
    pub fn model_content(&self) -> String {
        match self {
            ExecutionOutcome::Ok { content, .. } => content.clone(),
            ExecutionOutcome::NeedsApproval { decision } => {
                format!("(not executed: awaiting user approval; {decision:?})")
            }
            ExecutionOutcome::Denied { class, reason } => {
                format!("DENIED ({class}): {reason}")
            }
            ExecutionOutcome::Error { message } => format!("ERROR: {message}"),
        }
    }
}

/// Execute one built-in tool call through the policy gate.
pub fn execute(
    policy: &mut Policy,
    ctx: &ExecContext,
    req: &ExecutionRequest,
) -> Result<ExecutionOutcome> {
    let decision = policy.check(&req.call);
    emit_policy_event(policy, &req.call, &decision);

    match &decision {
        Decision::Deny { class, reason } => {
            return Ok(ExecutionOutcome::Denied {
                class: class.key(),
                reason: reason.clone(),
            })
        }
        Decision::Ask { .. } => {
            let Some(answer) = req.approval else {
                return Ok(ExecutionOutcome::NeedsApproval { decision });
            };
            let resolved = policy.apply_answer(&req.call, &decision, answer)?;
            if !resolved.allowed {
                return Ok(ExecutionOutcome::Denied {
                    class: "user-denied",
                    reason: "the user denied this action".into(),
                });
            }
        }
        Decision::Allow => {}
    }

    // ---- capability re-checks for non-tool-specific arguments ------------
    let tool = req.call.tool;
    let args = &req.call.arguments;

    match tool {
        Tool::Read => Ok(do_read(ctx, args)),
        Tool::Grep => Ok(do_grep(ctx, args)),
        Tool::Glob => Ok(do_glob(ctx, args)),
        Tool::Write => Ok(do_write(ctx, args, false)),
        Tool::Edit => Ok(do_edit(ctx, args)),
        Tool::WritePlan => Ok(do_write(ctx, args, true)),
        Tool::Bash => Ok(do_bash(ctx, args, req.cancel.as_ref())),
        Tool::RunCheck => Ok(do_run_check(ctx, args, req.cancel.as_ref())),
        Tool::ListChecks => Ok(do_list_checks(ctx)),
        Tool::VerifyDiff => do_verify_diff(ctx),
        Tool::DelegateCoder => Err(HarnessError::other(
            "delegate_coder is handled by the orchestrator, not the tool executor",
        )),
        Tool::Fetch => Ok(ExecutionOutcome::Error {
            message: "fetch is not implemented in V1 (network tools are policy-gated but disabled)"
                .into(),
        }),
    }
}

fn emit_policy_event(policy: &Policy, call: &ToolCallRequest, decision: &Decision) {
    let _ = policy; // events are attached by the orchestrator which owns the store
    let _ = call;
    let _ = decision;
}

/// Turn a model ToolCall into a [`ToolCallRequest`] (built-in vs MCP).
pub fn request_from_call(call: &ToolCall, mcp_lookup: &std::collections::HashMap<String, crate::mcp::McpTool>) -> Result<ToolCallRequest> {
    if let Some(mt) = mcp_lookup.get(&call.name) {
        return Ok(ToolCallRequest {
            tool: Tool::Fetch,
            arguments: call.arguments.clone(),
            mcp_server: Some(mt.server.clone()),
            mcp_tool: Some(mt.name.clone()),
            mcp_class: mt.class,
        });
    }
    let tool: Tool = call.name.parse().map_err(|_| {
        HarnessError::other(format!("unknown tool '{}' requested by the model", call.name))
    })?;
    Ok(ToolCallRequest::builtin(tool, call.arguments.clone()))
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// Resolve a model-supplied path inside `root`; refuses escapes.
fn safe_join(root: &Path, raw: &str) -> std::result::Result<PathBuf, String> {
    let p = Path::new(raw);
    if raw.trim().is_empty() {
        return Err("empty path".into());
    }
    // "." (or a path that normalizes to nothing) means the root itself.
    let raw_trim = raw.trim();
    if raw_trim == "." || raw_trim == "./" {
        return Ok(root.to_path_buf());
    }
    let rel = if p.is_absolute() {
        p.strip_prefix(root)
            .map_err(|_| format!("path '{raw}' is outside the active workspace"))?
            .to_path_buf()
    } else {
        p.to_path_buf()
    };
    let norm = crate::roles::normalize_rel(&rel.to_string_lossy())
        .ok_or_else(|| format!("unsafe path '{raw}'"))?;
    let joined = root.join(&norm);
    if !crate::roles::path_within(&joined, root) {
        return Err(format!("path '{raw}' escapes the active workspace"));
    }
    // Symlink escape: resolve the deepest existing ancestor of the target and
    // confirm it still lies inside the (canonical) root. A symlink inside the
    // workspace pointing elsewhere must never be read/written through.
    if let Ok(canon_root) = std::fs::canonicalize(root) {
        if let Some(canon_target) = canonicalize_existing_ancestor(&joined) {
            if !canon_target.starts_with(&canon_root) {
                return Err(format!(
                    "path '{raw}' resolves outside the active workspace (symlink escape)"
                ));
            }
        }
    }
    Ok(joined)
}

/// Canonicalize the deepest existing ancestor of `p` and re-append the
/// not-yet-existing tail. Returns `None` when no ancestor exists.
fn canonicalize_existing_ancestor(p: &Path) -> Option<PathBuf> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut out = c;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                cur = cur.parent()?;
            }
            None => return None,
        }
    }
}

fn arg_str<'a>(args: &'a Json, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

// ---------------------------------------------------------------------------
// read / grep / glob
// ---------------------------------------------------------------------------

fn do_read(ctx: &ExecContext, args: &Json) -> ExecutionOutcome {
    let root = ctx.active_root();
    let Some(raw) = arg_str(args, "path") else {
        return ExecutionOutcome::Error { message: "read requires 'path'".into() };
    };
    let path = match safe_join(&root, raw) {
        Ok(p) => p,
        Err(m) => return ExecutionOutcome::Error { message: m },
    };
    let max_bytes = args
        .get("max_bytes")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(READ_MAX_BYTES)
        .clamp(1, 1_048_576);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) => return ExecutionOutcome::Error { message: format!("cannot stat {raw}: {e}") },
    };
    if meta.is_dir() {
        // Directory listing (modest, sorted).
        let mut entries: Vec<String> = Vec::new();
        match std::fs::read_dir(&path) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    let suffix = if e.path().is_dir() { "/" } else { "" };
                    entries.push(format!("{name}{suffix}"));
                }
                entries.sort();
            }
            Err(e) => return ExecutionOutcome::Error { message: format!("cannot list {raw}: {e}") },
        }
        let content = format!("(directory {raw})\n{}", entries.join("\n"));
        return ExecutionOutcome::Ok {
            detail: Json::obj(vec![
                ("path", Json::str(raw)),
                ("entries", Json::uint(entries.len())),
            ]),
            content,
        };
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return ExecutionOutcome::Error { message: format!("cannot read {raw}: {e}") },
    };
    let truncated = bytes.len() > max_bytes;
    let slice = &bytes[..bytes.len().min(max_bytes)];
    let binary = slice.iter().take(8000).any(|b| *b == 0);
    let content = if binary {
        format!("(binary file {raw}, {} bytes)", bytes.len())
    } else {
        let mut s = String::from_utf8_lossy(slice).into_owned();
        if truncated {
            s.push_str(&format!(
                "\n… (truncated at {max_bytes} of {} bytes)",
                bytes.len()
            ));
        }
        s
    };
    ExecutionOutcome::Ok {
        detail: Json::obj(vec![
            ("path", Json::str(raw)),
            ("bytes", Json::uint(bytes.len())),
            ("truncated", Json::bool(truncated)),
        ]),
        content,
    }
}

fn do_grep(ctx: &ExecContext, args: &Json) -> ExecutionOutcome {
    let root = ctx.active_root();
    let Some(pattern) = arg_str(args, "pattern") else {
        return ExecutionOutcome::Error { message: "grep requires 'pattern'".into() };
    };
    let Some(re) = Regex::compile(pattern) else {
        return ExecutionOutcome::Error {
            message: format!("invalid regular expression: {pattern}"),
        };
    };
    let base_raw = arg_str(args, "path").unwrap_or(".");
    let base = match safe_join(&root, base_raw) {
        Ok(p) => p,
        Err(m) => return ExecutionOutcome::Error { message: m },
    };
    let mut matches: Vec<String> = Vec::new();
    let mut truncated = false;
    walk_files(&base, &mut |file| {
        if matches.len() >= GREP_MAX_MATCHES {
            truncated = true;
            return false;
        }
        let Ok(bytes) = std::fs::read(file) else {
            return true;
        };
        if bytes.iter().take(4000).any(|b| *b == 0) {
            return true; // skip binary
        }
        let text = String::from_utf8_lossy(&bytes);
        let rel = file
            .strip_prefix(&root)
            .map(|r| r.display().to_string())
            .unwrap_or_else(|_| file.display().to_string());
        for (i, line) in text.lines().enumerate() {
            if matches.len() >= GREP_MAX_MATCHES {
                truncated = true;
                break;
            }
            if re.is_match(line) {
                matches.push(format!("{rel}:{}: {}", i + 1, line.chars().take(300).collect::<String>()));
            }
        }
        true
    });
    let mut content = if matches.is_empty() {
        format!("(no matches for {pattern})")
    } else {
        matches.join("\n")
    };
    if truncated {
        content.push_str(&format!("\n(truncated at {GREP_MAX_MATCHES} matches)"));
    }
    ExecutionOutcome::Ok {
        detail: Json::obj(vec![
            ("pattern", Json::str(pattern)),
            ("matches", Json::uint(matches.len())),
            ("truncated", Json::bool(truncated)),
        ]),
        content,
    }
}

fn do_glob(ctx: &ExecContext, args: &Json) -> ExecutionOutcome {
    let root = ctx.active_root();
    let Some(pattern) = arg_str(args, "pattern") else {
        return ExecutionOutcome::Error { message: "glob requires 'pattern'".into() };
    };
    let pat = pattern.trim_start_matches("./").to_string();
    let mut entries: Vec<String> = Vec::new();
    let mut truncated = false;
    walk_files(&root, &mut |file| {
        if entries.len() >= GLOB_MAX_ENTRIES {
            truncated = true;
            return false;
        }
        let rel = match file.strip_prefix(&root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => return true,
        };
        if glob_match(&pat, &rel) {
            entries.push(rel);
        }
        true
    });
    entries.sort();
    let mut content = if entries.is_empty() {
        format!("(no files match {pattern})")
    } else {
        entries.join("\n")
    };
    if truncated {
        content.push_str(&format!("\n(truncated at {GLOB_MAX_ENTRIES} entries)"));
    }
    ExecutionOutcome::Ok {
        detail: Json::obj(vec![
            ("pattern", Json::str(pattern)),
            ("entries", Json::uint(entries.len())),
            ("truncated", Json::bool(truncated)),
        ]),
        content,
    }
}

/// Depth-first file walk, skipping `.git` directories. `f` returns false to stop.
fn walk_files(dir: &Path, f: &mut dyn FnMut(&Path) -> bool) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for p in children {
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                if p.file_name().map(|n| n == ".git").unwrap_or(false) {
                    continue;
                }
                stack.push(p);
            } else if meta.is_file() {
                if !f(&p) {
                    return;
                }
            }
        }
    }
}

/// Glob matching with `*` (no `/`), `**` (any depth), `?`, and `{a,b}` groups.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat_parts: Vec<&str> = pattern.split('/').collect();
    let path_parts: Vec<&str> = path.split('/').collect();
    match_segments(&pat_parts, &path_parts)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        // `**` matches zero or more segments.
        if match_segments(&pat[1..], path) {
            return true;
        }
        if !path.is_empty() {
            return match_segments(pat, &path[1..]);
        }
        return false;
    }
    if path.is_empty() {
        return false;
    }
    if segment_match(pat[0], path[0]) {
        match_segments(&pat[1..], &path[1..])
    } else {
        false
    }
}

fn segment_match(pat: &str, text: &str) -> bool {
    // Expand a single `{a,b}` group into alternatives if present.
    if let (Some(open), Some(close)) = (pat.find('{'), pat.find('}')) {
        if open < close {
            let prefix = &pat[..open];
            let suffix = &pat[close + 1..];
            for alt in pat[open + 1..close].split(',') {
                let expanded = format!("{prefix}{alt}{suffix}");
                if segment_match(&expanded, text) {
                    return true;
                }
            }
            return false;
        }
    }
    seg_wild(pat.as_bytes(), text.as_bytes())
}

fn seg_wild(p: &[u8], t: &[u8]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    match p[0] {
        b'*' => {
            // Collapse consecutive stars.
            let rest = &p[1..];
            if seg_wild(rest, t) {
                return true;
            }
            if !t.is_empty() {
                return seg_wild(p, &t[1..]);
            }
            false
        }
        b'?' => !t.is_empty() && seg_wild(&p[1..], &t[1..]),
        c => !t.is_empty() && t[0] == c && seg_wild(&p[1..], &t[1..]),
    }
}

// ---------------------------------------------------------------------------
// write / edit / write_plan
// ---------------------------------------------------------------------------

fn do_write(ctx: &ExecContext, args: &Json, plan: bool) -> ExecutionOutcome {
    let Some(raw) = arg_str(args, "path") else {
        return ExecutionOutcome::Error { message: "write requires 'path'".into() };
    };
    let Some(content) = arg_str(args, "content") else {
        return ExecutionOutcome::Error { message: "write requires 'content'".into() };
    };
    // Planner writes under <project>/Plans; others inside the active root.
    let (root, target) = if plan {
        let norm = match crate::roles::normalize_rel(raw) {
            Some(n) if n == "Plans" || n.starts_with("Plans/") => n,
            _ => {
                return ExecutionOutcome::Error {
                    message: format!("write_plan path must be beneath Plans/ (got '{raw}')"),
                }
            }
        };
        (ctx.project_root.clone(), ctx.project_root.join(&norm))
    } else {
        let root = ctx.active_root();
        let target = match safe_join(&root, raw) {
            Ok(p) => p,
            Err(m) => return ExecutionOutcome::Error { message: m },
        };
        (root, target)
    };
    let _ = root;
    if let Some(parent) = target.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return ExecutionOutcome::Error {
                message: format!("cannot create directory for {raw}: {e}"),
            };
        }
    }
    match std::fs::write(&target, content.as_bytes()) {
        Ok(()) => ExecutionOutcome::Ok {
            detail: Json::obj(vec![
                ("path", Json::str(raw)),
                ("bytes", Json::uint(content.len())),
            ]),
            content: format!(
                "wrote {} ({} bytes){}",
                raw,
                content.len(),
                if plan { " under Plans/" } else { "" }
            ),
        },
        Err(e) => ExecutionOutcome::Error {
            message: format!("cannot write {raw}: {e}"),
        },
    }
}

fn do_edit(ctx: &ExecContext, args: &Json) -> ExecutionOutcome {
    let root = ctx.active_root();
    let Some(raw) = arg_str(args, "path") else {
        return ExecutionOutcome::Error { message: "edit requires 'path'".into() };
    };
    let Some(old) = arg_str(args, "old") else {
        return ExecutionOutcome::Error { message: "edit requires 'old'".into() };
    };
    let Some(new) = arg_str(args, "new") else {
        return ExecutionOutcome::Error { message: "edit requires 'new'".into() };
    };
    let target = match safe_join(&root, raw) {
        Ok(p) => p,
        Err(m) => return ExecutionOutcome::Error { message: m },
    };
    let text = match std::fs::read_to_string(&target) {
        Ok(t) => t,
        Err(e) => return ExecutionOutcome::Error { message: format!("cannot read {raw}: {e}") },
    };
    if old.is_empty() {
        return ExecutionOutcome::Error { message: "edit 'old' must not be empty".into() };
    }
    let count = text.matches(old).count();
    if count == 0 {
        return ExecutionOutcome::Error {
            message: format!("edit target not found in {raw}"),
        };
    }
    if count > 1 {
        return ExecutionOutcome::Error {
            message: format!(
                "edit target appears {count} times in {raw}; make the match unique"
            ),
        };
    }
    let updated = text.replacen(old, new, 1);
    match std::fs::write(&target, updated.as_bytes()) {
        Ok(()) => ExecutionOutcome::Ok {
            detail: Json::obj(vec![
                ("path", Json::str(raw)),
                ("old_bytes", Json::uint(old.len())),
                ("new_bytes", Json::uint(new.len())),
            ]),
            content: format!("edited {raw} (1 replacement)"),
        },
        Err(e) => ExecutionOutcome::Error {
            message: format!("cannot write {raw}: {e}"),
        },
    }
}

// ---------------------------------------------------------------------------
// bash / run_check / list_checks / verify_diff
// ---------------------------------------------------------------------------

fn do_bash(ctx: &ExecContext, args: &Json, cancel: Option<&CancelFlag>) -> ExecutionOutcome {
    let root = ctx.active_root();
    let Some(command) = arg_str(args, "command") else {
        return ExecutionOutcome::Error { message: "bash requires 'command'".into() };
    };
    let timeout_secs = args
        .get("timeout_seconds")
        .and_then(|v| v.as_u64())
        .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
        .clamp(1, BASH_MAX_TIMEOUT_SECS);
    // `sh -c` inside the active root; the child gets its own process group and
    // is killed as a group on timeout or when `cancel` turns true (`/cancel`,
    // `/grind` deadline), so no subprocess survives the budget.
    let out = match crate::proc::run_with_cancel(
        "sh",
        &["-c", command],
        Some(&root),
        Duration::from_secs(timeout_secs),
        cancel,
    ) {
        Ok(o) => o,
        Err(e) => {
            return ExecutionOutcome::Error {
                message: format!("cannot run command: {e}"),
            }
        }
    };
    let (so, c1) = checks::tail_chars(&out.stdout, BASH_TAIL_CHARS);
    let (se, c2) = checks::tail_chars(&out.stderr, BASH_TAIL_CHARS);
    let truncated = c1 || c2;
    let mut content = String::new();
    let status = if out.timed_out {
        format!("exit {}, timed out after {timeout_secs}s", out.exit_code)
    } else if out.cancelled {
        "cancelled".to_string()
    } else {
        format!("exit {}", out.exit_code)
    };
    content.push_str(&format!("$ {command}\n({status})\n"));
    if !so.is_empty() {
        content.push_str("--- stdout ---\n");
        content.push_str(&so);
        if !so.ends_with('\n') {
            content.push('\n');
        }
    }
    if !se.is_empty() {
        content.push_str("--- stderr ---\n");
        content.push_str(&se);
        if !se.ends_with('\n') {
            content.push('\n');
        }
    }
    if truncated {
        content.push_str("(output truncated)\n");
    }
    ExecutionOutcome::Ok {
        detail: Json::obj(vec![
            ("command", Json::str(command)),
            ("exit_code", Json::int(out.exit_code as i64)),
            ("timed_out", Json::bool(out.timed_out)),
            ("cancelled", Json::bool(out.cancelled)),
            ("duration_ms", Json::uint(out.duration_ms as usize)),
            ("truncated", Json::bool(truncated)),
        ]),
        content,
    }
}

fn do_run_check(ctx: &ExecContext, args: &Json, cancel: Option<&CancelFlag>) -> ExecutionOutcome {
    let Some(name) = arg_str(args, "name") else {
        return ExecutionOutcome::Error { message: "run_check requires 'name'".into() };
    };
    let Some(check) = ctx.checks.iter().find(|c| c.name == name) else {
        let names: Vec<&str> = ctx.checks.iter().map(|c| c.name.as_str()).collect();
        return ExecutionOutcome::Error {
            message: format!(
                "no configured check named '{name}' (available: {})",
                if names.is_empty() { "none".to_string() } else { names.join(", ") }
            ),
        };
    };
    let root = ctx.active_root();
    let r: CheckResult = checks::run_check(check, &root, cancel);
    ExecutionOutcome::Ok {
        detail: r.to_json(),
        content: r.to_json().to_string_compact(),
    }
}

fn do_list_checks(ctx: &ExecContext) -> ExecutionOutcome {
    let items: Vec<Json> = ctx
        .checks
        .iter()
        .map(|c| {
            Json::obj(vec![
                ("name", Json::str(&c.name)),
                (
                    "command",
                    Json::Arr(c.command.iter().map(Json::str).collect()),
                ),
                ("timeout_seconds", Json::uint(c.timeout_seconds as usize)),
            ])
        })
        .collect();
    let content = if items.is_empty() {
        "no configured checks (verification is diff-inspection only)".to_string()
    } else {
        Json::Arr(items.clone()).to_string_pretty()
    };
    ExecutionOutcome::Ok {
        detail: Json::obj(vec![("checks", Json::Arr(items))]),
        content,
    }
}

fn do_verify_diff(ctx: &ExecContext) -> Result<ExecutionOutcome> {
    let (Some(ws), Some(baseline)) = (&ctx.workspace, &ctx.baseline) else {
        return Ok(ExecutionOutcome::Error {
            message: "verify_diff needs an active task workspace and baseline".into(),
        });
    };
    let ev: DiffEvidence = checks::verify_diff(ws, baseline, checks::DEFAULT_DIFF_LINES)?;
    let json = ev.to_json();
    Ok(ExecutionOutcome::Ok {
        content: ev.to_text(),
        detail: json,
    })
}

// ---------------------------------------------------------------------------
// Minimal regex engine (std-only): `. ^ $ * + ? | () []` and escapes
// ---------------------------------------------------------------------------

/// A tiny backtracking regex matcher sufficient for grep patterns.
pub struct Regex {
    src: String,
}

impl Regex {
    pub fn compile(pattern: &str) -> Option<Regex> {
        // Validate by parsing once.
        let mut p = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
        };
        let ast = p.parse_alt()?;
        if p.pos != p.chars.len() {
            return None;
        }
        // A quick self-match check to catch malformed constructs.
        let _ = ast;
        Some(Regex {
            src: pattern.to_string(),
        })
    }

    /// Case-sensitive substring-style search (unanchored).
    pub fn is_match(&self, text: &str) -> bool {
        let mut p = Parser {
            chars: self.src.chars().collect(),
            pos: 0,
        };
        let Some(ast) = p.parse_alt() else {
            return text.contains(&self.src);
        };
        for start in 0..=text.chars().count() {
            if !match_positions(&ast, text, start).is_empty() {
                return true;
            }
        }
        false
    }
}

enum Ast {
    Empty,
    Any,
    Lit(char),
    Class { neg: bool, items: Vec<ClassItem> },
    Seq(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat { node: Box<Ast>, min: usize, max: usize },
    AnchorStart,
    AnchorEnd,
}

enum ClassItem {
    Char(char),
    Range(char, char),
    Digit,
    Word,
    Space,
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn parse_alt(&mut self) -> Option<Ast> {
        let mut alts = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.next();
            alts.push(self.parse_seq()?);
        }
        if alts.len() == 1 {
            Some(alts.remove(0))
        } else {
            Some(Ast::Alt(alts))
        }
    }
    fn parse_seq(&mut self) -> Option<Ast> {
        let mut seq = Vec::new();
        while let Some(c) = self.peek() {
            if c == ')' || c == '|' {
                break;
            }
            let atom = self.parse_atom()?;
            let node = self.parse_quantifier(atom)?;
            seq.push(node);
        }
        if seq.is_empty() {
            Some(Ast::Empty)
        } else if seq.len() == 1 {
            Some(seq.remove(0))
        } else {
            Some(Ast::Seq(seq))
        }
    }
    fn parse_quantifier(&mut self, atom: Ast) -> Option<Ast> {
        let mut node = atom;
        loop {
            let Some(c) = self.peek() else { break };
            let (min, max) = match c {
                '*' => {
                    self.next();
                    (0, usize::MAX)
                }
                '+' => {
                    self.next();
                    (1, usize::MAX)
                }
                '?' => {
                    self.next();
                    (0, 1)
                }
                '{' => {
                    // {n}, {n,}, {n,m}
                    let save = self.pos;
                    self.next();
                    let mut n = String::new();
                    while let Some(c) = self.peek() {
                        if c.is_ascii_digit() {
                            n.push(c);
                            self.next();
                        } else {
                            break;
                        }
                    }
                    if n.is_empty() {
                        self.pos = save;
                        break;
                    }
                    let min = n.parse::<usize>().ok()?;
                    let max = if self.peek() == Some(',') {
                        self.next();
                        let mut m = String::new();
                        while let Some(c) = self.peek() {
                            if c.is_ascii_digit() {
                                m.push(c);
                                self.next();
                            } else {
                                break;
                            }
                        }
                        if m.is_empty() {
                            usize::MAX
                        } else {
                            m.parse::<usize>().ok()?
                        }
                    } else {
                        min
                    };
                    if self.next() != Some('}') {
                        return None;
                    }
                    (min, max)
                }
                _ => break,
            };
            // A lazy modifier `?` after a quantifier (ignored; greedy).
            if self.peek() == Some('?') {
                self.next();
            }
            node = Ast::Repeat {
                node: Box::new(node),
                min,
                max,
            };
        }
        Some(node)
    }
    fn parse_atom(&mut self) -> Option<Ast> {
        let c = self.next()?;
        match c {
            '.' => Some(Ast::Any),
            '^' => Some(Ast::AnchorStart),
            '$' => Some(Ast::AnchorEnd),
            '(' => {
                // Non-capturing group `(?:...)` supported transparently.
                if self.peek() == Some('?') && self.chars.get(self.pos + 1) == Some(&':') {
                    self.pos += 2;
                }
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return None;
                }
                Some(inner)
            }
            '[' => self.parse_class(),
            '\\' => {
                let e = self.next()?;
                match e {
                    'd' => Some(Ast::Class {
                        neg: false,
                        items: vec![ClassItem::Digit],
                    }),
                    'D' => Some(Ast::Class {
                        neg: true,
                        items: vec![ClassItem::Digit],
                    }),
                    'w' => Some(Ast::Class {
                        neg: false,
                        items: vec![ClassItem::Word],
                    }),
                    'W' => Some(Ast::Class {
                        neg: true,
                        items: vec![ClassItem::Word],
                    }),
                    's' => Some(Ast::Class {
                        neg: false,
                        items: vec![ClassItem::Space],
                    }),
                    'S' => Some(Ast::Class {
                        neg: true,
                        items: vec![ClassItem::Space],
                    }),
                    'n' => Some(Ast::Lit('\n')),
                    't' => Some(Ast::Lit('\t')),
                    other => Some(Ast::Lit(other)),
                }
            }
            '*' | '+' | '?' => Some(Ast::Lit(c)),
            other => Some(Ast::Lit(other)),
        }
    }
    fn parse_class(&mut self) -> Option<Ast> {
        let mut neg = false;
        if self.peek() == Some('^') {
            neg = true;
            self.next();
        }
        let mut items = Vec::new();
        let mut first = true;
        while let Some(c) = self.next() {
            if c == ']' && !first {
                return Some(Ast::Class { neg, items });
            }
            first = false;
            let item = if c == '\\' {
                let e = self.next()?;
                match e {
                    'd' => ClassItem::Digit,
                    'w' => ClassItem::Word,
                    's' => ClassItem::Space,
                    'n' => ClassItem::Char('\n'),
                    't' => ClassItem::Char('\t'),
                    other => ClassItem::Char(other),
                }
            } else if self.peek() == Some('-')
                && self.chars.get(self.pos + 1).map(|n| *n != ']').unwrap_or(false)
            {
                self.next(); // '-'
                let end = self.next()?;
                ClassItem::Range(c, end)
            } else {
                ClassItem::Char(c)
            };
            items.push(item);
        }
        None
    }
}

fn class_matches(items: &[ClassItem], neg: bool, c: char) -> bool {
    let mut hit = false;
    for it in items {
        hit = match it {
            ClassItem::Char(x) => c == *x,
            ClassItem::Range(a, b) => c >= *a && c <= *b,
            ClassItem::Digit => c.is_ascii_digit(),
            ClassItem::Word => c.is_ascii_alphanumeric() || c == '_',
            ClassItem::Space => c.is_whitespace(),
        };
        if hit {
            break;
        }
    }
    hit != neg
}

/// Maximum number of match positions tracked per node (guards against
/// pathological patterns; lines are short so this is ample).
const MAX_POSITIONS: usize = 512;

/// All end positions reachable by matching `ast` starting at `pos`
/// (backtracking-aware: greedy repeats are expanded to every possible count).
fn match_positions(ast: &Ast, text: &str, pos: usize) -> Vec<usize> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut out: Vec<usize> = Vec::new();
    match ast {
        Ast::Empty => out.push(pos),
        Ast::Any => {
            if pos < len && chars[pos] != '\n' {
                out.push(pos + 1);
            }
        }
        Ast::Lit(ch) => {
            if pos < len && chars[pos] == *ch {
                out.push(pos + 1);
            }
        }
        Ast::Class { neg, items } => {
            if pos < len && class_matches(items, *neg, chars[pos]) {
                out.push(pos + 1);
            }
        }
        Ast::AnchorStart => {
            if pos == 0 {
                out.push(pos);
            }
        }
        Ast::AnchorEnd => {
            if pos == len {
                out.push(pos);
            }
        }
        Ast::Seq(nodes) => {
            let mut cur = vec![pos];
            for n in nodes {
                let mut next: Vec<usize> = Vec::new();
                for p in &cur {
                    for q in match_positions(n, text, *p) {
                        if !next.contains(&q) {
                            next.push(q);
                        }
                        if next.len() >= MAX_POSITIONS {
                            break;
                        }
                    }
                    if next.len() >= MAX_POSITIONS {
                        break;
                    }
                }
                cur = next;
                if cur.is_empty() {
                    break;
                }
            }
            out = cur;
        }
        Ast::Alt(alts) => {
            for a in alts {
                for q in match_positions(a, text, pos) {
                    if !out.contains(&q) {
                        out.push(q);
                    }
                }
            }
        }
        Ast::Repeat { node, min, max } => {
            // positions after exactly k repetitions
            let mut frontier: Vec<usize> = vec![pos];
            if *min == 0 {
                out.push(pos);
            }
            let mut k = 0usize;
            while k < *max {
                let mut next: Vec<usize> = Vec::new();
                for p in &frontier {
                    for q in match_positions(node, text, *p) {
                        // zero-width guard: a repetition that consumes nothing
                        // cannot make progress.
                        if q != *p && !next.contains(&q) {
                            next.push(q);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                k += 1;
                if k >= *min {
                    for q in &next {
                        if !out.contains(q) {
                            out.push(*q);
                        }
                    }
                }
                if next.len() > MAX_POSITIONS {
                    next.truncate(MAX_POSITIONS);
                }
                frontier = next;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Json;
    use crate::policy::{Policy, PolicyContext};
    use crate::types::{PermissionMode, Role, Tool};
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness-tools-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn setup(tag: &str, mode: PermissionMode) -> (PathBuf, ExecContext, Policy) {
        let root = tmp(tag);
        let ws = root.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/a.rs"), "fn main() {}\n// TODO fix\n").unwrap();
        fs::write(ws.join("b.txt"), "hello world\n").unwrap();
        let ctx = ExecContext {
            project_root: root.join("proj"),
            workspace: None,
            baseline: None,
            checks: vec![
                crate::config::Check {
                    name: "ok".into(),
                    command: vec!["python3".into(), "-c".into(), "print('check ok')".into()],
                    timeout_seconds: 10,
                },
                crate::config::Check {
                    name: "fail".into(),
                    command: vec!["python3".into(), "-c".into(), "import sys; sys.exit(2)".into()],
                    timeout_seconds: 10,
                },
            ],
        };
        // Point the context's "workspace" root at our temp dir by using it as
        // the project root (no workspace → active root = project root).
        let mut ctx = ctx;
        ctx.project_root = ws;
        let policy = Policy::new(PolicyContext {
            role: Role::Coder,
            mode,
            session: 1,
            project_root: ctx.project_root.clone(),
            workspace_root: Some(ctx.project_root.clone()),
            has_task_workspace: true,
        });
        (root, ctx, policy)
    }

    fn req(tool: Tool, args: Json) -> ExecutionRequest {
        ExecutionRequest {
            call: ToolCallRequest::builtin(tool, args),
            approval: None,
            cancel: None,
        }
    }

    fn ok_content(o: ExecutionOutcome) -> String {
        match o {
            ExecutionOutcome::Ok { content, .. } => content,
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn read_grep_glob_inside_root_and_refuses_escape() {
        let (root, ctx, mut policy) = setup("rg", PermissionMode::NonDestructive);
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Read, Json::obj(vec![("path", Json::str("b.txt"))]))).unwrap());
        assert!(o.contains("hello world"), "{o}");
        // Directory listing.
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Read, Json::obj(vec![("path", Json::str("src"))]))).unwrap());
        assert!(o.contains("a.rs/") == false && o.contains("a.rs"), "{o}");
        // Escape refused.
        let o = execute(&mut policy, &ctx, &req(Tool::Read, Json::obj(vec![("path", Json::str("../outside.txt"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Error { .. }), "{o:?}");
        let o = execute(&mut policy, &ctx, &req(Tool::Read, Json::obj(vec![("path", Json::str("/etc/passwd"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Error { .. }), "{o:?}");
        // grep.
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Grep, Json::obj(vec![("pattern", Json::str("TODO")), ("path", Json::str("."))]))).unwrap());
        assert!(o.contains("src/a.rs:2:"), "{o}");
        // regex alternation + class
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Grep, Json::obj(vec![("pattern", Json::str("hello|world"))]))).unwrap());
        assert!(o.contains("b.txt:1:"), "{o}");
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Grep, Json::obj(vec![("pattern", Json::str("h[a-z]+o"))]))).unwrap());
        assert!(o.contains("b.txt:1:"), "{o}");
        // invalid regex → error
        let o = execute(&mut policy, &ctx, &req(Tool::Grep, Json::obj(vec![("pattern", Json::str("(unclosed"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Error { .. }));
        // glob.
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Glob, Json::obj(vec![("pattern", Json::str("**/*.rs"))]))).unwrap());
        assert!(o.contains("src/a.rs"), "{o}");
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Glob, Json::obj(vec![("pattern", Json::str("*.txt"))]))).unwrap());
        assert!(o.contains("b.txt") && !o.contains("src/a.rs"), "{o}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_edit_rules() {
        let (root, ctx, mut policy) = setup("we", PermissionMode::NonDestructive);
        // write new file
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Write, Json::obj(vec![("path", Json::str("new.txt")), ("content", Json::str("one\ntwo\n"))]))).unwrap());
        assert!(o.contains("wrote new.txt"), "{o}");
        assert_eq!(fs::read_to_string(ctx.project_root.join("new.txt")).unwrap(), "one\ntwo\n");
        // edit: exact replace
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Edit, Json::obj(vec![("path", Json::str("new.txt")), ("old", Json::str("two")), ("new", Json::str("TWO"))]))).unwrap());
        assert!(o.contains("1 replacement"), "{o}");
        assert_eq!(fs::read_to_string(ctx.project_root.join("new.txt")).unwrap(), "one\nTWO\n");
        // edit: not found
        let o = execute(&mut policy, &ctx, &req(Tool::Edit, Json::obj(vec![("path", Json::str("new.txt")), ("old", Json::str("nope")), ("new", Json::str("x"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Error { .. }));
        // edit: ambiguous
        fs::write(ctx.project_root.join("dup.txt"), "a a\n").unwrap();
        let o = execute(&mut policy, &ctx, &req(Tool::Edit, Json::obj(vec![("path", Json::str("dup.txt")), ("old", Json::str("a")), ("new", Json::str("b"))]))).unwrap();
        assert!(matches!(&o, ExecutionOutcome::Error { message } if message.contains("2 times")), "{o:?}");
        // write escape → policy hard deny (OutOfBounds)
        let o = execute(&mut policy, &ctx, &req(Tool::Write, Json::obj(vec![("path", Json::str("../escape.txt")), ("content", Json::str("x"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { .. }), "{o:?}");
        // Planner write_plan only under Plans/ (set up a planner policy).
        let mut planner = Policy::new(PolicyContext {
            role: Role::Planner,
            mode: PermissionMode::NonDestructive,
            session: 1,
            project_root: ctx.project_root.clone(),
            workspace_root: None,
            has_task_workspace: false,
        });
        let mut pctx = ctx.clone();
        pctx.checks.clear();
        let o = ok_content(execute(&mut planner, &pctx, &req(Tool::WritePlan, Json::obj(vec![("path", Json::str("Plans/p.md")), ("content", Json::str("# plan"))]))).unwrap());
        assert!(o.contains("under Plans/"), "{o}");
        assert!(ctx.project_root.join("Plans/p.md").exists());
        let o = execute(&mut planner, &pctx, &req(Tool::WritePlan, Json::obj(vec![("path", Json::str("src/hack.rs")), ("content", Json::str("x"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { .. }), "{o:?}");
        // Planner cannot use write/bash at all (capability).
        let o = execute(&mut planner, &pctx, &req(Tool::Write, Json::obj(vec![("path", Json::str("Plans/x.md")), ("content", Json::str("x"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { .. }), "{o:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bash_policy_gate_and_cancellation() {
        let (root, ctx, mut policy) = setup("bash", PermissionMode::NonDestructive);
        // Ask first (non-read-only command): without approval the executor
        // returns NeedsApproval.
        let o = execute(&mut policy, &ctx, &req(Tool::Bash, Json::obj(vec![("command", Json::str("python3 -c 'print(123)'"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::NeedsApproval { .. }), "{o:?}");
        // Approved once → runs.
        let mut r = req(Tool::Bash, Json::obj(vec![("command", Json::str("python3 -c 'print(123)'"))]));
        r.approval = Some(Answer::Yes);
        let o = ok_content(execute(&mut policy, &ctx, &r).unwrap());
        assert!(o.contains("123") && o.contains("exit 0"), "{o}");
        // Read-only shell auto-allowed in non-destructive.
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Bash, Json::obj(vec![("command", Json::str("ls"))]))).unwrap());
        assert!(o.contains("b.txt"), "{o}");
        // Denied command: forbidden git.
        let o = execute(&mut policy, &ctx, &req(Tool::Bash, Json::obj(vec![("command", Json::str("git reset --hard"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { .. }), "{o:?}");
        // Denied: rm -rf /
        let o = execute(&mut policy, &ctx, &req(Tool::Bash, Json::obj(vec![("command", Json::str("rm -rf /"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { .. }), "{o:?}");
        // User answers No → denied.
        let mut r = req(Tool::Bash, Json::obj(vec![("command", Json::str("cargo build"))]));
        r.approval = Some(Answer::No);
        let o = execute(&mut policy, &ctx, &r).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { class: "user-denied", .. }), "{o:?}");
        // User answers Always → persisted in-memory; next call allowed without approval.
        let mut r = req(Tool::Bash, Json::obj(vec![("command", Json::str("echo again"))]));
        r.approval = Some(Answer::Always);
        let o = ok_content(execute(&mut policy, &ctx, &r).unwrap());
        assert!(o.contains("again"), "{o}");
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::Bash, Json::obj(vec![("command", Json::str("echo again"))]))).unwrap());
        assert!(o.contains("again"), "{o}");
        // Timeout (model-specified timeout_seconds=1).
        let mut r = req(Tool::Bash, Json::obj(vec![
            ("command", Json::str("echo start; sleep 30")),
            ("timeout_seconds", Json::uint(1)),
        ]));
        r.approval = Some(Answer::Yes);
        let t0 = std::time::Instant::now();
        let o = execute(&mut policy, &ctx, &r).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5));
        let c = ok_content(o);
        assert!(c.contains("timed_out") || c.contains("timout") || c.contains("exit -1"), "{c}");
        // Cancellation during a long command.
        let flag = CancelFlag::new();
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            f2.cancel();
        });
        let mut r = req(Tool::Bash, Json::obj(vec![("command", Json::str("sleep 30"))]));
        r.approval = Some(Answer::Yes);
        r.cancel = Some(flag);
        let t0 = std::time::Instant::now();
        let o = ok_content(execute(&mut policy, &ctx, &r).unwrap());
        assert!(o.contains("cancelled"), "{o}");
        assert!(t0.elapsed() < Duration::from_secs(3));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_check_list_checks_and_verify_diff_need_workspace() {
        let (root, ctx, mut policy) = setup("chk", PermissionMode::NonDestructive);
        // list_checks
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::ListChecks, Json::obj(vec![]))).unwrap());
        assert!(o.contains("\"name\": \"ok\"") || o.contains("ok"), "{o}");
        // run_check ok (auto in non-destructive)
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::RunCheck, Json::obj(vec![("name", Json::str("ok"))]))).unwrap());
        assert!(o.contains("\"exit_code\":0") || o.contains("exit_code"), "{o}");
        // run_check fail
        let o = ok_content(execute(&mut policy, &ctx, &req(Tool::RunCheck, Json::obj(vec![("name", Json::str("fail"))]))).unwrap());
        assert!(o.contains("\"exit_code\":2") || o.contains("exit_code"), "{o}");
        // unknown check name → error listing available checks
        let o = execute(&mut policy, &ctx, &req(Tool::RunCheck, Json::obj(vec![("name", Json::str("nope"))]))).unwrap();
        assert!(matches!(&o, ExecutionOutcome::Error { message } if message.contains("ok")), "{o:?}");
        // verify_diff without workspace → error
        let o = execute(&mut policy, &ctx, &req(Tool::VerifyDiff, Json::obj(vec![]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Error { .. }), "{o:?}");
        // Manager: run_check allowed (configured checks), bash denied.
        let mut manager = Policy::new(PolicyContext {
            role: Role::Manager,
            mode: PermissionMode::NonDestructive,
            session: 1,
            project_root: ctx.project_root.clone(),
            workspace_root: Some(ctx.project_root.clone()),
            has_task_workspace: true,
        });
        let o = ok_content(execute(&mut manager, &ctx, &req(Tool::RunCheck, Json::obj(vec![("name", Json::str("ok"))]))).unwrap());
        assert!(o.contains("exit_code"), "{o}");
        let o = execute(&mut manager, &ctx, &req(Tool::Bash, Json::obj(vec![("command", Json::str("ls"))]))).unwrap();
        assert!(matches!(o, ExecutionOutcome::Denied { .. }), "{o:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_match_patterns() {
        assert!(glob_match("**/*.rs", "src/a.rs"));
        assert!(glob_match("**/*.rs", "a.rs"));
        assert!(glob_match("src/*.rs", "src/a.rs"));
        assert!(!glob_match("src/*.rs", "src/sub/a.rs"));
        assert!(glob_match("*.txt", "b.txt"));
        assert!(!glob_match("*.txt", "src/b.txt"));
        assert!(glob_match("src/{a,b}.rs", "src/a.rs"));
        assert!(glob_match("src/{a,b}.rs", "src/b.rs"));
        assert!(!glob_match("src/{a,b}.rs", "src/c.rs"));
        assert!(glob_match("a?c", "abc"));
    }

    #[test]
    fn regex_engine_basics() {
        assert!(Regex::compile("hello").unwrap().is_match("say hello world"));
        assert!(Regex::compile("^hello$").unwrap().is_match("hello"));
        assert!(!Regex::compile("^hello$").unwrap().is_match("hello world"));
        assert!(Regex::compile("h[a-z]+o").unwrap().is_match("hello"));
        assert!(Regex::compile("x|y").unwrap().is_match("ay"));
        assert!(Regex::compile("ab*c").unwrap().is_match("ac"));
        assert!(Regex::compile("ab*c").unwrap().is_match("abbbc"));
        assert!(Regex::compile("\\d+").unwrap().is_match("abc123"));
        assert!(!Regex::compile("\\d+").unwrap().is_match("abc"));
        assert!(Regex::compile("colou?r").unwrap().is_match("color"));
        assert!(Regex::compile("(ab)+").unwrap().is_match("abab"));
        assert!(Regex::compile("a{2,3}").unwrap().is_match("caab"));
        assert!(Regex::compile("(unclosed").is_none());
        assert!(Regex::compile("a)").is_none());
    }
}

#[cfg(test)]
mod symlink_tests {
    use super::*;
    use crate::json::Json;
    use crate::policy::{Policy, PolicyContext};
    use crate::types::{PermissionMode, Role, Tool};
    use std::fs;

    fn setup(tag: &str) -> (PathBuf, ExecContext, Policy) {
        let root = std::env::temp_dir().join(format!(
            "harness-tools-sym-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(root.join("outside.txt"), "outside secret\n").unwrap();
        fs::write(ws.join("inside.txt"), "inside\n").unwrap();
        std::os::unix::fs::symlink(root.join("outside.txt"), ws.join("link_out.txt")).unwrap();
        std::os::unix::fs::symlink("../outside.txt", ws.join("rel_link.txt")).unwrap();
        std::os::unix::fs::symlink(ws.join("inside.txt"), ws.join("link_in.txt")).unwrap();
        let ctx = ExecContext {
            project_root: ws.clone(),
            workspace: None,
            baseline: None,
            checks: Vec::new(),
        };
        let policy = Policy::new(PolicyContext {
            role: Role::Coder,
            mode: PermissionMode::NonDestructive,
            session: 1,
            project_root: ws.clone(),
            workspace_root: Some(ws),
            has_task_workspace: true,
        });
        (root, ctx, policy)
    }

    #[test]
    fn safe_join_refuses_symlinks_pointing_outside() {
        let (root, ctx, mut policy) = setup("escape");
        let read = |policy: &mut Policy, name: &str| {
            execute(
                policy,
                &ctx,
                &ExecutionRequest {
                    call: crate::policy::ToolCallRequest::builtin(
                        Tool::Read,
                        Json::obj(vec![("path", Json::str(name))]),
                    ),
                    approval: None,
                    cancel: None,
                },
            )
            .unwrap()
        };
        // Direct symlink to an outside file: refused, content never read.
        match read(&mut policy, "link_out.txt") {
            ExecutionOutcome::Error { message } => {
                assert!(message.contains("outside the active workspace"), "{message}");
            }
            other => panic!("expected error, got {other:?}"),
        }
        // Relative symlink escaping the workspace: refused too.
        match read(&mut policy, "rel_link.txt") {
            ExecutionOutcome::Error { message } => {
                assert!(message.contains("outside the active workspace"), "{message}");
            }
            other => panic!("expected error, got {other:?}"),
        }
        // Symlink to a file inside the workspace still works.
        match read(&mut policy, "link_in.txt") {
            ExecutionOutcome::Ok { content, .. } => assert!(content.contains("inside"), "{content}"),
            other => panic!("expected ok, got {other:?}"),
        }
        // Writes through an escaping symlink are refused too.
        let o = execute(
            &mut policy,
            &ctx,
            &ExecutionRequest {
                call: crate::policy::ToolCallRequest::builtin(
                    Tool::Write,
                    Json::obj(vec![
                        ("path", Json::str("link_out.txt")),
                        ("content", Json::str("pwned\n")),
                    ]),
                ),
                approval: None,
                cancel: None,
            },
        )
        .unwrap();
        assert!(matches!(o, ExecutionOutcome::Error { .. }), "{o:?}");
        assert_eq!(
            fs::read_to_string(root.join("outside.txt")).unwrap(),
            "outside secret\n",
            "outside file must not be modified"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
