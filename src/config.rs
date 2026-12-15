//! Harness configuration: `~/.harness/config.toml`.
//!
//! Schema (all keys optional; defaults below):
//!
//! ```toml
//! [general]
//! protocol = "native"           # default protocol for agents that do not set one
//! default_mode = "ask"          # auto | ask | non-destructive
//! request_timeout_seconds = 600
//!
//! [permissions]
//! allow_workspace_writes = true          # non-destructive mode allows edits to the isolated task workspace
//! allow_configured_checks = true         # non-destructive mode allows `harness.toml` checks
//! allow_readonly_shell = true            # non-destructive mode allows read-only shell commands
//! auto_promote = true                    # Auto approval promotes verified diffs automatically (Option A)
//! destructive_git_policy = "deny"        # deny | ask  (reset/clean/stash/force-* etc.)
//!
//! [limits]
//! max_repair_cycles = 3                  # /goal + Manager repair loop
//! max_goal_minutes = 120                 # soft cap for /goal; 0 = unlimited
//! max_grind_seconds = 86400              # /grind hard ceiling (24 h)
//! non_git_max_bytes = 2147483648         # non-Git project copy cap (2 GB)
//! non_git_max_files = 50000
//!
//! [[checks]]                             # project-level checks live in <project>/harness.toml;
//! name = "build"                         # these are harness-level defaults (usually empty)
//! command = ["cargo", "build"]
//! timeout_seconds = 600
//!
//! [agents.planner]                       # planner | manager | coder
//! base_url = "https://host"              # required for an enabled agent
//! protocol = "native"                    # native | openai
//! model = "qwen3:30b"                    # required for an enabled agent
//! temperature = 0.4
//! context_limit = 16384                  # native: sent as options.num_ctx
//! max_output_tokens = 4096               # native: num_predict; openai: max_tokens
//! request_timeout_seconds = 600
//! api_key = "${HARNESS_API_KEY}"         # optional; values are redacted from all output
//! tool_allowlist = ["read", "grep", "glob", "write_plan"]   # defaults to the role's default allowlist
//! enabled = true                         # default: true when base_url and model are both set
//! ```
//!
//! Unknown keys are ignored (forward-compatible) but surfaced by
//! [`Config::warnings`].  `${VAR}` references are expanded with
//! [`crate::toml::expand_env`] (`strict`: unset without default is an error).

use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::toml::{expand_env, parse_toml, EnvLookup};
use crate::types::{PermissionMode, Protocol, Role, Tool};
use std::path::Path;

/// One configured verification check (argv form, no shell interpolation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub command: Vec<String>,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GeneralConfig {
    pub protocol: Protocol,
    pub default_mode: PermissionMode,
    pub request_timeout_seconds: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        GeneralConfig {
            protocol: Protocol::Native,
            default_mode: PermissionMode::Ask,
            request_timeout_seconds: 600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionsConfig {
    pub allow_workspace_writes: bool,
    pub allow_configured_checks: bool,
    pub allow_readonly_shell: bool,
    pub auto_promote: bool,
    /// Policy for destructive git operations in the workspace: "deny" (default) or "ask".
    pub destructive_git_policy: String,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        PermissionsConfig {
            allow_workspace_writes: true,
            allow_configured_checks: true,
            allow_readonly_shell: true,
            auto_promote: true,
            destructive_git_policy: "deny".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitsConfig {
    pub max_repair_cycles: u32,
    pub max_goal_minutes: u64,
    pub max_grind_seconds: u64,
    pub non_git_max_bytes: u64,
    pub non_git_max_files: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        LimitsConfig {
            max_repair_cycles: 3,
            max_goal_minutes: 120,
            max_grind_seconds: 86400,
            non_git_max_bytes: 2 * 1024 * 1024 * 1024,
            non_git_max_files: 50_000,
        }
    }
}

/// Per-agent configuration (Planner / Manager / Coder).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    pub base_url: Option<String>,
    pub protocol: Protocol,
    pub model: Option<String>,
    pub temperature: f64,
    pub context_limit: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub request_timeout_seconds: u64,
    /// API key value (already expanded); MUST NOT be logged or persisted raw.
    pub api_key: Option<String>,
    pub tool_allowlist: Vec<String>,
    pub enabled: bool,
}

impl AgentConfig {
    fn defaults_for(role: Role) -> AgentConfig {
        AgentConfig {
            base_url: None,
            protocol: Protocol::Native,
            model: None,
            temperature: match role {
                Role::Coder => 0.2,
                Role::Manager => 0.3,
                Role::Planner => 0.4,
            },
            context_limit: None,
            max_output_tokens: None,
            request_timeout_seconds: 600,
            api_key: None,
            tool_allowlist: Tool::default_allowlist(role)
                .iter()
                .map(|t| t.name().to_string())
                .collect(),
            // An agent without base_url+model is never enabled by default.
            enabled: false,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.base_url.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
            && self.model.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
    }

    pub fn effective_enabled(&self) -> bool {
        self.enabled && self.is_ready()
    }

    pub fn has_tool(&self, tool: &str) -> bool {
        self.tool_allowlist.iter().any(|t| t == tool)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub general: GeneralConfig,
    pub permissions: PermissionsConfig,
    pub limits: LimitsConfig,
    pub checks: Vec<Check>,
    pub planner: AgentConfig,
    pub manager: AgentConfig,
    pub coder: AgentConfig,
    /// Non-fatal parse notes (unknown keys, advisories).
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            general: GeneralConfig::default(),
            permissions: PermissionsConfig::default(),
            limits: LimitsConfig::default(),
            checks: Vec::new(),
            planner: AgentConfig::defaults_for(Role::Planner),
            manager: AgentConfig::defaults_for(Role::Manager),
            coder: AgentConfig::defaults_for(Role::Coder),
            warnings: Vec::new(),
        }
    }
}

impl Config {
    pub fn agent(&self, role: Role) -> &AgentConfig {
        match role {
            Role::Planner => &self.planner,
            Role::Manager => &self.manager,
            Role::Coder => &self.coder,
        }
    }

    pub fn agent_mut(&mut self, role: Role) -> &mut AgentConfig {
        match role {
            Role::Planner => &mut self.planner,
            Role::Manager => &mut self.manager,
            Role::Coder => &mut self.coder,
        }
    }

    /// Parse config text with env lookup (no filesystem access).
    pub fn parse_str(text: &str, env: &EnvLookup) -> Result<Config> {
        let raw = parse_toml(text)?;
        let expanded = expand_env(&raw, env, false)?;
        Config::from_json(&expanded)
    }

    /// Load `~/.harness/config.toml`.  Missing file → defaults.
    /// `.env` entries (already loaded by the caller) take precedence over
    /// the process environment via [`EnvLookup`].
    pub fn load(path: &Path, env: &EnvLookup) -> Result<Config> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(HarnessError::io(format!("read {}", path.display()), e)),
        };
        Config::parse_str(&text, env)
    }

    fn from_json(root: &Json) -> Result<Config> {
        if !matches!(root, Json::Obj(_)) {
            return Err(HarnessError::config("config root must be a table"));
        }
        let mut cfg = Config::default();
        let mut warnings = Vec::new();

        // ---- [general] ----
        if let Some(g) = root.get("general") {
            let g = expect_table(g, "general")?;
            for (k, v) in g {
                match k.as_str() {
                    "protocol" => {
                        cfg.general.protocol = parse_protocol(v, "general.protocol")?;
                    }
                    "default_mode" => {
                        cfg.general.default_mode = parse_mode(v, "general.default_mode")?;
                    }
                    "request_timeout_seconds" => {
                        cfg.general.request_timeout_seconds =
                            expect_u64(v, "general.request_timeout_seconds")?;
                    }
                    other => warnings.push(format!("unknown config key general.{other}")),
                }
            }
        }
        let default_protocol = cfg.general.protocol;

        // ---- [permissions] ----
        if let Some(p) = root.get("permissions") {
            let p = expect_table(p, "permissions")?;
            for (k, v) in p {
                match k.as_str() {
                    "allow_workspace_writes" => {
                        cfg.permissions.allow_workspace_writes =
                            expect_bool(v, "permissions.allow_workspace_writes")?
                    }
                    "allow_configured_checks" => {
                        cfg.permissions.allow_configured_checks =
                            expect_bool(v, "permissions.allow_configured_checks")?
                    }
                    "allow_readonly_shell" => {
                        cfg.permissions.allow_readonly_shell =
                            expect_bool(v, "permissions.allow_readonly_shell")?
                    }
                    "auto_promote" => {
                        cfg.permissions.auto_promote =
                            expect_bool(v, "permissions.auto_promote")?
                    }
                    "destructive_git_policy" => {
                        let s = expect_str(v, "permissions.destructive_git_policy")?;
                        if s != "deny" && s != "ask" {
                            return Err(HarnessError::config(format!(
                                "permissions.destructive_git_policy must be \"deny\" or \"ask\", got \"{s}\""
                            )));
                        }
                        cfg.permissions.destructive_git_policy = s;
                    }
                    other => warnings.push(format!("unknown config key permissions.{other}")),
                }
            }
        }

        // ---- [limits] ----
        if let Some(l) = root.get("limits") {
            let l = expect_table(l, "limits")?;
            for (k, v) in l {
                match k.as_str() {
                    "max_repair_cycles" => {
                        cfg.limits.max_repair_cycles =
                            expect_u64(v, "limits.max_repair_cycles")? as u32
                    }
                    "max_goal_minutes" => {
                        cfg.limits.max_goal_minutes = expect_u64(v, "limits.max_goal_minutes")?
                    }
                    "max_grind_seconds" => {
                        cfg.limits.max_grind_seconds = expect_u64(v, "limits.max_grind_seconds")?
                    }
                    "non_git_max_bytes" => {
                        cfg.limits.non_git_max_bytes = expect_u64(v, "limits.non_git_max_bytes")?
                    }
                    "non_git_max_files" => {
                        cfg.limits.non_git_max_files = expect_u64(v, "limits.non_git_max_files")?
                    }
                    other => warnings.push(format!("unknown config key limits.{other}")),
                }
            }
        }

        // ---- [[checks]] ----
        if let Some(c) = root.get("checks") {
            let items = c
                .as_arr()
                .ok_or_else(|| HarnessError::config("checks must be an array of tables"))?;
            for (i, item) in items.iter().enumerate() {
                cfg.checks.push(parse_check(item, &format!("checks[{i}]"))?);
            }
        }

        // ---- [agents.<role>] ----
        if let Some(a) = root.get("agents") {
            let a = expect_table(a, "agents")?;
            for (role_key, role_value) in a {
                let role: Role = role_key.parse().map_err(|_| {
                    HarnessError::config(format!(
                        "unknown agent '{role_key}' under [agents] (expected planner|manager|coder)"
                    ))
                })?;
                let table = expect_table(role_value, &format!("agents.{role_key}"))?;
                let default_timeout = cfg.general.request_timeout_seconds;
                let agent = cfg.agent_mut(role);
                // Role defaults for temperature etc. already set.
                let mut saw_protocol = false;
                let mut saw_enabled = false;
                let mut saw_timeout = false;
                for (k, v) in table {
                    let path = format!("agents.{role_key}.{k}");
                    match k.as_str() {
                        "base_url" => agent.base_url = Some(expect_str(v, &path)?),
                        "protocol" => {
                            agent.protocol = parse_protocol(v, &path)?;
                            saw_protocol = true;
                        }
                        "model" => agent.model = Some(expect_str(v, &path)?),
                        "temperature" => agent.temperature = expect_f64(v, &path)?,
                        "context_limit" => {
                            agent.context_limit = Some(expect_u64(v, &path)?);
                        }
                        "max_output_tokens" => {
                            agent.max_output_tokens = Some(expect_u64(v, &path)?);
                        }
                        "request_timeout_seconds" => {
                            agent.request_timeout_seconds = expect_u64(v, &path)?;
                            saw_timeout = true;
                        }
                        "api_key" => {
                            let s = expect_str(v, &path)?;
                            agent.api_key = if s.is_empty() { None } else { Some(s) };
                        }
                        "enabled" => {
                            agent.enabled = expect_bool(v, &path)?;
                            saw_enabled = true;
                        }
                        "tool_allowlist" => {
                            let arr = v.as_arr().ok_or_else(|| {
                                HarnessError::config(format!("{path} must be an array of tool names"))
                            })?;
                            let mut tools = Vec::with_capacity(arr.len());
                            for (i, t) in arr.iter().enumerate() {
                                let name = t.as_str().ok_or_else(|| {
                                    HarnessError::config(format!(
                                        "{path}[{i}] must be a string tool name"
                                    ))
                                })?;
                                // Validate the tool name is known.
                                let parsed: Tool = name.parse().map_err(|_| {
                                    HarnessError::config(format!(
                                        "{path}[{i}]: unknown tool '{name}'"
                                    ))
                                })?;
                                tools.push(parsed.name().to_string());
                            }
                            agent.tool_allowlist = tools;
                        }
                        other => warnings.push(format!("unknown config key agents.{role_key}.{other}")),
                    }
                }
                if !saw_protocol {
                    agent.protocol = default_protocol;
                }
                if !saw_timeout {
                    agent.request_timeout_seconds = default_timeout;
                }
                if !saw_enabled {
                    // Explicitly partial config is disabled, with a warning so
                    // a forgotten `model` does not fail silently.
                    if !agent.is_ready() && (agent.base_url.is_some() || agent.model.is_some()) {
                        warnings.push(format!(
                            "agents.{role_key}: partially configured (base_url and model are both required) — agent disabled"
                        ));
                    }
                    agent.enabled = agent.is_ready();
                }
                if agent.context_limit.is_some()
                    && agent.protocol == Protocol::OpenAi
                    && agent.effective_enabled()
                {
                    warnings.push(format!(
                        "agents.{role_key}: context_limit is advisory with protocol = \"openai\" \
                         (only the native /api/chat surface honours options.num_ctx)"
                    ));
                }
            }
        }

        // Validation: an enabled agent must be fully configured.
        for role in Role::ALL {
            let a = cfg.agent(role);
            if a.enabled && !a.is_ready() {
                return Err(HarnessError::config(format!(
                    "agents.{}: enabled agent requires both base_url and model",
                    role.key()
                )));
            }
        }

        cfg.warnings = warnings;
        Ok(cfg)
    }
}

/// Parse one `[[checks]]` entry.
pub fn parse_check(item: &Json, path: &str) -> Result<Check> {
    let table = expect_table(item, path)?;
    let mut name: Option<String> = None;
    let mut command: Option<Vec<String>> = None;
    let mut timeout_seconds: u64 = 600;
    for (k, v) in table {
        match k.as_str() {
            "name" => name = Some(expect_str(v, &format!("{path}.name"))?),
            "command" => {
                let arr = v.as_arr().ok_or_else(|| {
                    HarnessError::config(format!("{path}.command must be an array of strings"))
                })?;
                if arr.is_empty() {
                    return Err(HarnessError::config(format!(
                        "{path}.command must not be empty"
                    )));
                }
                let mut argv = Vec::with_capacity(arr.len());
                for (i, a) in arr.iter().enumerate() {
                    argv.push(
                        a.as_str()
                            .ok_or_else(|| {
                                HarnessError::config(format!(
                                    "{path}.command[{i}] must be a string"
                                ))
                            })?
                            .to_string(),
                    );
                }
                command = Some(argv);
            }
            "timeout_seconds" => {
                timeout_seconds = expect_u64(v, &format!("{path}.timeout_seconds"))?
            }
            other => {
                return Err(HarnessError::config(format!(
                    "{path}: unknown key '{other}'"
                )))
            }
        }
    }
    let name = name.ok_or_else(|| HarnessError::config(format!("{path}: missing 'name'")))?;
    if name.is_empty() {
        return Err(HarnessError::config(format!(
            "{path}: 'name' must not be empty"
        )));
    }
    let command =
        command.ok_or_else(|| HarnessError::config(format!("{path}: missing 'command'")))?;
    Ok(Check {
        name,
        command,
        timeout_seconds,
    })
}

fn expect_table<'a>(v: &'a Json, path: &str) -> Result<&'a [(String, Json)]> {
    v.as_obj()
        .ok_or_else(|| HarnessError::config(format!("{path} must be a table")))
}

fn expect_str(v: &Json, path: &str) -> Result<String> {
    v.as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| HarnessError::config(format!("{path} must be a string")))
}

fn expect_bool(v: &Json, path: &str) -> Result<bool> {
    v.as_bool()
        .ok_or_else(|| HarnessError::config(format!("{path} must be true or false")))
}

fn expect_f64(v: &Json, path: &str) -> Result<f64> {
    v.as_f64()
        .ok_or_else(|| HarnessError::config(format!("{path} must be a number")))
}

fn expect_u64(v: &Json, path: &str) -> Result<u64> {
    match v.as_f64() {
        Some(n) if n.is_finite() && n >= 0.0 => Ok(n as u64),
        _ => Err(HarnessError::config(format!(
            "{path} must be a non-negative number"
        ))),
    }
}

fn parse_protocol(v: &Json, path: &str) -> Result<Protocol> {
    let s = expect_str(v, path)?;
    s.parse()
        .map_err(|e: HarnessError| HarnessError::config(format!("{path}: {e}")))
}

fn parse_mode(v: &Json, path: &str) -> Result<PermissionMode> {
    let s = expect_str(v, path)?;
    s.parse()
        .map_err(|e: HarnessError| HarnessError::config(format!("{path}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(s: &str) -> Config {
        match Config::parse_str(s, &EnvLookup::from_pairs(&[])) {
            Ok(c) => c,
            Err(e) => panic!("config parse failed: {e}\n---\n{s}"),
        }
    }

    #[test]
    fn defaults_with_empty_input() {
        let c = parse_ok("");
        assert_eq!(c.general.protocol, Protocol::Native);
        assert_eq!(c.general.default_mode, PermissionMode::Ask);
        assert_eq!(c.limits.max_repair_cycles, 3);
        assert_eq!(c.limits.max_goal_minutes, 120);
        assert_eq!(c.limits.max_grind_seconds, 86400);
        assert_eq!(c.permissions.destructive_git_policy, "deny");
        assert!(c.permissions.auto_promote);
        assert_eq!(c.coder.temperature, 0.2);
        assert_eq!(c.manager.temperature, 0.3);
        assert_eq!(c.planner.temperature, 0.4);
        assert!(!c.coder.effective_enabled());
        assert_eq!(
            c.coder.tool_allowlist,
            vec!["read", "grep", "glob", "write", "edit", "bash", "run_check", "list_checks", "verify_diff"]
        );
        assert!(c.manager.has_tool("delegate_coder"));
        assert!(!c.manager.has_tool("write"));
        assert!(c.planner.has_tool("write_plan"));
        assert!(!c.planner.has_tool("bash"));
    }

    #[test]
    fn full_agent_config() {
        let env = EnvLookup::from_pairs(&[("MY_KEY".into(), "key-0123456789".into())]);
        let c = Config::parse_str(
            r#"
[general]
default_mode = "non-destructive"

[limits]
max_repair_cycles = 5

[agents.coder]
base_url = "https://ruths.tailbc8eba.ts.net"
model = "qwen3-coder:30b"
temperature = 0.15
context_limit = 32768
max_output_tokens = 4096
api_key = "${MY_KEY}"
tool_allowlist = ["read", "write", "bash"]
"#,
            &env,
        )
        .unwrap();
        assert_eq!(c.general.default_mode, PermissionMode::NonDestructive);
        assert_eq!(c.limits.max_repair_cycles, 5);
        let coder = &c.coder;
        assert!(coder.effective_enabled());
        assert_eq!(coder.base_url.as_deref(), Some("https://ruths.tailbc8eba.ts.net"));
        assert_eq!(coder.model.as_deref(), Some("qwen3-coder:30b"));
        assert_eq!(coder.protocol, Protocol::Native); // inherited from general default
        assert_eq!(coder.temperature, 0.15);
        assert_eq!(coder.context_limit, Some(32768));
        assert_eq!(coder.api_key.as_deref(), Some("key-0123456789"));
        assert_eq!(coder.tool_allowlist, vec!["read", "write", "bash"]);
        // other agents unaffected and disabled
        assert!(!c.manager.effective_enabled());
        assert!(!c.planner.effective_enabled());
    }

    #[test]
    fn protocol_inheritance_and_override() {
        let c = parse_ok(
            r#"
[general]
protocol = "openai"

[agents.planner]
base_url = "https://x"
model = "m1"

[agents.coder]
base_url = "https://x"
model = "m2"
protocol = "native"
"#,
        );
        assert_eq!(c.planner.protocol, Protocol::OpenAi);
        assert_eq!(c.coder.protocol, Protocol::Native);
        assert!(c.planner.effective_enabled());
    }

    #[test]
    fn context_limit_openai_warning() {
        let c = parse_ok(
            r#"
[general]
protocol = "openai"

[agents.planner]
base_url = "https://x"
model = "m1"
context_limit = 8192
"#,
        );
        assert!(c
            .warnings
            .iter()
            .any(|w| w.contains("advisory") && w.contains("planner")));
    }

    #[test]
    fn enabled_without_url_is_error() {
        let e = Config::parse_str(
            r#"
[agents.coder]
enabled = true
"#,
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("coder") && e.contains("base_url"), "{e}");
    }

    #[test]
    fn missing_model_with_url_warns_and_disables() {
        let c = parse_ok("[agents.manager]\nbase_url = \"https://x\"\n");
        assert!(!c.manager.effective_enabled());
        assert!(
            c.warnings.iter().any(|w| w.contains("manager") && w.contains("partially")),
            "warnings: {:?}",
            c.warnings
        );
    }

    #[test]
    fn explicitly_enabled_partial_is_error() {
        let e = Config::parse_str(
            "[agents.manager]\nbase_url = \"https://x\"\nenabled = true\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("manager") && e.contains("base_url"), "{e}");
    }

    #[test]
    fn disabled_agent_can_be_partial() {
        let c = parse_ok("[agents.manager]\nenabled = false\n");
        assert!(!c.manager.effective_enabled());
    }

    #[test]
    fn checks_parse() {
        let c = parse_ok(
            r#"
[[checks]]
name = "build"
command = ["cargo", "build"]
timeout_seconds = 600

[[checks]]
name = "test"
command = ["cargo", "test"]
"#,
        );
        assert_eq!(c.checks.len(), 2);
        assert_eq!(c.checks[0].name, "build");
        assert_eq!(c.checks[0].command, vec!["cargo", "build"]);
        assert_eq!(c.checks[0].timeout_seconds, 600);
        assert_eq!(c.checks[1].timeout_seconds, 600); // default
    }

    #[test]
    fn check_validation_errors() {
        let e = Config::parse_str(
            "[[checks]]\nname = \"x\"\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("command"), "{e}");
        let e = Config::parse_str(
            "[[checks]]\nname = \"x\"\ncommand = []\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("empty"), "{e}");
        let e = Config::parse_str(
            "[[checks]]\nname = \"x\"\ncommand = [\"a\"]\nbogus = 1\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("bogus"), "{e}");
    }

    #[test]
    fn unknown_keys_become_warnings() {
        let c = parse_ok("[general]\nfuture_setting = 1\n");
        assert!(c.warnings.iter().any(|w| w.contains("general.future_setting")));
    }

    #[test]
    fn unknown_tool_is_error() {
        let e = Config::parse_str(
            "[agents.coder]\nbase_url = \"https://x\"\nmodel = \"m\"\ntool_allowlist = [\"hack\"]\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("hack"), "{e}");
    }

    #[test]
    fn env_expansion_failure_is_config_error() {
        let e = Config::parse_str(
            "[agents.coder]\nbase_url = \"https://x\"\nmodel = \"m\"\napi_key = \"${UNSET_VAR_XYZ}\"\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("UNSET_VAR_XYZ"), "{e}");
    }

    #[test]
    fn destructive_git_policy_validated() {
        let ok = parse_ok("[permissions]\ndestructive_git_policy = \"ask\"\n");
        assert_eq!(ok.permissions.destructive_git_policy, "ask");
        let e = Config::parse_str(
            "[permissions]\ndestructive_git_policy = \"allow\"\n",
            &EnvLookup::from_pairs(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("deny"), "{e}");
    }
}
