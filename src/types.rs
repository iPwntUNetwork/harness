//! Core domain types: roles, tools, permission modes, protocols, messages.

use crate::error::{HarnessError, Result};
use std::fmt;
use std::str::FromStr;

/// The three agent roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Planner,
    Manager,
    Coder,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Planner, Role::Manager, Role::Coder];

    /// Lower-case config key / profile file stem (`planner` → `PLANNER.md`).
    pub fn key(self) -> &'static str {
        match self {
            Role::Planner => "planner",
            Role::Manager => "manager",
            Role::Coder => "coder",
        }
    }

    /// Profile file name under `~/.harness/profiles/`.
    pub fn profile_file(self) -> &'static str {
        match self {
            Role::Planner => "PLANNER.md",
            Role::Manager => "MANAGER.md",
            Role::Coder => "CODER.md",
        }
    }

    /// Whether `role` may spawn/delegate another role. Only Manager → Coder.
    pub fn can_delegate(self, to: Role) -> bool {
        matches!((self, to), (Role::Manager, Role::Coder))
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

impl FromStr for Role {
    type Err = HarnessError;
    fn from_str(s: &str) -> Result<Role> {
        match s.trim().to_ascii_lowercase().as_str() {
            "planner" => Ok(Role::Planner),
            "manager" => Ok(Role::Manager),
            "coder" => Ok(Role::Coder),
            other => Err(HarnessError::config(format!(
                "unknown role '{other}' (expected planner|manager|coder)"
            ))),
        }
    }
}

/// Built-in tool names recognised by the policy engine.
///
/// The permission model is defined in the build plan §6 (classification table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    // Shared read-only
    Read,
    Grep,
    Glob,
    // Workspace writes
    Write,
    Edit,
    // Shell
    Bash,
    // Configured checks (project harness.toml)
    RunCheck,
    ListChecks,
    VerifyDiff,
    // Role-specific
    WritePlan,
    DelegateCoder,
    // Network
    Fetch,
}

impl Tool {
    pub const ALL: [Tool; 12] = [
        Tool::Read,
        Tool::Grep,
        Tool::Glob,
        Tool::Write,
        Tool::Edit,
        Tool::Bash,
        Tool::RunCheck,
        Tool::ListChecks,
        Tool::VerifyDiff,
        Tool::WritePlan,
        Tool::DelegateCoder,
        Tool::Fetch,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tool::Read => "read",
            Tool::Grep => "grep",
            Tool::Glob => "glob",
            Tool::Write => "write",
            Tool::Edit => "edit",
            Tool::Bash => "bash",
            Tool::RunCheck => "run_check",
            Tool::ListChecks => "list_checks",
            Tool::VerifyDiff => "verify_diff",
            Tool::WritePlan => "write_plan",
            Tool::DelegateCoder => "delegate_coder",
            Tool::Fetch => "fetch",
        }
    }

    /// Default allowlist for a role (build plan §6 / decision doc §C–E).
    pub fn default_allowlist(role: Role) -> &'static [Tool] {
        match role {
            Role::Planner => &[Tool::Read, Tool::Grep, Tool::Glob, Tool::WritePlan],
            Role::Manager => &[
                Tool::Read,
                Tool::Grep,
                Tool::Glob,
                Tool::VerifyDiff,
                Tool::RunCheck,
                Tool::ListChecks,
                Tool::DelegateCoder,
            ],
            Role::Coder => &[
                Tool::Read,
                Tool::Grep,
                Tool::Glob,
                Tool::Write,
                Tool::Edit,
                Tool::Bash,
                Tool::RunCheck,
                Tool::ListChecks,
                Tool::VerifyDiff,
            ],
        }
    }
}

impl fmt::Display for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Tool {
    type Err = HarnessError;
    fn from_str(s: &str) -> Result<Tool> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(Tool::Read),
            "grep" => Ok(Tool::Grep),
            "glob" => Ok(Tool::Glob),
            "write" => Ok(Tool::Write),
            "edit" => Ok(Tool::Edit),
            "bash" => Ok(Tool::Bash),
            "run_check" => Ok(Tool::RunCheck),
            "list_checks" => Ok(Tool::ListChecks),
            "verify_diff" => Ok(Tool::VerifyDiff),
            "write_plan" => Ok(Tool::WritePlan),
            "delegate_coder" => Ok(Tool::DelegateCoder),
            "fetch" => Ok(Tool::Fetch),
            other => Err(HarnessError::config(format!("unknown tool '{other}'"))),
        }
    }
}

/// Permission mode selected for a session (build plan §2 "Permission modes").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    /// No per-action prompts; role limits and hard boundaries still apply.
    Auto,
    /// Prompt before every edit/tool call.
    Ask,
    /// Auto for non-destructive; prompt for destructive or external actions.
    NonDestructive,
}

impl PermissionMode {
    pub fn key(self) -> &'static str {
        match self {
            PermissionMode::Auto => "auto",
            PermissionMode::Ask => "ask",
            PermissionMode::NonDestructive => "non-destructive",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

impl FromStr for PermissionMode {
    type Err = HarnessError;
    fn from_str(s: &str) -> Result<PermissionMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "auto-approval" | "auto_approval" => Ok(PermissionMode::Auto),
            "ask" | "ask-first" | "ask_first" => Ok(PermissionMode::Ask),
            "non-destructive" | "non_destructive" | "nondestructive" => {
                Ok(PermissionMode::NonDestructive)
            }
            other => Err(HarnessError::config(format!(
                "unknown permission mode '{other}' (expected auto|ask|non-destructive)"
            ))),
        }
    }
}

/// Wire protocol for an agent's endpoint.
///
/// Native is the default because only `/api/chat` honours `options.num_ctx`
/// (verified: see Plans/phase-0-decisions.md §A.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Native,
    OpenAi,
}

impl Protocol {
    pub fn key(self) -> &'static str {
        match self {
            Protocol::Native => "native",
            Protocol::OpenAi => "openai",
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

impl FromStr for Protocol {
    type Err = HarnessError;
    fn from_str(s: &str) -> Result<Protocol> {
        match s.trim().to_ascii_lowercase().as_str() {
            "native" | "ollama" | "api" => Ok(Protocol::Native),
            "openai" | "openai-compatible" | "openai_compatible" | "v1" => Ok(Protocol::OpenAi),
            other => Err(HarnessError::config(format!(
                "unknown protocol '{other}' (expected native|openai)"
            ))),
        }
    }
}

/// A chat message in the internal, protocol-neutral representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: String, // "system" | "user" | "assistant" | "tool"
    pub content: String,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Message {
            role: "system".into(),
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Message {
            role: "user".into(),
            content: content.into(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Message {
            role: "assistant".into(),
            content: content.into(),
        }
    }
}
