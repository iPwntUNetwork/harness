//! Agent loop building blocks shared by the orchestrator (Phase 6) and the
//! interactive session loop (Phase 7).
//!
//! A role's "agent loop" is: call the model with the role's effective tools →
//! for each requested tool call, pass it through the policy gate (prompting
//! via [`Ui::approve`] when required), execute it (built-in or MCP), and feed
//! the result back → repeat until the model answers without tool calls (or
//! the turn cap / cancellation stops it).

use crate::cancel::CancelFlag;
use crate::client::{
    ChatError, ChatMessage, ChatRequest, ChatResponse, ModelClient, RetryPolicy, StreamEvent,
    ToolCall, ToolDef,
};
use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::mcp::{self, McpServerConfig, McpTool};
use crate::policy::{Answer, Decision, Policy};
use crate::roles::RolePolicy;
use crate::session::SessionStore;
use crate::tools::{self, ExecContext, ExecutionOutcome, ExecutionRequest};
use crate::types::{Role, Tool};

/// UI boundary: the orchestrator emits structured events and asks the user
/// for approvals through this trait. The CLI implements it (plain text or
/// JSON event lines); tests can script answers.
pub trait Ui {
    /// A structured activity event (`kind` + JSON fields).
    fn event(&mut self, kind: &str, fields: Json);
    /// Streamed assistant text delta (optional; default ignores).
    fn delta(&mut self, _role: Role, _text: &str) {}
    /// Ask the user to approve one action. `can_always` is false for classes
    /// where `A` is never offered (the UI must not offer it).
    fn approve(&mut self, prompt: &ApprovalPrompt) -> Answer;
}

/// Information shown in an approval prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPrompt {
    pub role: Role,
    pub tool: String,
    pub target: String,
    pub class: &'static str,
    pub can_always: bool,
}

/// Record an event to the session log and surface it to the UI.
pub fn emit(store: &SessionStore, ui: &mut dyn Ui, session: u32, kind: &str, fields: Json) {
    let _ = store.append_event(session, kind, fields.clone());
    // The store redacts on write; the UI path (stdout / `--json`) must get the
    // same treatment so a secret echoed by a tool or the model can never leak.
    let safe = crate::session::redact_json(&fields, &store.redactor);
    ui.event(kind, safe);
}

/// Compute the tool definitions a role can actually call: the intersection of
/// the role's hard capability set, the configured allowlist, and (for MCP)
/// tools permitted to the role.
pub fn effective_tool_defs(
    role: Role,
    configured_allowlist: &[String],
    mcp_tools: &[McpTool],
) -> Vec<ToolDef> {
    let policy = RolePolicy::for_role(role);
    let mut defs: Vec<ToolDef> = policy
        .effective_tools(configured_allowlist)
        .into_iter()
        .map(crate::policy::tool_def)
        .collect();
    for mt in mcp_tools {
        // Planner may only be offered read_only MCP tools.
        if role == Role::Planner && mt.class != Some(crate::policy::McpClass::ReadOnly) {
            continue;
        }
        defs.push(mt.tool_def());
    }
    defs
}

/// Result of a model call through the agent helpers.
pub enum ModelOutcome {
    Ok(ChatResponse),
    Cancelled,
    Failed(ChatError),
}

/// One streamed model call (with retries before any output), emitting text
/// deltas to the UI and a single `assistant_thinking` notice for reasoning
/// (the reasoning text itself is never exposed).
pub fn call_model(
    role: Role,
    client: &ModelClient,
    req: &ChatRequest,
    policy: &RetryPolicy,
    cancel: &CancelFlag,
    ui: &mut dyn Ui,
) -> ModelOutcome {
    let mut attempt: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return ModelOutcome::Cancelled;
        }
        let mut got_output = false;
        let mut content = String::new();
        let mut thought = false;
        let outcome = {
            let mut on_event = |ev: &StreamEvent| -> bool {
                if cancel.is_cancelled() {
                    return false;
                }
                match ev {
                    StreamEvent::Content(text) => {
                        got_output = true;
                        content.push_str(text);
                        ui.delta(role, text);
                        true
                    }
                    StreamEvent::Thinking { .. } => {
                        if !thought {
                            thought = true;
                            ui.event(
                                "assistant_thinking",
                                Json::obj(vec![("role", Json::str(role.key()))]),
                            );
                        }
                        got_output = true;
                        true
                    }
                    StreamEvent::ToolCall(tc) => {
                        got_output = true;
                        ui.event(
                            "tool_requested",
                            Json::obj(vec![
                                ("role", Json::str(role.key())),
                                ("tool", Json::str(&tc.name)),
                                ("args", Json::str(tc.arguments.to_string_compact())),
                            ]),
                        );
                        true
                    }
                    StreamEvent::Done(_) => true,
                }
            };
            client.chat_stream_events_cancel(req, &mut on_event, Some(cancel))
        };
        match outcome {
            Ok(resp) => {
                if cancel.is_cancelled() {
                    return ModelOutcome::Cancelled;
                }
                return ModelOutcome::Ok(resp);
            }
            Err(ChatError::Cancelled) => return ModelOutcome::Cancelled,
            Err(e) => {
                // A deadline/cancel that surfaced as a curl timeout or a
                // dropped stream is a clean stop, not a model failure.
                if cancel.is_cancelled() {
                    return ModelOutcome::Cancelled;
                }
                if got_output || !e.is_retryable() || attempt >= policy.max_retries {
                    return ModelOutcome::Failed(e);
                }
                attempt += 1;
                let delay = policy.delay_for(attempt);
                ui.event(
                    "retry",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("attempt", Json::uint(attempt as usize)),
                        ("max", Json::uint(policy.max_retries as usize)),
                        ("delay_ms", Json::uint(delay as usize)),
                        ("error", Json::str(e.to_string())),
                    ]),
                );
                // Sleep in small steps so cancellation is honoured promptly.
                let mut slept = 0u64;
                while slept < delay {
                    if cancel.is_cancelled() {
                        return ModelOutcome::Cancelled;
                    }
                    let step = (delay - slept).min(100);
                    std::thread::sleep(std::time::Duration::from_millis(step));
                    slept += step;
                }
                let _ = content;
            }
        }
    }
}

/// Build a `ChatRequest` for a role from its agent config and messages.
pub fn build_request(
    agent: &crate::config::AgentConfig,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDef>,
) -> Result<ChatRequest> {
    ModelClient::request_for_agent(agent, messages, tools)
        .ok_or_else(|| HarnessError::other("agent has no usable model configuration"))
}

/// Outcome of executing one model-requested tool call.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    /// Text returned to the model as the tool result.
    pub content: String,
    /// Structured detail (for events/tests).
    pub detail: Json,
    /// False when denied or failed.
    pub ok: bool,
    /// True when the user denied it / policy denied it.
    pub denied: bool,
}

/// Execute one tool call requested by the model, including MCP calls and the
/// approval prompt loop.
///
/// `delegate` is invoked for `delegate_coder` calls (the orchestrator handles
/// them); when `None`, delegation is refused with an error message.
pub fn execute_tool_call(
    role: Role,
    call: &ToolCall,
    policy: &mut Policy,
    exec: &ExecContext,
    store: &SessionStore,
    session: u32,
    mcp_servers: &[McpServerConfig],
    mcp_tools: &[McpTool],
    cancel: &CancelFlag,
    ui: &mut dyn Ui,
    delegate: Option<&mut dyn FnMut(&ToolCall, &mut dyn Ui) -> Result<ToolOutcome>>,
) -> Result<ToolOutcome> {
    let mcp_map = mcp::tool_map(mcp_tools);
    let req = match tools::request_from_call(call, &mcp_map) {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("ERROR: {e}");
            emit(
                store,
                ui,
                session,
                "tool_result",
                Json::obj(vec![
                    ("role", Json::str(role.key())),
                    ("tool", Json::str(&call.name)),
                    ("ok", Json::bool(false)),
                    ("summary", Json::str(&msg)),
                ]),
            );
            return Ok(ToolOutcome {
                content: msg,
                detail: Json::obj(vec![]),
                ok: false,
                denied: true,
            });
        }
    };

    // ---- MCP calls ---------------------------------------------------------
    if let Some(server_name) = req.mcp_server.clone() {
        let tool_name = req.mcp_tool.clone().unwrap_or_default();
        let target_preview = format!("{server_name}/{tool_name}");
        emit(
            store,
            ui,
            session,
            "tool_call",
            Json::obj(vec![
                ("role", Json::str(role.key())),
                ("tool", Json::str(format!("mcp:{target_preview}"))),
                ("args", Json::str(call.arguments.to_string_compact())),
            ]),
        );
        let mut approval: Option<Answer> = None;
        let decision = {
            let mut d = policy.check(&req);
            loop {
                match &d {
                    Decision::Ask { class, target_key, can_always } => {
                        if let Some(a) = approval {
                            let resolved = policy.apply_answer(&req, &d, a)?;
                            if resolved.allowed {
                                d = Decision::Allow;
                            } else {
                                return Ok(user_denied(role, &format!("mcp:{target_preview}"), store, session, ui));
                            }
                            break;
                        }
                        let answer = ui.approve(&ApprovalPrompt {
                            role,
                            tool: format!("mcp:{server_name}/{tool_name}"),
                            target: target_key.clone(),
                            class: class.key(),
                            can_always: *can_always,
                        });
                        emit(
                            store,
                            ui,
                            session,
                            "approval",
                            Json::obj(vec![
                                ("role", Json::str(role.key())),
                                ("tool", Json::str(format!("mcp:{server_name}/{tool_name}"))),
                                ("target", Json::str(target_key)),
                                ("class", Json::str(class.key())),
                                ("answer", Json::str(answer_key(answer))),
                            ]),
                        );
                        approval = Some(answer);
                    }
                    Decision::Allow => break,
                    Decision::Deny { class, reason } => {
                        let msg = format!("DENIED ({}): {reason}", class.key());
                        emit(
                            store,
                            ui,
                            session,
                            "tool_result",
                            Json::obj(vec![
                                ("role", Json::str(role.key())),
                                ("tool", Json::str(format!("mcp:{target_preview}"))),
                                ("ok", Json::bool(false)),
                                ("denied", Json::bool(true)),
                                ("summary", Json::str(&msg)),
                            ]),
                        );
                        return Ok(ToolOutcome {
                            content: msg,
                            detail: Json::obj(vec![("denied", Json::bool(true))]),
                            ok: false,
                            denied: true,
                        });
                    }
                }
            }
            d
        };
        let _ = decision;
        // Find the server config and call the tool.
        let Some(cfg) = mcp_servers.iter().find(|s| s.name == server_name) else {
            let msg = format!("ERROR: MCP server '{server_name}' is not configured");
            return Ok(tool_error(role, &format!("mcp:{target_preview}"), &msg, store, session, ui));
        };
        let started = std::time::Instant::now();
        let result = mcp::call_once(cfg, &tool_name, call.arguments.clone(), Some(cancel));
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("ERROR: {e}");
                emit(
                    store,
                    ui,
                    session,
                    "tool_result",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str(format!("mcp:{target_preview}"))),
                        ("ok", Json::bool(false)),
                        ("summary", Json::str(&msg)),
                    ]),
                );
                return Ok(ToolOutcome {
                    content: msg,
                    detail: Json::obj(vec![("error", Json::bool(true))]),
                    ok: false,
                    denied: false,
                });
            }
        };
        let text = result.to_text();
        let ok = !result.is_error;
        let (tail, truncated) =
            crate::checks::tail_chars(&text, crate::checks::TAIL_CHARS);
        let mut content = tail;
        if truncated {
            content.push_str("\n(tool output truncated)");
        }
        emit(
            store,
            ui,
            session,
            "tool_result",
            Json::obj(vec![
                ("role", Json::str(role.key())),
                ("tool", Json::str(format!("mcp:{target_preview}"))),
                ("ok", Json::bool(ok)),
                ("duration_ms", Json::uint(started.elapsed().as_millis() as usize)),
                ("summary", Json::str(truncate_for_event(&content))),
            ]),
        );
        return Ok(ToolOutcome {
            content,
            detail: Json::obj(vec![
                ("is_error", Json::bool(result.is_error)),
                ("duration_ms", Json::uint(result.duration_ms as usize)),
            ]),
            ok,
            denied: false,
        });
    }

    let tool = req.tool;

    // ---- delegate_coder -----------------------------------------------------
    if tool == Tool::DelegateCoder {
        emit(
            store,
            ui,
            session,
            "tool_call",
            Json::obj(vec![
                ("role", Json::str(role.key())),
                ("tool", Json::str("delegate_coder")),
                ("args", Json::str(call.arguments.to_string_compact())),
            ]),
        );
        // Policy gate for delegation (role capability + mode).
        let mut approval: Option<Answer> = None;
        let decision = policy.check(&req);
        match &decision {
            Decision::Deny { class, reason } => {
                let msg = format!("DENIED ({}): {reason}", class.key());
                emit(
                    store,
                    ui,
                    session,
                    "tool_result",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str("delegate_coder")),
                        ("ok", Json::bool(false)),
                        ("denied", Json::bool(true)),
                        ("summary", Json::str(&msg)),
                    ]),
                );
                return Ok(ToolOutcome {
                    content: msg,
                    detail: Json::obj(vec![("denied", Json::bool(true))]),
                    ok: false,
                    denied: true,
                });
            }
            Decision::Ask { class, target_key, can_always } => {
                let answer = ui.approve(&ApprovalPrompt {
                    role,
                    tool: "delegate_coder".into(),
                    target: target_key.clone(),
                    class: class.key(),
                    can_always: *can_always,
                });
                emit(
                    store,
                    ui,
                    session,
                    "approval",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str("delegate_coder")),
                        ("target", Json::str(target_key)),
                        ("class", Json::str(class.key())),
                        ("answer", Json::str(answer_key(answer))),
                    ]),
                );
                approval = Some(answer);
            }
            Decision::Allow => {}
        }
        if let Some(a) = approval {
            let d = policy.check(&req);
            let resolved = policy.apply_answer(&req, &d, a)?;
            if !resolved.allowed {
                return Ok(user_denied(role, "delegate_coder", store, session, ui));
            }
        }
        let Some(handler) = delegate else {
            let msg = "ERROR: delegation is not available here".to_string();
            return Ok(tool_error(role, "delegate_coder", &msg, store, session, ui));
        };
        let outcome = handler(call, ui)?;
        emit(
            store,
            ui,
            session,
            "tool_result",
            Json::obj(vec![
                ("role", Json::str(role.key())),
                ("tool", Json::str("delegate_coder")),
                ("ok", Json::bool(outcome.ok)),
                ("summary", Json::str(truncate_for_event(&outcome.content))),
            ]),
        );
        return Ok(outcome);
    }

    // ---- built-in tools -----------------------------------------------------
    emit(
        store,
        ui,
        session,
        "tool_call",
        Json::obj(vec![
            ("role", Json::str(role.key())),
            ("tool", Json::str(tool.name())),
            ("args", Json::str(call.arguments.to_string_compact())),
        ]),
    );

    let mut approval: Option<Answer> = None;
    loop {
        let exec_req = ExecutionRequest {
            call: req.clone(),
            approval,
            cancel: Some(cancel.clone()),
        };
        let outcome = tools::execute(policy, exec, &exec_req)?;
        match outcome {
            ExecutionOutcome::NeedsApproval { decision } => {
                let Decision::Ask { class, target_key, can_always } = &decision else {
                    // Not an Ask — execute() only returns NeedsApproval for Ask.
                    return Err(HarnessError::other("unexpected non-ask approval request"));
                };
                let answer = ui.approve(&ApprovalPrompt {
                    role,
                    tool: tool.name().to_string(),
                    target: display_target(target_key),
                    class: class.key(),
                    can_always: *can_always,
                });
                emit(
                    store,
                    ui,
                    session,
                    "approval",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str(tool.name())),
                        ("target", Json::str(display_target(target_key))),
                        ("class", Json::str(class.key())),
                        ("answer", Json::str(answer_key(answer))),
                    ]),
                );
                let next = match (answer, *can_always) {
                    (Answer::Always, false) => Answer::Yes, // never persisted without permission
                    (a, _) => a,
                };
                approval = Some(next);
            }
            ExecutionOutcome::Ok { content, detail } => {
                let (tail, truncated) = crate::checks::tail_chars(&content, crate::checks::TAIL_CHARS);
                let mut model_content = tail;
                if truncated {
                    model_content.push_str("\n(output truncated)");
                }
                let summary = match tool {
                    Tool::Bash => detail
                        .get("command")
                        .and_then(|v| v.as_str())
                        .map(|c| format!("$ {c}"))
                        .unwrap_or_default(),
                    Tool::RunCheck => detail
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|n| format!("check {n}"))
                        .unwrap_or_default(),
                    Tool::VerifyDiff => format!(
                        "{} added, {} modified, {} deleted",
                        detail.get("added").and_then(|v| v.as_u64()).unwrap_or(0),
                        detail.get("modified").and_then(|v| v.as_u64()).unwrap_or(0),
                        detail.get("deleted").and_then(|v| v.as_u64()).unwrap_or(0),
                    ),
                    _ => format!(
                        "{} {}",
                        tool.name(),
                        detail
                            .get("path")
                            .and_then(|v| v.as_str())
                            .or_else(|| detail.get("pattern").and_then(|v| v.as_str()))
                            .unwrap_or("")
                    ),
                };
                emit(
                    store,
                    ui,
                    session,
                    "tool_result",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str(tool.name())),
                        ("ok", Json::bool(true)),
                        ("summary", Json::str(summary.trim())),
                        ("detail", detail.clone()),
                    ]),
                );
                return Ok(ToolOutcome {
                    content: model_content,
                    detail,
                    ok: true,
                    denied: false,
                });
            }
            ExecutionOutcome::Denied { class, reason } => {
                let msg = format!("DENIED ({class}): {reason}");
                emit(
                    store,
                    ui,
                    session,
                    "tool_result",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str(tool.name())),
                        ("ok", Json::bool(false)),
                        ("denied", Json::bool(true)),
                        ("summary", Json::str(&msg)),
                    ]),
                );
                return Ok(ToolOutcome {
                    content: msg,
                    detail: Json::obj(vec![("denied", Json::bool(true))]),
                    ok: false,
                    denied: true,
                });
            }
            ExecutionOutcome::Error { message } => {
                let msg = format!("ERROR: {message}");
                emit(
                    store,
                    ui,
                    session,
                    "tool_result",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("tool", Json::str(tool.name())),
                        ("ok", Json::bool(false)),
                        ("summary", Json::str(&msg)),
                    ]),
                );
                return Ok(ToolOutcome {
                    content: msg,
                    detail: Json::obj(vec![("error", Json::bool(true))]),
                    ok: false,
                    denied: false,
                });
            }
        }
    }
}

fn display_target(key: &str) -> String {
    key.to_string()
}

fn answer_key(a: Answer) -> &'static str {
    match a {
        Answer::Yes => "y",
        Answer::No => "n",
        Answer::Always => "a",
        Answer::YesOnce => "y",
    }
}

fn user_denied(
    role: Role,
    tool: &str,
    store: &SessionStore,
    session: u32,
    ui: &mut dyn Ui,
) -> ToolOutcome {
    let msg = "DENIED (user-denied): the user denied this action".to_string();
    emit(
        store,
        ui,
        session,
        "tool_result",
        Json::obj(vec![
            ("role", Json::str(role.key())),
            ("tool", Json::str(tool)),
            ("ok", Json::bool(false)),
            ("denied", Json::bool(true)),
            ("summary", Json::str(&msg)),
        ]),
    );
    ToolOutcome {
        content: msg,
        detail: Json::obj(vec![("denied", Json::bool(true))]),
        ok: false,
        denied: true,
    }
}

fn tool_error(
    role: Role,
    tool: &str,
    msg: &str,
    store: &SessionStore,
    session: u32,
    ui: &mut dyn Ui,
) -> ToolOutcome {
    emit(
        store,
        ui,
        session,
        "tool_result",
        Json::obj(vec![
            ("role", Json::str(role.key())),
            ("tool", Json::str(tool)),
            ("ok", Json::bool(false)),
            ("summary", Json::str(msg)),
        ]),
    );
    ToolOutcome {
        content: msg.to_string(),
        detail: Json::obj(vec![("error", Json::bool(true))]),
        ok: false,
        denied: false,
    }
}

/// Truncate a summary string for event logs.
pub fn truncate_for_event(s: &str) -> String {
    let max = 400usize;
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Extract the `path`/`pattern`/`command`-style preview of a tool call for
/// display.
pub fn call_preview(call: &ToolCall) -> String {
    let args = &call.arguments;
    if let Some(cmd) = args.get("command").and_then(|v| v.as_str()) {
        return cmd.to_string();
    }
    if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
        return p.to_string();
    }
    if let Some(p) = args.get("pattern").and_then(|v| v.as_str()) {
        return p.to_string();
    }
    if let Some(n) = args.get("name").and_then(|v| v.as_str()) {
        return n.to_string();
    }
    if let Some(b) = args.get("brief").and_then(|v| v.as_str()) {
        return format!("brief: {} chars", b.chars().count());
    }
    args.to_string_compact()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ToolCallRequest;
    use crate::types::{PermissionMode, Tool};

    #[test]
    fn effective_tool_defs_narrow_by_role_and_allowlist() {
        // Coder with a wide allowlist still only gets its hard set.
        let wide: Vec<String> = ["read", "grep", "glob", "write", "bash", "delegate_coder", "write_plan", "fetch"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let defs = effective_tool_defs(Role::Coder, &wide, &[]);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"read") && names.contains(&"write") && names.contains(&"bash"));
        assert!(!names.contains(&"delegate_coder"));
        assert!(!names.contains(&"write_plan"));
        assert!(!names.contains(&"fetch"));
        // Planner: only read/grep/glob/write_plan.
        let defs = effective_tool_defs(Role::Planner, &wide, &[]);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["read", "grep", "glob", "write_plan"]);
        // MCP tools: Planner only sees read_only ones.
        use crate::policy::McpClass;
        let mk = |name: &str, class: Option<McpClass>| McpTool {
            server: "docs".into(),
            name: name.into(),
            description: String::new(),
            input_schema: Json::obj(vec![("type", Json::str("object")), ("properties", Json::obj(vec![]))]),
            class,
        };
        let mcp_tools = vec![mk("search", Some(McpClass::ReadOnly)), mk("write", Some(McpClass::Write))];
        let defs = effective_tool_defs(Role::Planner, &["read".to_string()], &mcp_tools);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"mcp__docs__search"));
        assert!(!names.contains(&"mcp__docs__write"));
        let defs = effective_tool_defs(Role::Manager, &["read".to_string(), "delegate_coder".to_string()], &mcp_tools);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"mcp__docs__search") && names.contains(&"mcp__docs__write"));
    }

    #[test]
    fn call_preview_extracts_targets() {
        let c = ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: Json::obj(vec![("command", Json::str("ls -la"))]),
        };
        assert_eq!(call_preview(&c), "ls -la");
        let c = ToolCall {
            id: "1".into(),
            name: "write".into(),
            arguments: Json::obj(vec![("path", Json::str("src/a.rs")), ("content", Json::str("x"))]),
        };
        assert_eq!(call_preview(&c), "src/a.rs");
    }

    #[test]
    fn truncate_and_emit_helpers() {
        let s = "x".repeat(500);
        let t = truncate_for_event(&s);
        assert!(t.chars().count() <= 401);
        assert!(t.ends_with('…'));
        // ensure policy types are referenced
        let req = ToolCallRequest::builtin(Tool::Read, Json::obj(vec![("path", Json::str("a"))]));
        let p = Policy::new(crate::policy::PolicyContext {
            role: Role::Coder,
            mode: PermissionMode::NonDestructive,
            session: 1,
            project_root: std::path::PathBuf::from("/tmp/p"),
            workspace_root: Some(std::path::PathBuf::from("/tmp/p")),
            has_task_workspace: false,
        });
        assert!(p.check(&req).is_allowed());
    }
}
