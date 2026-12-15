//! Orchestrator: role lifecycles, delegation (Manager → Coder), verification
//! evidence and promotion (build plan §5, §8 item 2).
//!
//! - **Planner** loop: read-only over the project; writes only `Plans/…` via
//!   `write_plan`.
//! - **Manager** loop: verifies with `verify_diff`/`list_checks`/`run_check`
//!   and delegates ONE focused task at a time with `delegate_coder`
//!   (repair cycles capped by `limits.max_repair_cycles`).
//! - **Coder** loop: works only inside the task workspace; the harness then
//!   collects verifier evidence (diff summary + configured checks) and hands
//!   it back to the Manager as the `delegate_coder` tool result.
//! - **Promotion** (harness-owned; Manager never triggers writes): Auto
//!   approval → apply the verified diff after acceptance (conflicts prompt,
//!   never clobber); Ask first / Non-destructive → per-file `y/N/a`.

use crate::agent::{
    self, build_request, call_model, effective_tool_defs, execute_tool_call, ModelOutcome, Ui,
    ToolOutcome,
};
use crate::cancel::CancelFlag;
use crate::checks;
use crate::client::{ChatMessage, ModelClient, RetryPolicy };
use crate::config::Config;
use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::mcp::McpTool;
use crate::paths::HarnessPaths;
use crate::policy::{Answer, Policy, PolicyContext};
use crate::redact::Redactor;
use crate::roles;
use crate::session::{now_unix, SessionStore};
use crate::policy::ToolCallRequest;
use crate::tools::ExecContext;
use crate::types::{PermissionMode, Role, Tool};
use crate::workspace::{self, Baseline, CreateOutcome, WorkspaceInfo};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

/// Turn cap per agent loop (protects against runaway tool loops).
pub const MAX_TURNS_PER_LOOP: usize = 40;

/// Outcome of a manager+coder solve run.
#[derive(Debug, Clone)]
pub struct SolveOutcome {
    /// `complete` | `partial` | `blocked`
    pub status: String,
    /// The Manager's (or Coder's) final message.
    pub message: String,
    /// Number of `delegate_coder` calls made.
    pub delegations: usize,
    /// Task workspace used.
    pub task: String,
    pub work_dir: String,
    /// Promotion report (applied files, conflicts).
    pub promoted: Vec<String>,
    pub conflicts: Vec<String>,
}

/// Outcome of a planner run.
#[derive(Debug, Clone)]
pub struct PlanOutcome {
    pub message: String,
    /// Files written beneath `Plans/` during the run.
    pub written: Vec<String>,
}

/// How the orchestrator is configured for one run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Auto-answer `y` to every approval prompt (tests / non-interactive).
    pub auto_yes: bool,
    /// Maximum turns per agent loop.
    pub max_turns: usize,
    /// Task name for the workspace (default "task").
    pub task: String,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            auto_yes: false,
            max_turns: MAX_TURNS_PER_LOOP,
            task: "task".into(),
        }
    }
}

/// A yes/no UI for non-interactive runs (`--yes`).
pub struct AutoYesUi;
impl Ui for AutoYesUi {
    fn event(&mut self, _kind: &str, _fields: Json) {}
    fn approve(&mut self, _prompt: &agent::ApprovalPrompt) -> Answer {
        Answer::Yes
    }
}

pub struct Orchestrator {
    pub paths: HarnessPaths,
    pub config: Config,
    pub store: SessionStore,
    pub session: u32,
    pub project_root: PathBuf,
    pub mode: PermissionMode,
    pub policy: Policy,
    pub exec: ExecContext,
    pub mcp_servers: Vec<crate::mcp::McpServerConfig>,
    pub mcp_tools: Vec<McpTool>,
    pub redactor: Redactor,
    pub cancel: CancelFlag,
    pub options: RunOptions,
    /// Manager delegation count in the current run (repair cycles).
    pub delegations: usize,
    /// Active task workspace (set once the first coder task starts).
    pub workspace: Option<WorkspaceInfo>,
    pub baseline: Option<Baseline>,
}

impl Orchestrator {
    /// Build an orchestrator for `session` in `project_root`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paths: HarnessPaths,
        env: &crate::toml::EnvLookup,
        config: Config,
        store: SessionStore,
        session: u32,
        project_root: PathBuf,
        mode: PermissionMode,
        redactor: Redactor,
        options: RunOptions,
    ) -> Result<Orchestrator> {
        let mcp_servers = crate::mcp::load_servers(&paths, env).unwrap_or_default();
        let mcp_tools = if mcp_servers.is_empty() {
            Vec::new()
        } else {
            let (tools, _errs) = crate::mcp::discover_all(&mcp_servers, None);
            tools
        };
        let mut checks_list = config.checks.clone();
        // Project-local harness.toml checks override harness-level defaults.
        if let Ok(project_checks) = checks::load_project_checks(&project_root, env) {
            for pc in project_checks {
                if let Some(existing) = checks_list.iter_mut().find(|c| c.name == pc.name) {
                    *existing = pc;
                } else {
                    checks_list.push(pc);
                }
            }
        }
        let mut policy = Policy::new(PolicyContext {
            role: Role::Coder,
            mode,
            session,
            project_root: project_root.clone(),
            workspace_root: None,
            has_task_workspace: false,
        });
        // Wire `[permissions]` from config.toml into the runtime gate.
        policy.destructive_git_policy = config.permissions.destructive_git_policy.clone();
        policy.allow_workspace_writes = config.permissions.allow_workspace_writes;
        policy.allow_configured_checks = config.permissions.allow_configured_checks;
        policy.allow_readonly_shell = config.permissions.allow_readonly_shell;
        let exec = ExecContext {
            project_root: project_root.clone(),
            workspace: None,
            baseline: None,
            checks: checks_list,
        };
        Ok(Orchestrator {
            paths,
            config,
            store,
            session,
            project_root,
            mode,
            policy,
            exec,
            mcp_servers,
            mcp_tools,
            redactor,
            cancel: CancelFlag::new(),
            options,
            delegations: 0,
            workspace: None,
            baseline: None,
        })
    }

    /// Attach session-local approvals (`A`) to the policy.
    pub fn load_approvals(&mut self) -> Result<()> {
        self.policy = self.policy.clone().with_session_store(self.store.clone())?;
        self.policy.ctx.mode = self.mode;
        Ok(())
    }

    fn set_role_context(&mut self, role: Role) {
        self.policy.ctx.role = role;
        self.policy.ctx.mode = self.mode;
        self.policy.ctx.project_root = self.project_root.clone();
        let ws = self
            .workspace
            .as_ref()
            .map(|w| PathBuf::from(&w.work_dir));
        self.policy.ctx.workspace_root = ws.clone().or_else(|| Some(self.project_root.clone()));
        self.policy.ctx.has_task_workspace = self.workspace.is_some();
        self.exec.workspace = self.workspace.clone();
        self.exec.baseline = self.baseline.clone();
        self.exec.project_root = self.project_root.clone();
    }

    /// Ensure a task workspace exists for `task` (create if missing, reuse if
    /// present). Records it in the session meta and event log.
    pub fn ensure_workspace(&mut self, task: &str, ui: &mut dyn Ui) -> Result<WorkspaceInfo> {
        let dir = workspace::task_dir(&self.paths, self.session, task);
        if dir.join(workspace::WORKSPACE_FILE).is_file() {
            let info = workspace::read_workspace_info(&dir)?;
            let baseline = workspace::read_baseline(&dir)?;
            self.store.record_workspace(self.session, &dir)?;
            self.store.set_baseline(self.session, baseline.to_json())?;
            self.workspace = Some(info.clone());
            self.baseline = Some(baseline);
            return Ok(info);
        }
        let outcome = workspace::create_workspace(
            &self.paths,
            self.session,
            task,
            &self.project_root,
            self.config.limits.non_git_max_bytes,
            self.config.limits.non_git_max_files,
        )?;
        match outcome {
            CreateOutcome::Created(info) => {
                let baseline = workspace::read_baseline(&dir)?;
                self.store.record_workspace(self.session, &dir)?;
                self.store.set_baseline(self.session, baseline.to_json())?;
                agent::emit(
                    &self.store,
                    ui,
                    self.session,
                    "workspace_created",
                    Json::obj(vec![
                        ("task", Json::str(&info.task)),
                        ("kind", Json::str(info.kind.key())),
                        ("work_dir", Json::str(&info.work_dir)),
                    ]),
                );
                self.workspace = Some(info.clone());
                self.baseline = Some(baseline);
                Ok(info)
            }
            CreateOutcome::TooLarge {
                bytes,
                files,
                max_bytes,
                max_files,
            } => Err(HarnessError::other(format!(
                "refusing to auto-copy this non-Git project: {} bytes / {} files exceeds the limit ({} bytes / {} files); opt into in-place mode with `harness workspace create --session {} --task {} --in-place` or abort",
                bytes, files, max_bytes, max_files, self.session, task
            ))),
        }
    }

    // -----------------------------------------------------------------------
    // Generic agent loop
    // -----------------------------------------------------------------------

    /// Run one agent loop for `role` starting from `messages`.
    ///
    /// Returns the final assistant message. For the Manager role,
    /// `delegate_coder` calls are executed by [`Orchestrator::delegate_to_coder`].
    pub fn run_agent_loop(
        &mut self,
        role: Role,
        mut messages: Vec<ChatMessage>,
        ui: &mut dyn Ui,
    ) -> Result<String> {
        let agent_cfg = self.config.agent(role).clone();
        if !agent_cfg.effective_enabled() {
            return Err(HarnessError::other(format!(
                "agent '{}' is not configured or disabled (set agents.{}.base_url and model in {})",
                role.key(),
                role.key(),
                self.paths.config_file().display()
            )));
        }
        let client = ModelClient::from_agent(&agent_cfg).ok_or_else(|| {
            HarnessError::other(format!("agent '{}' has no usable model configuration", role.key()))
        })?;
        let tools = effective_tool_defs(role, &agent_cfg.tool_allowlist, &self.mcp_tools);
        let retry = RetryPolicy::default();
        let mut final_text = String::new();

        for turn in 0..self.options.max_turns.max(1) {
            if self.cancel.is_cancelled() {
                final_text.push_str("\n(cancelled)");
                return Ok(final_text);
            }
            let req = build_request(&agent_cfg, messages.clone(), tools.clone())?;
            let resp = match call_model(role, &client, &req, &retry, &self.cancel, ui) {
                ModelOutcome::Ok(r) => r,
                ModelOutcome::Cancelled => {
                    final_text.push_str("\n(cancelled)");
                    return Ok(final_text);
                }
                ModelOutcome::Failed(e) => {
                    return Err(HarnessError::other(format!(
                        "model call failed for role '{}': {e}",
                        role.key()
                    )))
                }
            };
            let content = resp.content.clone();
            let tool_calls = resp.tool_calls.clone();
            if !content.trim().is_empty() {
                final_text = content.clone();
            }
            if self.cancel.is_cancelled() {
                final_text.push_str("\n(cancelled)");
                return Ok(final_text);
            }
            if resp.was_truncated() {
                agent::emit(
                    &self.store,
                    ui,
                    self.session,
                    "assistant_truncated",
                    Json::obj(vec![("role", Json::str(role.key()))]),
                );
            }
            if tool_calls.is_empty() {
                agent::emit(
                    &self.store,
                    ui,
                    self.session,
                    "assistant_message",
                    Json::obj(vec![
                        ("role", Json::str(role.key())),
                        ("chars", Json::uint(content.chars().count())),
                        ("turns", Json::uint(turn + 1)),
                    ]),
                );
                return Ok(final_text);
            }
            // Record the assistant message with its tool calls, then execute.
            messages.push(ChatMessage {
                role: "assistant".into(),
                content: content.clone(),
                tool_calls: tool_calls.clone(),
                tool_call_id: None,
                tool_name: None,
            });
            for call in &tool_calls {
                if self.cancel.is_cancelled() {
                    final_text.push_str("\n(cancelled)");
                    return Ok(final_text);
                }
                let outcome = if role == Role::Manager && call.name == "delegate_coder" {
                    self.delegate_to_coder(call, ui)?
                } else {
                    self.execute_one_tool(role, call, ui)?
                };
                messages.push(ChatMessage::tool_result(call, outcome.content));
            }
        }
        agent::emit(
            &self.store,
            ui,
            self.session,
            "turn_cap_reached",
            Json::obj(vec![
                ("role", Json::str(role.key())),
                ("max_turns", Json::uint(self.options.max_turns)),
            ]),
        );
        Ok(format!(
            "{final_text}\n(turn cap reached after {} turns)",
            self.options.max_turns
        ))
    }

    fn execute_one_tool(
        &mut self,
        role: Role,
        call: &crate::client::ToolCall,
        ui: &mut dyn Ui,
    ) -> Result<ToolOutcome> {
        self.set_role_context(role);
        // Disjoint field borrows: policy (mut), exec (ref), store, mcp data.
        execute_tool_call(
            role,
            call,
            &mut self.policy,
            &self.exec,
            &self.store,
            self.session,
            &self.mcp_servers,
            &self.mcp_tools,
            &self.cancel,
            ui,
            None,
        )
    }

    /// Build role messages: system prompt (assembled instructions) + user text.
    pub fn role_messages(&self, role: Role, user: String) -> Result<Vec<ChatMessage>> {
        let ins = roles::load_role_instructions(&self.paths, role, &self.project_root)?;
        Ok(vec![
            ChatMessage::system(ins.system_prompt()),
            ChatMessage::user(user),
        ])
    }

    // -----------------------------------------------------------------------
    // Planner
    // -----------------------------------------------------------------------

    /// Run the Planner on `goal`. `write_plan` writes only under `Plans/`.
    pub fn run_planner(&mut self, goal: &str, ui: &mut dyn Ui) -> Result<PlanOutcome> {
        self.set_role_context(Role::Planner);
        let plans_dir = self.project_root.join("Plans");
        let before = snapshot_tree(&plans_dir);
        let messages = self.role_messages(Role::Planner, goal.to_string())?;
        let message = self.run_agent_loop(Role::Planner, messages, ui)?;
        let after = snapshot_tree(&plans_dir);
        let written: Vec<String> = after
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(*v))
            .map(|(k, _)| format!("Plans/{k}"))
            .collect();
        self.store.append_event(
            self.session,
            "planner_done",
            Json::obj(vec![
                ("goal", Json::str(&self.redactor.redact(goal))),
                (
                    "written",
                    Json::Arr(written.iter().map(Json::str).collect()),
                ),
            ]),
        )?;
        Ok(PlanOutcome { message, written })
    }

    // -----------------------------------------------------------------------
    // Manager → Coder
    // -----------------------------------------------------------------------

    /// Handle a `delegate_coder` tool call from the Manager.
    pub fn delegate_to_coder(
        &mut self,
        call: &crate::client::ToolCall,
        ui: &mut dyn Ui,
    ) -> Result<ToolOutcome> {
        let args = &call.arguments;
        let brief = args
            .get("brief")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if brief.is_empty() {
            return Ok(tool_msg_error("delegate_coder requires a non-empty 'brief'"));
        }
        let criteria = args
            .get("acceptance_criteria")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let task_name = args
            .get("task")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.options.task.clone());

        // Policy gate for delegation (role capability + mode).
        self.set_role_context(Role::Manager);
        let req = ToolCallRequest::builtin(Tool::DelegateCoder, args.clone());
        let decision = self.policy.check(&req);
        match &decision {
            crate::policy::Decision::Deny { class, reason } => {
                let msg = format!("DENIED ({}): {reason}", class.key());
                agent::emit(
                    &self.store,
                    ui,
                    self.session,
                    "tool_result",
                    Json::obj(vec![
                        ("role", Json::str("manager")),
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
            crate::policy::Decision::Ask { class, target_key, can_always } => {
                let answer = ui.approve(&agent::ApprovalPrompt {
                    role: Role::Manager,
                    tool: "delegate_coder".into(),
                    target: if task_name.is_empty() {
                        target_key.clone()
                    } else {
                        task_name.clone()
                    },
                    class: class.key(),
                    can_always: *can_always,
                });
                agent::emit(
                    &self.store,
                    ui,
                    self.session,
                    "approval",
                    Json::obj(vec![
                        ("role", Json::str("manager")),
                        ("tool", Json::str("delegate_coder")),
                        ("target", Json::str(&task_name)),
                        ("class", Json::str(class.key())),
                        ("answer", Json::str(match answer { Answer::Yes | Answer::YesOnce => "y", Answer::No => "n", Answer::Always => "a" })),
                    ]),
                );
                if answer == Answer::No {
                    let msg = "DENIED (user-denied): the user declined this delegation";
                    return Ok(ToolOutcome {
                        content: msg.to_string(),
                        detail: Json::obj(vec![("denied", Json::bool(true))]),
                        ok: false,
                        denied: true,
                    });
                }
            }
            crate::policy::Decision::Allow => {}
        }

        // Repair-cycle cap (max_repair_cycles): delegation #1 is the first
        // attempt; each further delegation counts as a repair cycle.
        let cap = self.config.limits.max_repair_cycles as usize;
        if self.delegations >= 1 + cap {
            let msg = format!(
                "ERROR: repair cycle cap reached (max_repair_cycles = {cap}); no further Coder attempts are allowed. Report the task as blocked with the evidence you have."
            );
            agent::emit(
                &self.store,
                ui,
                self.session,
                "repair_cap_reached",
                Json::obj(vec![
                    ("delegations", Json::uint(self.delegations)),
                    ("max_repair_cycles", Json::uint(cap)),
                ]),
            );
            return Ok(ToolOutcome {
                content: msg,
                detail: Json::obj(vec![("cap_reached", Json::bool(true))]),
                ok: false,
                denied: false,
            });
        }
        self.delegations += 1;
        let delegation_no = self.delegations;

        agent::emit(
            &self.store,
            ui,
            self.session,
            "tool_call",
            Json::obj(vec![
                ("role", Json::str("manager")),
                ("tool", Json::str("delegate_coder")),
                ("args", Json::str(args.to_string_compact())),
            ]),
        );
        agent::emit(
            &self.store,
            ui,
            self.session,
            "delegation",
            Json::obj(vec![
                ("n", Json::uint(delegation_no)),
                ("task", Json::str(&task_name)),
                ("brief", Json::str(agent::truncate_for_event(&brief))),
                (
                    "acceptance_criteria",
                    Json::str(agent::truncate_for_event(&criteria)),
                ),
            ]),
        );

        // Ensure the task workspace exists and is attached.
        let info = self.ensure_workspace(&task_name, ui)?;

        // Compose the Coder's user message: the brief and criteria verbatim.
        let mut coder_prompt = String::new();
        coder_prompt.push_str(&format!("# Task: {}\n\n", task_name));
        coder_prompt.push_str("## Brief (from the Manager)\n");
        coder_prompt.push_str(&brief);
        coder_prompt.push('\n');
        if !criteria.is_empty() {
            coder_prompt.push_str("\n## Acceptance criteria\n");
            coder_prompt.push_str(&criteria);
            coder_prompt.push('\n');
        }
        coder_prompt.push_str(&format!(
            "\nWork inside the task workspace: {}\nThe user's original project directory is not writable from here.\n",
            info.work_dir
        ));
        if !self.exec.checks.is_empty() {
            let names: Vec<String> = self
                .exec
                .checks
                .iter()
                .map(|c| format!("{} (`{}`)", c.name, c.command.join(" ")))
                .collect();
            coder_prompt.push_str(&format!(
                "\nConfigured checks you can run with `run_check`: {}\n",
                names.join(", ")
            ));
        }
        self.store.append_event(
            self.session,
            "coder_start",
            Json::obj(vec![
                ("n", Json::uint(delegation_no)),
                ("task", Json::str(&task_name)),
                ("workspace", Json::str(&info.work_dir)),
            ]),
        )?;

        // Run the Coder loop in the workspace.
        let coder_messages = self.role_messages(Role::Coder, coder_prompt)?;
        let coder_final = self.run_agent_loop(Role::Coder, coder_messages, ui)?;

        // Collect verifier evidence in the workspace: diff summary + checks.
        let evidence = self.collect_evidence(&info, ui)?;

        // Compose the delegate_coder tool result for the Manager.
        let mut result = String::new();
        result.push_str("## Coder report\n");
        result.push_str(coder_final.trim());
        result.push_str("\n\n");
        result.push_str(&evidence.text);
        agent::emit(
            &self.store,
            ui,
            self.session,
            "coder_done",
            Json::obj(vec![
                ("n", Json::uint(delegation_no)),
                ("task", Json::str(&task_name)),
                ("ok", Json::bool(evidence.all_checks_passed())),
                ("checks", Json::Arr(evidence.checks.iter().map(|c| c.to_json()).collect())),
                ("diff", evidence.diff.clone().map(|d| d.to_json()).unwrap_or(Json::Null)),
            ]),
        );

        Ok(ToolOutcome {
            content: result,
            detail: Json::obj(vec![
                ("delegation", Json::uint(delegation_no)),
                ("task", Json::str(&task_name)),
                ("checks", Json::Arr(evidence.checks.iter().map(|c| c.to_json()).collect())),
            ]),
            ok: true,
            denied: false,
        })
    }

    /// Collect verification evidence in the workspace: diff + all configured
    /// checks (only checks defined in `harness.toml` / config).
    fn collect_evidence(&mut self, info: &WorkspaceInfo, ui: &mut dyn Ui) -> Result<Evidence> {
        let baseline = self
            .baseline
            .clone()
            .unwrap_or_else(|| workspace::read_baseline(std::path::Path::new(&info.task_dir)).unwrap_or_else(|_| Baseline {
                project_root: info.project_root.clone(),
                head_commit: info.head_commit.clone(),
                files: Default::default(),
                untracked: Default::default(),
                created_at: 0,
            }));
        let diff = checks::verify_diff(info, &baseline, checks::DEFAULT_DIFF_LINES).ok();
        let work_dir = PathBuf::from(&info.work_dir);
        let mut check_results = Vec::new();
        for c in self.exec.checks.clone() {
            if self.cancel.is_cancelled() {
                break;
            }
            agent::emit(
                &self.store,
                ui,
                self.session,
                "check_start",
                Json::obj(vec![
                    ("name", Json::str(&c.name)),
                    ("command", Json::Arr(c.command.iter().map(Json::str).collect())),
                ]),
            );
            let r = checks::run_check(&c, &work_dir, Some(&self.cancel));
            agent::emit(
                &self.store,
                ui,
                self.session,
                "check_result",
                r.to_json(),
            );
            check_results.push(r);
        }
        let mut text = String::new();
        text.push_str("## Verification evidence\n");
        match &diff {
            Some(d) => text.push_str(&d.to_text()),
            None => text.push_str("(diff unavailable)\n"),
        }
        if check_results.is_empty() {
            text.push_str("configured checks: none (diff-inspection only; report `unverified` if criteria need execution evidence)\n");
        } else {
            text.push_str("configured checks:\n");
            for r in &check_results {
                text.push_str(&format!("- {}\n", r.summary_line()));
                if !r.success() {
                    if !r.stdout_tail.trim().is_empty() {
                        text.push_str("  stdout tail:\n");
                        for line in r.stdout_tail.lines().rev().take(15).collect::<Vec<_>>().iter().rev() {
                            text.push_str(&format!("    {line}\n"));
                        }
                    }
                    if !r.stderr_tail.trim().is_empty() {
                        text.push_str("  stderr tail:\n");
                        for line in r.stderr_tail.lines().rev().take(15).collect::<Vec<_>>().iter().rev() {
                            text.push_str(&format!("    {line}\n"));
                        }
                    }
                }
            }
        }
        Ok(Evidence {
            text,
            diff,
            checks: check_results,
        })
    }

    /// Run the Manager on `goal` (delegating to the Coder as needed).
    pub fn solve(
        &mut self,
        goal: &str,
        ui: &mut dyn Ui,
    ) -> Result<SolveOutcome> {
        self.set_role_context(Role::Manager);
        let user = format!(
            "{}\n\nProject root: {}\nTask workspace name: {}\nConfigured checks: {}",
            goal,
            self.project_root.display(),
            self.options.task,
            if self.exec.checks.is_empty() {
                "none (diff-inspection only)".to_string()
            } else {
                self.exec
                    .checks
                    .iter()
                    .map(|c| c.name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
        let messages = self.role_messages(Role::Manager, user)?;
        let message = self.run_agent_loop(Role::Manager, messages, ui)?;
        let status = infer_status(&message);
        self.store.append_event(
            self.session,
            "solve_done",
            Json::obj(vec![
                ("status", Json::str(&status)),
                ("delegations", Json::uint(self.delegations)),
                ("message", Json::str(agent::truncate_for_event(&message))),
            ]),
        )?;
        // Keep session meta status in sync.
        if let Ok(mut meta) = self.store.load_meta(self.session) {
            meta.status = status.clone();
            let _ = self.store.write_meta(&meta);
        }
        Ok(SolveOutcome {
            status,
            message,
            delegations: self.delegations,
            task: self
                .workspace
                .as_ref()
                .map(|w| w.task.clone())
                .unwrap_or_else(|| self.options.task.clone()),
            work_dir: self
                .workspace
                .as_ref()
                .map(|w| w.work_dir.clone())
                .unwrap_or_default(),
            promoted: Vec::new(),
            conflicts: Vec::new(),
        })
    }

    /// Run one Coder task directly (no Manager), e.g. `harness coder "<brief>"`.
    pub fn run_coder_task(
        &mut self,
        brief: &str,
        ui: &mut dyn Ui,
    ) -> Result<SolveOutcome> {
        let info = self.ensure_workspace(&self.options.task.clone(), ui)?;
        self.set_role_context(Role::Coder);
        let prompt = format!(
            "# Task: {}\n\n{}\n\nWork inside the task workspace: {}\n",
            info.task, brief, info.work_dir
        );
        let messages = self.role_messages(Role::Coder, prompt)?;
        let message = self.run_agent_loop(Role::Coder, messages, ui)?;
        let evidence = self.collect_evidence(&info, ui)?;
        let status = infer_status(&message);
        Ok(SolveOutcome {
            status,
            message: format!("{}\n\n{}", message.trim(), evidence.text),
            delegations: 0,
            task: info.task.clone(),
            work_dir: info.work_dir.clone(),
            promoted: Vec::new(),
            conflicts: Vec::new(),
        })
    }

    /// Promote task changes into the project according to the permission mode
    /// (build plan §4.7).
    ///
    /// - **Auto approval** + `permissions.auto_promote` → apply the verified
    ///   diff automatically (conflicts are never clobbered; they are listed
    ///   for the caller to prompt about).
    /// - **Ask first / Non-destructive** → ask per file `y/N/a` via `ui`.
    pub fn promote_after_solve(
        &mut self,
        ui: &mut dyn Ui,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let Some(info) = self.workspace.clone() else {
            return Ok((Vec::new(), Vec::new()));
        };
        if info.kind == workspace::WorkspaceKind::InPlace {
            return Ok((Vec::new(), Vec::new()));
        }
        let task_dir = PathBuf::from(&info.task_dir);
        let baseline = workspace::read_baseline(&task_dir)?;
        let plan = workspace::plan_promotion(&info, &baseline)?;
        if plan.changes.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        agent::emit(
            &self.store,
            ui,
            self.session,
            "promotion_plan",
            Json::obj(vec![
                ("task", Json::str(&info.task)),
                (
                    "changes",
                    Json::Arr(plan.changes.iter().map(|c| Json::str(&c.path)).collect()),
                ),
                (
                    "conflicts",
                    Json::Arr(plan.conflicts.iter().map(Json::str).collect()),
                ),
            ]),
        );

        let auto = self.mode == PermissionMode::Auto && self.config.permissions.auto_promote;
        let mut selected: Vec<String> = Vec::new();
        if auto {
            selected = plan
                .changes
                .iter()
                .map(|c| c.path.clone())
                .filter(|p| !plan.conflicts.contains(p))
                .collect();
        } else {
            for c in &plan.changes {
                let is_conflict = plan.conflicts.contains(&c.path);
                let answer = ui.approve(&agent::ApprovalPrompt {
                    role: Role::Manager,
                    tool: "promote".into(),
                    target: c.path.clone(),
                    class: if is_conflict { "conflict" } else { "promotion" },
                    can_always: false,
                });
                agent::emit(
                    &self.store,
                    ui,
                    self.session,
                    "approval",
                    Json::obj(vec![
                        ("role", Json::str("harness")),
                        ("tool", Json::str("promote")),
                        ("target", Json::str(&c.path)),
                        (
                            "class",
                            Json::str(if is_conflict { "conflict" } else { "promotion" }),
                        ),
                        (
                            "answer",
                            Json::str(match answer {
                                Answer::Yes | Answer::YesOnce | Answer::Always => "y",
                                Answer::No => "n",
                            }),
                        ),
                    ]),
                );
                // Conflicts are never clobbered: even a "y" on a conflicted
                // file is refused (the user must resolve it manually).
                if is_conflict {
                    continue;
                }
                if matches!(answer, Answer::Yes | Answer::YesOnce | Answer::Always) {
                    selected.push(c.path.clone());
                }
            }
        }
        if selected.is_empty() {
            return Ok((Vec::new(), plan.conflicts.clone()));
        }
        let report = workspace::promote(&info, &baseline, &selected)?;
        if let Ok(updated) = workspace::read_baseline(&task_dir) {
            let _ = self.store.set_baseline(self.session, updated.to_json());
        }
        agent::emit(
            &self.store,
            ui,
            self.session,
            "promotion",
            Json::obj(vec![
                ("task", Json::str(&info.task)),
                (
                    "applied",
                    Json::Arr(report.applied.iter().map(Json::str).collect()),
                ),
                (
                    "skipped_conflicts",
                    Json::Arr(report.skipped_conflicts.iter().map(Json::str).collect()),
                ),
                (
                    "backup_dir",
                    Json::str(report.backup_dir.clone().unwrap_or_default()),
                ),
            ]),
        );
        Ok((report.applied, {
            let mut c = plan.conflicts.clone();
            for s in &report.skipped_conflicts {
                if !c.contains(s) {
                    c.push(s.clone());
                }
            }
            c
        }))
    }
}

fn tool_msg_error(msg: &str) -> ToolOutcome {
    ToolOutcome {
        content: format!("ERROR: {msg}"),
        detail: Json::obj(vec![("error", Json::bool(true))]),
        ok: false,
        denied: false,
    }
}

/// Evidence bundle collected after a Coder attempt.
#[derive(Debug, Clone)]
pub struct Evidence {
    pub text: String,
    pub diff: Option<checks::DiffEvidence>,
    pub checks: Vec<checks::CheckResult>,
}

impl Evidence {
    /// True when every configured check passed (an empty check list counts
    /// as "no execution evidence" → not a pass).
    pub fn all_checks_passed(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.success())
    }
}

/// Heuristic status inference from the Manager's final message.
pub fn infer_status(message: &str) -> String {
    let m = message.to_ascii_lowercase();
    if m.contains("blocked") {
        return "blocked".into();
    }
    if m.contains("unverified") || m.contains("partial") {
        return "partial".into();
    }
    if m.contains("awaiting") || m.contains("need more information") || m.contains("cannot proceed") {
        return "awaiting-input".into();
    }
    if m.contains("complete") || m.contains("done") || m.contains("accepted") || m.contains("pass") {
        return "complete".into();
    }
    "partial".into()
}

fn snapshot_tree(dir: &std::path::Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(dir) {
                if let Some(h) = workspace::content_hash(&p) {
                    out.insert(rel.to_string_lossy().replace('\\', "/"), h);
                }
            }
        }
    }
    out
}

/// Format a duration for the activity view.
pub fn format_secs(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

/// Current unix time (used by callers building events).
pub fn now() -> u64 {
    now_unix()
}
