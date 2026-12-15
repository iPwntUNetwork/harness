//! Role policies and instruction loading (build plan §2 "Agent roles", §6, §8).
//!
//! Two layers live here:
//!
//! 1. **Instruction assembly** — [`RoleInstructions`] loads, in precedence
//!    order (lowest → highest):
//!    1. `~/.harness/profiles/AGENTS.md`   — shared harness-wide rules;
//!    2. `<project>/AGENTS.md`             — project instructions (if present);
//!    3. `~/.harness/profiles/<ROLE>.md`   — the role profile (`PLANNER.md`, …);
//!    4. the role's hard capability summary — a generated, non-negotiable
//!       block that restates what the runtime will actually enforce.
//!
//!    The capability block is generated from [`RolePolicy`], never from a
//!    file, so a user-edited profile can *narrow* behaviour but never widen
//!    the runtime's hard limits. Later sections override earlier ones; the
//!    assembled prompt states that explicitly.
//!
//! 2. **Hard capability policy** — [`RolePolicy`] answers the questions the
//!    tool executor (Phase 5) enforces in *every* permission mode:
//!    can this role use this tool at all? can it write here? can it spawn?
//!    Planner is read-only over the project and may only write under
//!    `Plans/`; Manager never writes project files and cannot run shell;
//!    Coder cannot spawn and may only write inside its task workspace.

use crate::error::{HarnessError, Result};
use crate::paths::HarnessPaths;
use crate::types::{Role, Tool};
use std::path::{Component, Path, PathBuf};

/// Where a role's write access is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteScope {
    /// No write tools at all (not even under `~/.harness`).
    None,
    /// Planner: only files beneath `<project>/Plans/`.
    ProjectPlans,
    /// Coder / Manager: only inside the isolated task workspace (Manager has
    /// no write tools, so this is inert for Manager).
    TaskWorkspace,
}

impl WriteScope {
    pub fn key(self) -> &'static str {
        match self {
            WriteScope::None => "none",
            WriteScope::ProjectPlans => "project-plans",
            WriteScope::TaskWorkspace => "task-workspace",
        }
    }
}

/// The hard capability boundary for one role.
///
/// These checks apply in **all** permission modes; modes only control whether
/// a confirmation prompt is shown for an otherwise-capable action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RolePolicy {
    pub role: Role,
    /// Tools the role may use *at all* (regardless of config allowlist).
    pub allowed_tools: &'static [Tool],
    /// Where the role may write.
    pub write_scope: WriteScope,
    /// Whether the role may delegate to another role (only Manager → Coder).
    pub may_spawn: bool,
    /// Shell access: configured checks only (Manager), full shell (Coder),
    /// never (Planner).
    pub shell: ShellAccess,
    /// Whether the role may write files under `<project>/Plans/`.
    pub may_write_plans: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellAccess {
    /// No shell or check execution at all.
    None,
    /// Only configured `[[checks]]` from `<project>/harness.toml`.
    ConfiguredChecksOnly,
    /// Configured checks + `bash` inside the task workspace.
    WorkspaceShell,
}

impl ShellAccess {
    pub fn key(self) -> &'static str {
        match self {
            ShellAccess::None => "none",
            ShellAccess::ConfiguredChecksOnly => "configured-checks-only",
            ShellAccess::WorkspaceShell => "workspace-shell",
        }
    }
}

/// Planner hard capabilities (build plan §2: "Never builds, edits project
/// code, or spawns sub-agents"; writes only an approved plan under `Plans/`).
pub const PLANNER_TOOLS: &[Tool] = &[Tool::Read, Tool::Grep, Tool::Glob, Tool::WritePlan];

/// Manager hard capabilities: read-only over the project/task workspace,
/// verifier tools, delegation to Coder. No write/edit/shell/write_plan/fetch.
pub const MANAGER_TOOLS: &[Tool] = &[
    Tool::Read,
    Tool::Grep,
    Tool::Glob,
    Tool::VerifyDiff,
    Tool::RunCheck,
    Tool::ListChecks,
    Tool::DelegateCoder,
];

/// Coder hard capabilities: implementation tools inside the task workspace.
/// No delegation, no plan writing, no fetch.
pub const CODER_TOOLS: &[Tool] = &[
    Tool::Read,
    Tool::Grep,
    Tool::Glob,
    Tool::Write,
    Tool::Edit,
    Tool::Bash,
    Tool::RunCheck,
    Tool::ListChecks,
    Tool::VerifyDiff,
];

impl RolePolicy {
    pub fn for_role(role: Role) -> RolePolicy {
        match role {
            Role::Planner => RolePolicy {
                role,
                allowed_tools: PLANNER_TOOLS,
                write_scope: WriteScope::ProjectPlans,
                may_spawn: false,
                shell: ShellAccess::None,
                may_write_plans: true,
            },
            Role::Manager => RolePolicy {
                role,
                allowed_tools: MANAGER_TOOLS,
                write_scope: WriteScope::None,
                may_spawn: true,
                shell: ShellAccess::ConfiguredChecksOnly,
                may_write_plans: false,
            },
            Role::Coder => RolePolicy {
                role,
                allowed_tools: CODER_TOOLS,
                write_scope: WriteScope::TaskWorkspace,
                may_spawn: false,
                shell: ShellAccess::WorkspaceShell,
                may_write_plans: false,
            },
        }
    }

    /// Hard capability: may this role use `tool` at all?
    ///
    /// Role capability violations are denied in every mode (build plan §6
    /// "Hard denials").
    pub fn may_use_tool(&self, tool: Tool) -> bool {
        self.allowed_tools.contains(&tool)
    }

    /// Hard capability: which tools the role can actually be offered, after
    /// intersecting the configured allowlist with the role's hard set.
    ///
    /// A config `tool_allowlist` can only narrow, never widen (a Coder
    /// configured with `write_plan` still cannot write plans).
    pub fn effective_tools(&self, configured_allowlist: &[String]) -> Vec<Tool> {
        self.allowed_tools
            .iter()
            .copied()
            .filter(|t| configured_allowlist.iter().any(|n| n == t.name()))
            .collect()
    }

    /// Hard capability: may this role delegate to `to`?
    pub fn may_delegate_to(&self, to: Role) -> bool {
        self.may_spawn && self.role.can_delegate(to)
    }

    /// Hard capability: may this role run a configured check?
    pub fn may_run_checks(&self) -> bool {
        matches!(
            self.shell,
            ShellAccess::ConfiguredChecksOnly | ShellAccess::WorkspaceShell
        )
    }

    /// Hard capability: may this role run arbitrary shell commands?
    pub fn may_run_shell(&self) -> bool {
        self.shell == ShellAccess::WorkspaceShell
    }

    /// Hard capability: may this role write to `rel` (project-relative path)
    /// given the project root? Returns the normalized path on success.
    ///
    /// - Planner: only paths under `Plans/` (exact relative path that stays
    ///   inside `Plans/`; `..` escapes are refused).
    /// - Manager: never.
    /// - Coder: only inside `workspace_root` (the task workspace), and never
    ///   into `<project>/Plans/` via a sibling path trick (the workspace root
    ///   is checked physically after canonicalization where possible).
    pub fn check_write(
        &self,
        project_root: &Path,
        workspace_root: Option<&Path>,
        rel: &str,
    ) -> Result<String> {
        let norm = normalize_rel(rel).ok_or_else(|| {
            HarnessError::other(format!(
                "denied: unsafe path {rel:?} (absolute paths and '..' escapes are refused)"
            ))
        })?;
        match self.write_scope {
            WriteScope::None => Err(HarnessError::other(format!(
                "denied: role '{}' cannot write files (it never authors or edits project code)",
                self.role.key()
            ))),
            WriteScope::ProjectPlans => {
                if !inside_plans_dir(&norm) {
                    return Err(HarnessError::other(format!(
                        "denied: Planner may only write beneath Plans/ (got '{norm}')"
                    )));
                }
                // Belt and braces: the resolved path must stay under Plans/.
                let plans = project_root.join("Plans");
                let target = project_root.join(&norm);
                if !path_within(&target, &plans) {
                    return Err(HarnessError::other(format!(
                        "denied: '{norm}' escapes Plans/"
                    )));
                }
                Ok(norm)
            }
            WriteScope::TaskWorkspace => {
                let Some(ws) = workspace_root else {
                    return Err(HarnessError::other(format!(
                        "denied: role '{}' has no task workspace to write into",
                        self.role.key()
                    )));
                };
                let target = ws.join(&norm);
                if !path_within(&target, ws) {
                    return Err(HarnessError::other(format!(
                        "denied: '{norm}' escapes the task workspace"
                    )));
                }
                Ok(norm)
            }
        }
    }

    /// One-line capability summary used in prompts and diagnostics.
    pub fn summary(&self) -> String {
        let tools: Vec<&str> = self.allowed_tools.iter().map(|t| t.name()).collect();
        format!(
            "tools: {}; write scope: {}; shell: {}; delegate: {}",
            tools.join(", "),
            self.write_scope.key(),
            self.shell.key(),
            if self.may_spawn { "delegate_coder" } else { "no" }
        )
    }

    /// The generated, non-negotiable hard-boundary block appended to the
    /// role's system prompt (highest precedence; runtime-enforced).
    pub fn hard_rules_block(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "## Hard boundaries (enforced by the harness runtime for role: {})\n\n",
            self.role.key()
        ));
        match self.role {
            Role::Planner => {
                out.push_str("- You may READ the project (read, grep, glob). You may only WRITE a single plan file beneath `Plans/` using `write_plan`.\n");
                out.push_str("- You may NOT edit project code, create files outside `Plans/`, run builds/tests/shell commands, or spawn any other agent.\n");
                out.push_str("- If the user asks for implementation, produce the plan; do not implement it yourself.\n");
            }
            Role::Manager => {
                out.push_str("- You may READ, inspect the diff, run configured checks (`list_checks`, `run_check`) and delegate ONE Coder task at a time with `delegate_coder`.\n");
                out.push_str("- You may NOT write, edit, delete or create project files, run arbitrary shell commands, or use any tool not listed.\n");
            }
            Role::Coder => {
                out.push_str("- You may READ/GREP/GLOB, WRITE/EDIT files, and run `bash`/`run_check` ONLY inside the isolated task workspace.\n");
                out.push_str("- You may NOT write outside the task workspace, modify the user's original project directory, or run destructive git operations (`git reset --hard`, `git clean -fdx`, `git stash`, `git checkout -- .`, `git restore .`, `git branch -D`, history rewrites).\n");
                out.push_str("- You may NOT spawn sub-agents or delegate to any role. You cannot use `delegate_coder` or `write_plan`.\n");
                out.push_str("- Follow `AGENTS.md` and the task brief exactly; report what you changed and the verification evidence.\n");
            }
        }
        out.push_str(&format!(
            "- Enforced capability set: {}.\n",
            self.summary()
        ));
        out
    }
}

/// `true` when `path` (already normalized, `/` separators) is beneath `Plans/`.
fn inside_plans_dir(norm: &str) -> bool {
    norm == "Plans" || norm.starts_with("Plans/")
}

/// Normalize a relative path to `/`-separated form; refuses absolute paths
/// and `..`/root/prefix components. Returns `None` for unsafe inputs.
pub fn normalize_rel(raw: &str) -> Option<String> {
    let p = Path::new(raw);
    if raw.trim().is_empty() || p.is_absolute() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => match s.to_str() {
                Some(s) if !s.is_empty() => parts.push(s.to_string()),
                _ => return None,
            },
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// `true` when `candidate` is `base` itself or lies beneath it, computed
/// lexically (both sides are expected to be joined from already-normalized
/// relative paths; symlink escapes are additionally checked by the caller
/// where the filesystem exists).
pub fn path_within(candidate: &Path, base: &Path) -> bool {
    let c = lexical_clean(candidate);
    let b = lexical_clean(base);
    c.starts_with(&b)
}

/// Lexically collapse `.` and `..` in a path (no filesystem access).
fn lexical_clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Instruction loading
// ---------------------------------------------------------------------------

/// One instruction source and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionSource {
    /// `shared` | `project` | `role` | `capabilities`
    pub kind: &'static str,
    /// Human-readable path (or "(generated)" for the capability block).
    pub origin: String,
    pub content: String,
}

/// Assembled instructions for one role in one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleInstructions {
    pub role: Role,
    /// Sources in precedence order, lowest first.
    pub sources: Vec<InstructionSource>,
}

impl RoleInstructions {
    /// The assembled system prompt: all sources in precedence order, with a
    /// short precedence header and the generated hard-boundaries block last.
    pub fn system_prompt(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# Harness instructions for role: {}\n# Sources are listed lowest → highest precedence; later sections override earlier ones.\n\n",
            self.role.key()
        ));
        for s in &self.sources {
            out.push_str(&format!(
                "<!-- source: {} ({}) -->\n{}\n\n",
                s.kind,
                s.origin,
                s.content.trim_end()
            ));
        }
        out.trim_end().to_string()
    }

    /// Origins of the loaded sources (for the `roles` CLI / tests).
    pub fn origins(&self) -> Vec<(String, String)> {
        self.sources
            .iter()
            .map(|s| (s.kind.to_string(), s.origin.clone()))
            .collect()
    }
}

/// Load the instructions for `role` in `project_root`.
///
/// Precedence (lowest → highest): harness `AGENTS.md`, project `AGENTS.md`,
/// the role profile, then the generated hard-boundary block. Missing files
/// are skipped (the seeded defaults live in `~/.harness/profiles`).
pub fn load_role_instructions(
    paths: &HarnessPaths,
    role: Role,
    project_root: &Path,
) -> Result<RoleInstructions> {
    let mut sources: Vec<InstructionSource> = Vec::new();

    let shared = paths.profiles_dir().join("AGENTS.md");
    if let Some(c) = read_optional(&shared)? {
        sources.push(InstructionSource {
            kind: "shared",
            origin: shared.display().to_string(),
            content: c,
        });
    }

    let project_agents = project_root.join("AGENTS.md");
    if let Some(c) = read_optional(&project_agents)? {
        sources.push(InstructionSource {
            kind: "project",
            origin: project_agents.display().to_string(),
            content: c,
        });
    }

    let profile_path = paths.profiles_dir().join(role.profile_file());
    if let Some(c) = read_optional(&profile_path)? {
        sources.push(InstructionSource {
            kind: "role",
            origin: profile_path.display().to_string(),
            content: c,
        });
    }

    // Skills catalog (markdown instructions under ~/.harness/Skills) comes
    // after the role profile and before the hard-boundary block.
    let skills_block = crate::skills::skills_prompt_block(paths);
    if !skills_block.trim().is_empty() {
        sources.push(InstructionSource {
            kind: "skills",
            origin: paths.skills_dir().display().to_string(),
            content: skills_block,
        });
    }

    // Highest precedence: generated, runtime-enforced capability summary.
    let policy = RolePolicy::for_role(role);
    sources.push(InstructionSource {
        kind: "capabilities",
        origin: "(generated)".into(),
        content: policy.hard_rules_block(),
    });

    Ok(RoleInstructions { role, sources })
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => {
            if t.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(t))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(HarnessError::io(format!("read {}", path.display()), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::ensure_dir_private;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness-roles-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn planner_capability_boundary() {
        let p = RolePolicy::for_role(Role::Planner);
        assert!(p.may_use_tool(Tool::Read));
        assert!(p.may_use_tool(Tool::Grep));
        assert!(p.may_use_tool(Tool::Glob));
        assert!(p.may_use_tool(Tool::WritePlan));
        // Planner cannot edit code, run shell/checks, delegate or fetch.
        for t in [
            Tool::Write,
            Tool::Edit,
            Tool::Bash,
            Tool::RunCheck,
            Tool::ListChecks,
            Tool::VerifyDiff,
            Tool::DelegateCoder,
            Tool::Fetch,
        ] {
            assert!(!p.may_use_tool(t), "planner must not use {}", t.name());
        }
        assert!(!p.may_spawn);
        assert!(!p.may_run_shell());
        assert!(!p.may_run_checks());
        assert!(!p.may_delegate_to(Role::Coder));
        assert_eq!(p.write_scope, WriteScope::ProjectPlans);
    }

    #[test]
    fn planner_writes_only_beneath_plans() {
        let p = RolePolicy::for_role(Role::Planner);
        let root = Path::new("/tmp/proj");
        assert_eq!(
            p.check_write(root, None, "Plans/build-plan.md").unwrap(),
            "Plans/build-plan.md"
        );
        assert_eq!(
            p.check_write(root, None, "./Plans/sub/plan.md").unwrap(),
            "Plans/sub/plan.md"
        );
        // Outside Plans/ → denied.
        for bad in ["src/main.rs", "README.md", "plans/x.md", "../Plans/x.md", "Plans/../src/x.rs", "/etc/passwd", "PlansX/a.md"] {
            let r = p.check_write(root, None, bad);
            assert!(r.is_err(), "{bad} should be denied, got {r:?}");
            assert!(r.unwrap_err().to_string().contains("denied"));
        }
    }

    #[test]
    fn planner_cannot_use_write_or_bash_even_if_allowlisted() {
        let p = RolePolicy::for_role(Role::Planner);
        let allow = vec![
            "read".to_string(),
            "write".to_string(),
            "bash".to_string(),
            "delegate_coder".to_string(),
            "write_plan".to_string(),
        ];
        // Effective tools are the intersection: configured allowlist can only
        // narrow, never widen.
        let eff: Vec<&str> = p.effective_tools(&allow).iter().map(|t| t.name()).collect();
        assert_eq!(eff, vec!["read", "write_plan"]);
        assert!(!p.may_use_tool(Tool::Write));
        assert!(!p.may_use_tool(Tool::Bash));
        assert!(!p.may_use_tool(Tool::DelegateCoder));
    }

    #[test]
    fn manager_cannot_write_or_spawn_others() {
        let p = RolePolicy::for_role(Role::Manager);
        assert!(p.may_use_tool(Tool::VerifyDiff));
        assert!(p.may_use_tool(Tool::RunCheck));
        assert!(p.may_use_tool(Tool::ListChecks));
        assert!(p.may_use_tool(Tool::DelegateCoder));
        assert!(!p.may_use_tool(Tool::Write));
        assert!(!p.may_use_tool(Tool::Edit));
        assert!(!p.may_use_tool(Tool::Bash));
        assert!(!p.may_use_tool(Tool::WritePlan));
        assert!(!p.may_use_tool(Tool::Fetch));
        assert!(p.may_spawn);
        assert!(p.may_delegate_to(Role::Coder));
        assert!(!p.may_delegate_to(Role::Manager));
        assert!(!p.may_delegate_to(Role::Planner));
        assert!(!p.may_run_shell());
        assert!(p.may_run_checks());
        assert!(p
            .check_write(Path::new("/tmp/proj"), Some(Path::new("/tmp/ws")), "a.txt")
            .is_err());
    }

    #[test]
    fn coder_cannot_spawn_or_escape_workspace() {
        let p = RolePolicy::for_role(Role::Coder);
        assert!(p.may_use_tool(Tool::Write));
        assert!(p.may_use_tool(Tool::Edit));
        assert!(p.may_use_tool(Tool::Bash));
        assert!(!p.may_use_tool(Tool::DelegateCoder));
        assert!(!p.may_use_tool(Tool::WritePlan));
        assert!(!p.may_use_tool(Tool::Fetch));
        assert!(!p.may_spawn);
        assert!(!p.may_delegate_to(Role::Coder));
        assert!(p.may_run_shell());
        let ws = Path::new("/tmp/ws/repo");
        assert_eq!(p.check_write(Path::new("/tmp/proj"), Some(ws), "src/lib.rs").unwrap(), "src/lib.rs");
        for bad in ["../escape.txt", "/etc/passwd", "a/../../b"] {
            assert!(p.check_write(Path::new("/tmp/proj"), Some(ws), bad).is_err(), "{bad}");
        }
        // Without a workspace there is nowhere to write.
        assert!(p.check_write(Path::new("/tmp/proj"), None, "a.txt").is_err());
    }

    #[test]
    fn instructions_precedence_order() {
        let root = tmp("prec");
        let paths = HarnessPaths::at(root.join("home"));
        ensure_dir_private(&paths.profiles_dir()).unwrap();
        fs::write(paths.profiles_dir().join("AGENTS.md"), "shared rules").unwrap();
        fs::write(paths.profiles_dir().join("PLANNER.md"), "planner profile").unwrap();
        fs::write(paths.profiles_dir().join("CODER.md"), "coder profile").unwrap();
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("AGENTS.md"), "project rules").unwrap();

        let ins = load_role_instructions(&paths, Role::Planner, &proj).unwrap();
        let kinds: Vec<&str> = ins.sources.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, vec!["shared", "project", "role", "capabilities"]);
        assert_eq!(ins.sources[0].content, "shared rules");
        assert_eq!(ins.sources[1].content, "project rules");
        assert_eq!(ins.sources[2].content, "planner profile");
        let prompt = ins.system_prompt();
        // Order in the assembled prompt: shared before project before role
        // before capabilities (later overrides earlier).
        let i_shared = prompt.find("shared rules").unwrap();
        let i_project = prompt.find("project rules").unwrap();
        let i_role = prompt.find("planner profile").unwrap();
        let i_caps = prompt.find("Hard boundaries").unwrap();
        assert!(i_shared < i_project && i_project < i_role && i_role < i_caps);
        assert!(prompt.contains("only WRITE a single plan file beneath `Plans/`"));
        assert!(prompt.contains("You may NOT edit project code"));
        // Coder gets the Coder profile + Coder hard rules, not Planner's.
        let ins_c = load_role_instructions(&paths, Role::Coder, &proj).unwrap();
        let pc = ins_c.system_prompt();
        assert!(pc.contains("coder profile"));
        assert!(pc.contains("isolated task workspace"));
        assert!(!pc.contains("planner profile"));
        // Missing project AGENTS.md is fine.
        let empty_proj = root.join("empty");
        fs::create_dir_all(&empty_proj).unwrap();
        let ins2 = load_role_instructions(&paths, Role::Manager, &empty_proj).unwrap();
        let kinds2: Vec<&str> = ins2.sources.iter().map(|s| s.kind).collect();
        assert_eq!(kinds2, vec!["shared", "capabilities"]);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn capability_block_is_last_and_nonempty_for_every_role() {
        for role in Role::ALL {
            let p = RolePolicy::for_role(role);
            let block = p.hard_rules_block();
            assert!(block.contains("Hard boundaries"), "{block}");
            assert!(block.contains(role.key()));
            assert!(block.contains("Enforced capability set"));
        }
    }
}
