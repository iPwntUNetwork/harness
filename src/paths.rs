//! `~/.harness` layout and filesystem permissions helpers.
//!
//! Layout (build plan §3):
//! ```text
//! ~/.harness/
//!   config.toml
//!   .env                  (must be 0600/0400 — enforced on load)
//!   profiles/{MANAGER,CODER,PLANNER,AGENTS}.md
//!   Skills/<name>/SKILL.md
//!   mcp/servers.json
//!   sessions/<n>/{meta.json,events.jsonl,approvals.json}
//!   workspaces/<session>/<task>/
//!   locks/<hash>.lock
//! ```
//!
//! Override the root with `HARNESS_HOME` (used by tests; also handy for
//! running an isolated harness).

use crate::error::{HarnessError, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessPaths {
    pub root: PathBuf,
}

impl HarnessPaths {
    /// Standard location: `$HARNESS_HOME` or `~/.harness`.
    pub fn discover() -> Result<HarnessPaths> {
        if let Ok(home) = std::env::var("HARNESS_HOME") {
            if !home.trim().is_empty() {
                return Ok(HarnessPaths {
                    root: PathBuf::from(home),
                });
            }
        }
        let home = std::env::var("HOME")
            .map_err(|_| HarnessError::config("HOME is not set; cannot locate ~/.harness"))?;
        Ok(HarnessPaths {
            root: PathBuf::from(home).join(".harness"),
        })
    }

    pub fn at(root: impl Into<PathBuf>) -> HarnessPaths {
        HarnessPaths { root: root.into() }
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn env_file(&self) -> PathBuf {
        self.root.join(".env")
    }
    pub fn profiles_dir(&self) -> PathBuf {
        self.root.join("profiles")
    }
    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("Skills")
    }
    pub fn mcp_dir(&self) -> PathBuf {
        self.root.join("mcp")
    }
    pub fn mcp_servers_file(&self) -> PathBuf {
        self.mcp_dir().join("servers.json")
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }
    pub fn session_dir(&self, id: u32) -> PathBuf {
        self.sessions_dir().join(id.to_string())
    }
    pub fn session_meta_file(&self, id: u32) -> PathBuf {
        self.session_dir(id).join("meta.json")
    }
    pub fn session_events_file(&self, id: u32) -> PathBuf {
        self.session_dir(id).join("events.jsonl")
    }
    pub fn session_approvals_file(&self, id: u32) -> PathBuf {
        self.session_dir(id).join("approvals.json")
    }
    pub fn workspaces_dir(&self) -> PathBuf {
        self.root.join("workspaces")
    }
    pub fn session_workspaces_dir(&self, session: u32) -> PathBuf {
        self.workspaces_dir().join(session.to_string())
    }
    pub fn locks_dir(&self) -> PathBuf {
        self.root.join("locks")
    }
}

/// Best-effort mode for stat: returns `None` when the path does not exist.
pub fn file_mode(path: &Path) -> Option<u32> {
    fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777)
}

/// Ensure `dir` exists with mode `0o700`.
pub fn ensure_dir_private(dir: &Path) -> Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|e| HarnessError::io(format!("mkdir {}", dir.display()), e))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| HarnessError::io(format!("chmod {}", dir.display()), e))?;
    }
    Ok(())
}

/// Create the `~/.harness` tree. Idempotent; never overwrites files.
/// Returns the list of directories that were created.
pub fn init_layout(paths: &HarnessPaths) -> Result<Vec<PathBuf>> {
    let dirs = [
        paths.root.clone(),
        paths.profiles_dir(),
        paths.skills_dir(),
        paths.mcp_dir(),
        paths.sessions_dir(),
        paths.workspaces_dir(),
        paths.locks_dir(),
    ];
    let mut created = Vec::new();
    for d in &dirs {
        if !d.exists() {
            ensure_dir_private(d)?;
            created.push(d.clone());
        }
    }
    // Seed files only when missing.
    let config = paths.config_file();
    if !config.exists() {
        fs::write(&config, DEFAULT_CONFIG_TOML)
            .map_err(|e| HarnessError::io(format!("write {}", config.display()), e))?;
        set_mode(&config, 0o600)?;
        created.push(config);
    }
    let envf = paths.env_file();
    if !envf.exists() {
        fs::write(&envf, DEFAULT_ENV_TEXT)
            .map_err(|e| HarnessError::io(format!("write {}", envf.display()), e))?;
        set_mode(&envf, 0o600)?;
        created.push(envf);
    }
    let agents_md = paths.profiles_dir().join("AGENTS.md");
    if !agents_md.exists() {
        fs::write(&agents_md, DEFAULT_AGENTS_PROFILE)
            .map_err(|e| HarnessError::io(format!("write {}", agents_md.display()), e))?;
        set_mode(&agents_md, 0o600)?;
        created.push(agents_md);
    }
    for (file, text) in [
        ("PLANNER.md", DEFAULT_PLANNER_PROFILE),
        ("MANAGER.md", DEFAULT_MANAGER_PROFILE),
        ("CODER.md", DEFAULT_CODER_PROFILE),
    ] {
        let p = paths.profiles_dir().join(file);
        if !p.exists() {
            fs::write(&p, text)
                .map_err(|e| HarnessError::io(format!("write {}", p.display()), e))?;
            set_mode(&p, 0o600)?;
            created.push(p);
        }
    }
    Ok(created)
}

pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| HarnessError::io(format!("chmod {}", path.display()), e))
}

pub const DEFAULT_CONFIG_TOML: &str = r#"# ~/.harness/config.toml — global harness configuration.
# Values of the form ${VAR} are expanded from the environment and ~/.harness/.env.
# Secrets (api_key) are never logged, displayed, or stored in session files.

[general]
# Default wire protocol for agents (native | openai).
# "native" is required for per-agent context_limit enforcement.
protocol = "native"
# Default permission mode for new sessions: auto | ask | non-destructive
default_mode = "ask"
# Per-request timeout for model calls, seconds.
request_timeout_seconds = 600

[permissions]
allow_workspace_writes = true      # non-destructive mode: auto-allow edits in the isolated task workspace
allow_configured_checks = true     # non-destructive mode: auto-allow checks from <project>/harness.toml
allow_readonly_shell = true        # non-destructive mode: auto-allow read-only shell commands
auto_promote = true                # auto approval: promote verified diffs without prompting (conflicts always prompt)
destructive_git_policy = "deny"    # deny | ask  (reset --hard, clean -fd, stash, force-push, ...)

[limits]
max_repair_cycles = 3              # Manager → Coder repair loop cap
max_goal_minutes = 120             # soft cap for /goal; 0 = unlimited
max_grind_seconds = 86400          # /grind ceiling (24 h)
non_git_max_bytes = 2147483648     # non-Git project copy cap (2 GB)
non_git_max_files = 50000

# [[checks]]
# name = "build"
# command = ["cargo", "build"]
# timeout_seconds = 600

# Example agent configuration (uncomment and fill in).
# [agents.planner]
# base_url = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
# protocol = "native"
# model = "qwen3:30b"
# temperature = 0.4
# context_limit = 16384
#
# [agents.manager]
# base_url = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
# protocol = "native"
# model = "qwen3:30b"
# temperature = 0.3
# context_limit = 16384
#
# [agents.coder]
# base_url = "https://ruths-mac-studio-1.tailbc8eba.ts.net"
# protocol = "native"
# model = "qwen3-coder:30b"
# temperature = 0.2
# context_limit = 32768
"#;

pub const DEFAULT_ENV_TEXT: &str = r#"# ~/.harness/.env — runtime secrets. Keep this file 0600; never commit it.
# config.toml references these with ${VAR}, e.g. api_key = "${HARNESS_API_KEY}"
HARNESS_API_KEY=
"#;

pub const DEFAULT_AGENTS_PROFILE: &str = r#"# Shared harness rules (applies to every role)

- Work only inside the task workspace; never write to the user's original project directory.
- Never run destructive git operations (reset --hard, clean -fd, checkout -- ., restore ., stash, branch -D, history rewrites).
- Never print, log, or transmit secrets from `.env` or `config.toml`.
- Ask for help rather than guessing when a decision blocks progress.
"#;

pub const DEFAULT_PLANNER_PROFILE: &str = r#"# Planner profile

You plan work. You do not implement it.

- You may read files and search the project (read, grep, glob).
- Your only write tool is `write_plan`, which writes a single plan file under `Plans/` at a filename agreed with the user.
- You never edit project code, never run builds or tests, and never spawn sub-agents.
"#;

pub const DEFAULT_MANAGER_PROFILE: &str = r#"# Manager profile

You delegate and verify. You do not edit project code.

- Break the goal into focused Coder tasks with explicit acceptance criteria.
- Use `delegate_coder` to run one Coder task at a time in the isolated task workspace.
- Verify with evidence only: `verify_diff`, `list_checks`, `run_check` (configured checks from the project's harness.toml).
- If a fix is needed, reissue a narrow follow-up task quoting the failing evidence. At the repair cap, report blocked with evidence.
"#;

pub const DEFAULT_CODER_PROFILE: &str = r#"# Coder profile

You implement exactly the assigned task inside the task workspace.

- Follow the task brief and project instructions (AGENTS.md).
- Use read/grep/glob to orient, write/edit to change files, bash for build/test commands, run_check for configured checks.
- Do not spawn sub-agents. Do not write outside the task workspace. Do not run destructive git operations.
- Report what you changed and the verification evidence.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "harness-paths-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn layout_paths_are_under_root() {
        let paths = HarnessPaths::at("/tmp/hh");
        assert_eq!(paths.config_file(), PathBuf::from("/tmp/hh/config.toml"));
        assert_eq!(paths.session_meta_file(3), PathBuf::from("/tmp/hh/sessions/3/meta.json"));
        assert_eq!(
            paths.session_events_file(3),
            PathBuf::from("/tmp/hh/sessions/3/events.jsonl")
        );
        assert_eq!(
            paths.session_workspaces_dir(3),
            PathBuf::from("/tmp/hh/workspaces/3")
        );
        assert_eq!(paths.mcp_servers_file(), PathBuf::from("/tmp/hh/mcp/servers.json"));
    }

    #[test]
    fn init_creates_tree_with_private_modes() {
        let root = tmp_root("init");
        let paths = HarnessPaths::at(&root);
        let created = init_layout(&paths).unwrap();
        assert!(!created.is_empty());
        for d in [
            &paths.root,
            &paths.profiles_dir(),
            &paths.skills_dir(),
            &paths.mcp_dir(),
            &paths.sessions_dir(),
            &paths.workspaces_dir(),
            &paths.locks_dir(),
        ] {
            assert!(d.is_dir(), "{} missing", d.display());
            assert_eq!(file_mode(d), Some(0o700), "{} mode", d.display());
        }
        // seeded files exist with 0600
        for f in [
            paths.config_file(),
            paths.env_file(),
            paths.profiles_dir().join("PLANNER.md"),
            paths.profiles_dir().join("MANAGER.md"),
            paths.profiles_dir().join("CODER.md"),
            paths.profiles_dir().join("AGENTS.md"),
        ] {
            assert!(f.is_file(), "{} missing", f.display());
            assert_eq!(file_mode(&f), Some(0o600), "{} mode", f.display());
        }
        // idempotent: second call creates nothing and doesn't overwrite
        fs::write(paths.config_file(), "# custom\n").unwrap();
        let again = init_layout(&paths).unwrap();
        assert!(again.is_empty(), "second init created: {again:?}");
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), "# custom\n");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn default_config_toml_parses_to_defaults() {
        let cfg = crate::config::Config::parse_str(
            DEFAULT_CONFIG_TOML,
            &crate::toml::EnvLookup::from_pairs(&[]),
        )
        .unwrap();
        assert_eq!(cfg.general.default_mode, crate::types::PermissionMode::Ask);
        assert_eq!(cfg.limits.max_repair_cycles, 3);
        assert!(cfg.warnings.is_empty(), "warnings: {:?}", cfg.warnings);
        assert!(cfg.checks.is_empty());
    }

    #[test]
    fn default_env_text_loads_clean() {
        let parsed = crate::envfile::parse_env(DEFAULT_ENV_TEXT).unwrap();
        assert_eq!(parsed.get("HARNESS_API_KEY"), Some(""));
    }

    #[test]
    fn discover_honours_harness_home() {
        // Serialise env mutation with other tests via a mutex in practice;
        // here we just set/unset within one test function.
        let saved = std::env::var("HARNESS_HOME").ok();
        std::env::set_var("HARNESS_HOME", "/tmp/custom-harness-home");
        let p = HarnessPaths::discover().unwrap();
        assert_eq!(p.root, PathBuf::from("/tmp/custom-harness-home"));
        std::env::remove_var("HARNESS_HOME");
        if let Some(v) = saved {
            std::env::set_var("HARNESS_HOME", v);
        }
        // Falls back to $HOME/.harness
        let p2 = HarnessPaths::discover().unwrap();
        let home = std::env::var("HOME").unwrap();
        assert_eq!(p2.root, PathBuf::from(home).join(".harness"));
    }
}
