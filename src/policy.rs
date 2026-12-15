//! Runtime permission policy gate (build plan §6, decision doc §E).
//!
//! Every built-in tool call and every MCP tool call passes through
//! [`Policy::check`] *before* execution. The gate combines:
//!
//! 1. **Role capability** ([`crate::roles::RolePolicy`]) — hard limit in every
//!    mode (Manager cannot write, Coder cannot spawn, Planner writes only
//!    under `Plans/`).
//! 2. **Hard boundaries** — out-of-bounds writes, destructive system ops,
//!    forbidden git operations, secret access: denied in every mode, never
//!    offered `A`. The single documented exception is row 15 with
//!    `permissions.destructive_git_policy = "ask"`, which downgrades a
//!    forbidden git command to a per-call (non-`A`) prompt.
//! 3. **Action classification** (rows 1–15 of the §6 table) — decides whether
//!    the action is auto-allowed or must be confirmed in each
//!    [`PermissionMode`].
//! 4. **Session-local standing approvals** (`A`) — `(tool + normalized target)`
//!    pairs persisted in the session's `approvals.json`. `A` is never offered
//!    for rows 10 (deploy/publish), 13 (out-of-bounds), 14 (destructive), or
//!    15 (forbidden git).
//!
//! Modes only control *whether a prompt is shown*; they never widen capability.

use crate::error::{HarnessError, Result};
use crate::roles::RolePolicy;
use crate::session::SessionStore;
use crate::types::{PermissionMode, Role, Tool};

// ---------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------

/// Action classes from the build plan §6 table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionClass {
    /// Row 1 — read/list/search files, read-only git.
    ReadOnly,
    /// Row 2 — create/edit files in the isolated task workspace.
    WorkspaceWrite,
    /// Row 3 — delete/rename/move files in the task workspace.
    WorkspaceWriteDestructive,
    /// Row 4 — configured check (`run_check` / check-list commands).
    CheckRun,
    /// Row 5 — non-configured read-only shell command inside the workspace.
    ShellReadOnly,
    /// Row 6 — any other shell command.
    Shell,
    /// Row 7 — git write ops inside the task workspace (add/commit/branch/tag).
    WorkspaceGitWrite,
    /// Row 8 — network access / package installs.
    External,
    /// Row 9 — remote git writes (`git push`, force-push, tag push).
    ExternalDestructive,
    /// Row 10 — deploy/publish/release commands.
    Deploy,
    /// Row 11 — MCP tool call (classified by the tool declaration).
    Mcp,
    /// Row 12 — promote/apply changes to the user's project.
    Promotion,
    /// Row 13 — write outside the task workspace (hard deny).
    OutOfBounds,
    /// Row 14 — destructive system ops (hard deny in every mode).
    Destructive,
    /// Row 15 — forbidden git operations (hard deny by default).
    ForbiddenGit,
}

impl ActionClass {
    pub fn key(self) -> &'static str {
        match self {
            ActionClass::ReadOnly => "read-only",
            ActionClass::WorkspaceWrite => "workspace-write",
            ActionClass::WorkspaceWriteDestructive => "workspace-write-destructive",
            ActionClass::CheckRun => "check-run",
            ActionClass::ShellReadOnly => "shell-readonly",
            ActionClass::Shell => "shell",
            ActionClass::WorkspaceGitWrite => "workspace-write",
            ActionClass::External => "external",
            ActionClass::ExternalDestructive => "external-destructive",
            ActionClass::Deploy => "deploy",
            ActionClass::Mcp => "mcp",
            ActionClass::Promotion => "promotion",
            ActionClass::OutOfBounds => "out-of-bounds",
            ActionClass::Destructive => "destructive",
            ActionClass::ForbiddenGit => "forbidden-git",
        }
    }

    /// Rows #10, #13, #14, #15: denied (or per-call prompt only); `A` is never
    /// offered for these (build plan §6 "`A` is never offered for …").
    pub fn no_always(self) -> bool {
        matches!(
            self,
            ActionClass::Deploy
                | ActionClass::OutOfBounds
                | ActionClass::Destructive
                | ActionClass::ForbiddenGit
        )
    }

    /// Hard denials in every mode (build plan §6 "Hard denials").
    ///
    /// Forbidden git (row 15) is handled separately in [`Policy::check`] so
    /// that `permissions.destructive_git_policy = "ask"` can downgrade it to
    /// a per-call prompt; it is never offered `A`.
    pub fn is_hard_deny(self) -> bool {
        matches!(self, ActionClass::OutOfBounds)
    }

    /// Destructive system ops (#14): denied in every mode, never offered `A`
    /// and never downgraded to a per-call prompt.
    pub fn is_destructive_system(self) -> bool {
        matches!(self, ActionClass::Destructive)
    }
}

/// Classify an arbitrary shell command line (build plan §6 rows 5/6/8/9/10/14/15).
///
/// The classifier is deliberately conservative: anything not clearly
/// read-only is `Shell` (ask in Non-destructive mode); anything clearly
/// destructive/forbidden is a hard deny; anything matching network/deploy
/// patterns is marked external.
pub fn classify_shell(command: &str) -> ActionClass {
    classify_shell_at(command, 0)
}

/// Severity ordering across classes (higher = the whole line inherits it).
fn class_rank(x: ActionClass) -> u32 {
    match x {
        ActionClass::ForbiddenGit => 100,
        ActionClass::Destructive => 95,
        ActionClass::Deploy => 90,
        ActionClass::ExternalDestructive => 85,
        ActionClass::External => 80,
        ActionClass::Shell => 50,
        ActionClass::ShellReadOnly => 10,
        _ => 40,
    }
}

fn worst_of(a: ActionClass, b: ActionClass) -> ActionClass {
    if class_rank(b) > class_rank(a) {
        b
    } else {
        a
    }
}

fn classify_shell_at(command: &str, depth: usize) -> ActionClass {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ActionClass::Shell;
    }
    // A command may chain with `;`, `&&`, `||`, `|`, newlines, and may embed
    // other commands via `$(…)`, backticks or `sh -c '…'`: classify on the
    // most dangerous sub-command (if any segment is forbidden → whole line is).
    let mut worst: Option<ActionClass> = None;
    let mut fold = |c: ActionClass| {
        worst = Some(match worst {
            Some(w) => worst_of(w, c),
            None => c,
        });
    };
    for seg in split_shell_segments(trimmed) {
        // Command substitutions run inside the segment.
        for inner in extract_substitutions(&seg) {
            fold(classify_shell_at(&inner, depth + 1));
        }
        // An output redirection turns even a read-only-looking command into a
        // file write (`echo hi > file`).
        if has_unquoted_redirect(&seg) {
            fold(ActionClass::Shell);
        }
        fold(classify_shell_segment(&seg, depth));
    }
    worst.unwrap_or(ActionClass::Shell)
}

fn classify_shell_segment(seg: &str, depth: usize) -> ActionClass {
    // Tokenize respecting quotes so `sh -c 'rm -rf /'` keeps its script
    // argument intact and quoted `"~"` / `"$HOME"` targets compare correctly.
    let mut words: Vec<String> = split_words_quoted(seg);
    while !words.is_empty() && words[0].contains('=') && !words[0].starts_with('-') {
        words.remove(0);
    }
    if words.is_empty() {
        return ActionClass::Shell;
    }
    // Strip wrapper commands: `env`, `command`, `time`, `nohup`, `nice`.
    let mut idx = 0;
    while idx < words.len()
        && matches!(words[idx].as_str(), "env" | "command" | "time" | "nohup" | "nice" | "ionice")
    {
        idx += 1;
        // skip flags of the wrapper
        while idx < words.len() && words[idx].starts_with('-') {
            idx += 1;
        }
    }
    if idx >= words.len() {
        return ActionClass::Shell;
    }
    let prog = words[idx].as_str();
    let prog_base = prog.rsplit('/').next().unwrap_or(prog);
    let args: Vec<&str> = words[idx + 1..].iter().map(|s| s.as_str()).collect();

    if prog_base == "sudo" || prog_base == "su" {
        return ActionClass::Destructive;
    }
    // `sh -c '…'` / `bash -lc '…'` / `eval '…'`: classify the nested script.
    if depth < 4 {
        if let Some(inner) = shell_c_inner(seg, prog_base) {
            let nested = classify_shell_at(&inner, depth + 1);
            if prog_base == "eval" {
                return worst_of(ActionClass::Shell, nested);
            }
            return worst_of(ActionClass::Shell, nested);
        }
    }
    match prog_base {
        "rm" => {
            if rm_targets_system(&args) {
                ActionClass::Destructive
            } else {
                // Deletion inside the workspace is allowed but ask-first (row 3).
                ActionClass::Shell
            }
        }
        "chmod" | "chown" | "chgrp" => {
            // chmod/chown outside the workspace is destructive (#14); the
            // gate additionally checks the target paths. Without workspace
            // knowledge, treat as destructive.
            ActionClass::Destructive
        }
        "systemctl" | "service" | "shutdown" | "reboot" | "halt" | "poweroff" | "init" => {
            ActionClass::Destructive
        }
        "kill" | "pkill" | "killall" => ActionClass::Destructive,
        "dd" | "mkfs" | "mkfs.ext4" | "fdisk" | "parted" | "mount" | "umount" => {
            ActionClass::Destructive
        }
        "git" => classify_git(&args),
        "curl" | "wget" | "http" | "https" | "nc" | "ncat" | "netcat" | "ssh" | "scp" | "rsync" | "sftp" | "ftp" => {
            ActionClass::External
        }
        "apt" | "apt-get" | "dpkg" | "pip" | "pip3" | "npm" | "npx" | "yarn" | "pnpm" | "gem" | "cargo" | "go" | "rustup" | "brew" | "apk" => {
            if prog_base == "cargo" {
                match args.first().copied() {
                    Some("add") | Some("install") | Some("publish") | Some("login") | Some("yank") => {
                        ActionClass::External
                    }
                    _ => ActionClass::Shell,
                }
            } else if prog_base == "npm" || prog_base == "yarn" || prog_base == "pnpm" {
                match args.iter().find(|a| !a.starts_with('-')).copied() {
                    Some("install") | Some("i") | Some("add") | Some("publish") | Some("ci") => {
                        ActionClass::External
                    }
                    _ => ActionClass::Shell,
                }
            } else {
                ActionClass::External
            }
        }
        // Read-only utilities (row 5).
        "ls" | "cat" | "head" | "tail" | "grep" | "egrep" | "fgrep" | "rg" | "wc" | "find" | "fd"
        | "stat" | "file" | "pwd" | "echo" | "printf" | "which" | "whereis" | "true" | "false"
        | "test" | "[" | "basename" | "dirname" | "realpath" | "readlink" | "sort" | "uniq" | "cut"
        | "tr" | "awk" | "sed" | "diff" | "cmp" | "comm" | "tree" | "du" | "df" | "date" | "uname"
        | "whoami" | "id" | "env" | "printenv" | "sha256sum" | "md5sum" | "xxd" | "od" | "hexdump"
        | "jq" | "yq" | "python3" | "python" | "node" => {
            // `sed -i` and `find -delete` mutate files: not read-only.
            let mutates = (prog_base == "sed" && args.iter().any(|a| *a == "-i" || a.starts_with("-i")))
                || (prog_base == "find" && args.iter().any(|a| *a == "-delete" || *a == "-exec" || *a == "-execdir"));
            let interpreter_runs_code = matches!(prog_base, "python3" | "python" | "node")
                && !args.is_empty()
                && args.iter().any(|a| !a.starts_with('-') || a.starts_with("-c") || a.starts_with("-e") || a.starts_with("-m"));
            let reads_sensitive = matches!(prog_base, "cat" | "head" | "tail" | "less" | "more" | "grep" | "strings")
                && args.iter().any(|a| {
                    let t = a.trim_end_matches('/');
                    *a == "/" || t == "/etc" || t.starts_with("/etc/") || t.starts_with("/root") || a.contains(".env")
                });
            if mutates || interpreter_runs_code || reads_sensitive {
                ActionClass::Shell
            } else {
                ActionClass::ShellReadOnly
            }
        }
        "less" | "more" | "strings" => ActionClass::ShellReadOnly,
        _ => ActionClass::Shell,
    }
}

/// Split a command into words, honoring single/double quotes and stripping the
/// quotes from the resulting tokens.
fn split_words_quoted(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    for c in line.chars() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// If the segment is `sh`/`bash`/`dash`/`zsh`/`ksh`/`eval` with a `-c` script
/// (or `eval`'s argument), return the nested script text.
fn shell_c_inner(seg: &str, prog_base: &str) -> Option<String> {
    const SHELLS: [&str; 7] = ["sh", "bash", "dash", "zsh", "ksh", "ash", "eval"];
    if !SHELLS.contains(&prog_base) {
        return None;
    }
    let words = split_words_quoted(seg);
    // Skip leading env assignments and wrappers to find the program again.
    let mut idx = 0;
    while idx < words.len()
        && (words[idx].contains('=') && !words[idx].starts_with('-')
            || matches!(words[idx].as_str(), "env" | "command" | "time" | "nohup" | "nice" | "ionice"))
    {
        idx += 1;
        while idx < words.len() && words[idx].starts_with('-') {
            idx += 1;
        }
    }
    if prog_base == "eval" {
        let rest: Vec<&str> = words[idx + 1..].iter().map(|s| s.as_str()).collect();
        if rest.is_empty() {
            return None;
        }
        return Some(rest.join(" "));
    }
    let mut j = idx + 1;
    while j < words.len() {
        let w = words[j].as_str();
        if w == "-c" || (w.starts_with('-') && !w.starts_with("--") && w.contains('c')) {
            return words.get(j + 1).cloned();
        }
        if !w.starts_with('-') {
            // e.g. `bash script.sh` — not an inline script.
            return None;
        }
        j += 1;
    }
    None
}

/// Extract `$(…)` and backtick substitutions from a segment (outside single
/// quotes).
fn extract_substitutions(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = seg.chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                i += 1;
            }
            '"' if !in_single => {
                in_double = !in_double;
                i += 1;
            }
            '$' if !in_single && chars.get(i + 1) == Some(&'(') => {
                let mut depth = 1usize;
                let mut j = i + 2;
                while j < chars.len() && depth > 0 {
                    match chars[j] {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth == 0 {
                    let inner: String = chars[i + 2..j - 1].iter().collect();
                    if !inner.trim().is_empty() && !inner.trim_start().starts_with('(') {
                        out.push(inner);
                    }
                    i = j;
                } else {
                    i += 1;
                }
            }
            '`' if !in_single => {
                let mut j = i + 1;
                while j < chars.len() && chars[j] != '`' {
                    j += 1;
                }
                if j < chars.len() {
                    let inner: String = chars[i + 1..j].iter().collect();
                    if !inner.trim().is_empty() {
                        out.push(inner);
                    }
                    i = j + 1;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// Does the segment contain an unquoted output redirection (`>`, `>>`)?
/// File-descriptor duplications (`2>&1`, `>&2`) are not writes.
fn has_unquoted_redirect(seg: &str) -> bool {
    let mut chars = seg.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '>' if !in_single && !in_double => {
                if chars.peek() == Some(&'&') {
                    // `2>&1` / `>&2` — fd duplication, not a file write.
                    chars.next();
                } else {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Is `t` a system root path (`/`, `/etc…`, `/usr…`, `/var…`, …)?
/// Boundary-aware: `/varxxx` is not `/var`.
fn is_system_path(t: &str) -> bool {
    if t == "/" {
        return true;
    }
    let t = t.trim_end_matches('/');
    const ROOTS: [&str; 12] = [
        "/etc", "/usr", "/bin", "/boot", "/var", "/lib", "/lib64", "/sbin", "/sys", "/proc",
        "/dev", "/root",
    ];
    ROOTS.iter().any(|r| {
        t == *r || (t.len() > r.len() && t.starts_with(r) && t.as_bytes()[r.len()] == b'/')
    })
}

/// True when an `rm` invocation targets system paths or the home directory
/// (quoted `"~"`, `"$HOME"`, `~/…` included).
fn rm_targets_system(args: &[&str]) -> bool {
    let mut recursive = false;
    for a in args {
        if a.starts_with('-') {
            if a.contains('r') || a.contains('R') {
                recursive = true;
            }
            continue;
        }
        if is_system_path(a) {
            return true;
        }
        if recursive {
            let t = a.trim_end_matches('/');
            if t == "~"
                || t.starts_with("~/")
                || t == "$HOME"
                || t.starts_with("$HOME/")
                || t == "${HOME}"
                || t.starts_with("${HOME}/")
            {
                return true;
            }
        }
    }
    false
}

/// True when any command in `cmd` (across segments, substitutions and `sh -c`
/// scripts) is an `rm` or `mv` — row 3 (workspace-write-destructive).
fn is_workspace_mutating(cmd: &str) -> bool {
    is_workspace_mutating_at(cmd, 0)
}

fn is_workspace_mutating_at(cmd: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    for seg in split_shell_segments(cmd) {
        for inner in extract_substitutions(&seg) {
            if is_workspace_mutating_at(&inner, depth + 1) {
                return true;
            }
        }
        let words = split_words_quoted(&seg);
        let mut idx = 0;
        while idx < words.len()
            && ((words[idx].contains('=') && !words[idx].starts_with('-'))
                || matches!(words[idx].as_str(), "env" | "command" | "time" | "nohup" | "nice" | "ionice"))
        {
            idx += 1;
            while idx < words.len() && words[idx].starts_with('-') {
                idx += 1;
            }
        }
        let Some(prog) = words.get(idx) else {
            continue;
        };
        let base = prog.rsplit('/').next().unwrap_or(prog.as_str());
        if base == "rm" || base == "mv" {
            return true;
        }
        if let Some(inner) = shell_c_inner(&seg, base) {
            if is_workspace_mutating_at(&inner, depth + 1) {
                return true;
            }
        }
    }
    false
}

fn classify_git(args: &[&str]) -> ActionClass {
    // Skip global flags before the subcommand (`git -C dir status`).
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        // Flags taking a separate value.
        if matches!(args[i], "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace") {
            i += 2;
        } else {
            i += 1;
        }
    }
    let sub = args.get(i).copied().unwrap_or("");
    let rest: Vec<&str> = args[i.saturating_add(1)..].to_vec();
    let joined = rest.join(" ");
    match sub {
        // Row 1: read-only git.
        "status" | "diff" | "log" | "show" | "blame" | "rev-parse" | "ls-files" | "ls-tree"
        | "cat-file" | "describe" | "shortlog" | "reflog" => ActionClass::ReadOnly,
        "branch" => {
            if joined.contains("-D") || joined.contains("--delete") || joined.contains(" -d") {
                ActionClass::ForbiddenGit
            } else {
                ActionClass::ReadOnly
            }
        }
        "tag" => {
            if rest.is_empty() || joined == "-l" || joined == "--list" {
                ActionClass::ReadOnly
            } else {
                ActionClass::WorkspaceGitWrite
            }
        }
        // Row 7: local write ops inside the task workspace.
        "add" | "commit" | "init" | "switch" | "mv" => ActionClass::WorkspaceGitWrite,
        "rm" => {
            if joined.contains("--cached") {
                ActionClass::WorkspaceGitWrite
            } else {
                ActionClass::Shell
            }
        }
        // Row 9: remote writes.
        "push" => ActionClass::ExternalDestructive,
        "fetch" | "pull" | "clone" | "submodule" | "remote" => {
            if sub == "remote" && (rest.is_empty() || rest.iter().all(|a| matches!(*a, "-v" | "--verbose" | "show" | "get-url"))) {
                ActionClass::ReadOnly
            } else {
                ActionClass::External
            }
        }
        // Row 15: forbidden git operations (hard deny).
        "reset" | "clean" | "stash" | "restore" | "rebase" | "filter-branch" | "filter-repo" => {
            ActionClass::ForbiddenGit
        }
        "checkout" => {
            // `git checkout <branch>` is a local write; `git checkout -- .`/`-f`
            // is a forbidden discard. In the workspace we deny destructive forms.
            if joined.contains("-- .") || joined.contains("--.") || rest.iter().any(|a| *a == "-f" || *a == "--force") || joined.contains(" .") {
                ActionClass::ForbiddenGit
            } else {
                ActionClass::WorkspaceGitWrite
            }
        }
        "merge" | "cherry-pick" | "revert" => ActionClass::WorkspaceGitWrite,
        // Row 10: deploy/publish.
        "release" => ActionClass::Deploy,
        _ => {
            if joined.contains("--force") || joined.contains("-f") {
                ActionClass::ForbiddenGit
            } else {
                ActionClass::Shell
            }
        }
    }
}

/// Split a shell line on top-level `;`, `&&`, `||`, `|`, and newlines while
/// respecting simple single/double quotes, backticks and `$(…)` nesting.
fn split_shell_segments(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut paren_depth: usize = 0;
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double && !in_backtick => {
                in_single = !in_single;
                cur.push(c);
            }
            '"' if !in_single && !in_backtick => {
                in_double = !in_double;
                cur.push(c);
            }
            '`' if !in_single => {
                in_backtick = !in_backtick;
                cur.push(c);
            }
            '(' if !in_single => {
                // `$(` … `)` (also plain subshell grouping keeps parens balanced).
                if paren_depth > 0 || cur.trim_end().ends_with('$') {
                    paren_depth += 1;
                }
                cur.push(c);
            }
            ')' if !in_single && paren_depth > 0 => {
                paren_depth -= 1;
                cur.push(c);
            }
            ';' | '\n' if !in_single && !in_double && !in_backtick && paren_depth == 0 => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
            }
            '&' | '|' if !in_single && !in_double && !in_backtick && paren_depth == 0 => {
                // `2>&1`, `>&2`, `&>…` are redirection operators, not separators.
                if c == '&' && cur.ends_with('>') {
                    cur.push(c);
                    continue;
                }
                if c == '|' && cur.ends_with('>') {
                    // `>|file` (noclobber override) — keep the segment intact.
                    cur.push(c);
                    continue;
                }
                // `&&` / `||` are separators; a single `&`/`|` is a pipe too.
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

// ---------------------------------------------------------------------------
// Tool calls and classification
// ---------------------------------------------------------------------------

/// One tool call under evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRequest {
    pub tool: Tool,
    /// Tool arguments (JSON object).
    pub arguments: crate::json::Json,
    /// For MCP calls: the server name.
    pub mcp_server: Option<String>,
    /// For MCP calls: the remote tool name.
    pub mcp_tool: Option<String>,
    /// Declared classification of an MCP tool (`read_only` | `write` |
    /// `external`); undeclared/`None` defaults to ask.
    pub mcp_class: Option<McpClass>,
}

impl ToolCallRequest {
    pub fn builtin(tool: Tool, arguments: crate::json::Json) -> ToolCallRequest {
        ToolCallRequest {
            tool,
            arguments,
            mcp_server: None,
            mcp_tool: None,
            mcp_class: None,
        }
    }
}

/// MCP tool classification (build plan §2 "Skills, MCPs").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClass {
    ReadOnly,
    Write,
    External,
}

impl McpClass {
    pub fn parse(s: &str) -> Option<McpClass> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "read-only" => Some(McpClass::ReadOnly),
            "write" => Some(McpClass::Write),
            "external" => Some(McpClass::External),
            _ => None,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            McpClass::ReadOnly => "read_only",
            McpClass::Write => "write",
            McpClass::External => "external",
        }
    }
}

/// Context needed to classify and bound a tool call.
#[derive(Debug, Clone)]
pub struct PolicyContext {
    pub role: Role,
    pub mode: PermissionMode,
    /// Session id (for `A` approval lookups/persistence).
    pub session: u32,
    /// The session's canonical project root.
    pub project_root: std::path::PathBuf,
    /// The task workspace root (`<task>/repo`), if a task is active.
    pub workspace_root: Option<std::path::PathBuf>,
    /// Whether an isolated task workspace is active (promotion gate).
    pub has_task_workspace: bool,
}

/// The normalized target key used for `A` approvals (wraps a `String` so the
/// type is visible in signatures).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetKey(pub String);

impl TargetKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The decision for one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Proceed without prompting.
    Allow,
    /// Ask the user. `can_always` is false for rows 10, 13, 14, 15.
    Ask {
        class: ActionClass,
        target_key: String,
        can_always: bool,
    },
    /// Refused (hard boundary or role capability).
    Deny { class: ActionClass, reason: String },
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allow)
    }
    pub fn is_denied(&self) -> bool {
        matches!(self, Decision::Deny { .. })
    }
    pub fn needs_ask(&self) -> bool {
        matches!(self, Decision::Ask { .. })
    }
}

/// Normalize a shell command string for `A` target keys: collapse whitespace.
pub fn normalize_command(cmd: &str) -> String {
    cmd.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract the host from a URL (`scheme://host[:port]/path`) for network `A`
/// keys. Falls back to the trimmed string.
pub fn url_host(url: &str) -> String {
    let s = url.trim();
    let after_scheme = match s.find("://") {
        Some(i) => &s[i + 3..],
        None => s,
    };
    let hostport = after_scheme.split('/').next().unwrap_or(after_scheme);
    // Strip userinfo.
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    // Strip port unless it is non-default (keep host:port distinct so a
    // different service on the same host is not implicitly approved).
    hostport.to_ascii_lowercase()
}

/// The target key for `A` (build plan §2 "Confirmed `A` target scope").
pub fn target_key_for(req: &ToolCallRequest, ctx: &PolicyContext) -> String {
    match req.tool {
        Tool::Read | Tool::Grep | Tool::Glob => req
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "*".to_string()),
        Tool::Write | Tool::Edit => req
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| relative_target(ctx, s))
            .unwrap_or_else(|| "?".to_string()),
        Tool::Bash => req
            .arguments
            .get("command")
            .and_then(|v| v.as_str())
            .map(normalize_command)
            .unwrap_or_else(|| "?".to_string()),
        Tool::RunCheck => req
            .arguments
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string(),
        Tool::ListChecks | Tool::VerifyDiff => "*".to_string(),
        Tool::WritePlan => req
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| relative_target(ctx, s))
            .unwrap_or_else(|| "?".to_string()),
        Tool::DelegateCoder => "*".to_string(),
        Tool::Fetch => req
            .arguments
            .get("url")
            .and_then(|v| v.as_str())
            .map(url_host)
            .unwrap_or_else(|| "?".to_string()),
    }
}

/// Normalize a path argument to a project-relative path when it lies under
/// the project root (or workspace root); otherwise keep it normalized.
fn relative_target(ctx: &PolicyContext, raw: &str) -> String {
    let p = std::path::Path::new(raw);
    if let Ok(stripped) = p.strip_prefix(&ctx.project_root) {
        if let Some(n) = crate::roles::normalize_rel(&stripped.to_string_lossy()) {
            return n;
        }
    }
    if let Some(ws) = &ctx.workspace_root {
        if let Ok(stripped) = p.strip_prefix(ws) {
            if let Some(n) = crate::roles::normalize_rel(&stripped.to_string_lossy()) {
                return n;
            }
        }
    }
    crate::roles::normalize_rel(raw).unwrap_or_else(|| raw.trim().to_string())
}

/// Hard boundary: reading/printing secret values is denied in every mode.
/// Flags reads whose target names a `.env` file (`.env`, `.env.local`, …) or
/// a `.harness` directory.
fn secret_target_reason(req: &ToolCallRequest) -> Option<String> {
    let raw = req
        .arguments
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    for part in raw.split(|c| c == '/' || c == '\\') {
        let p = part.trim_matches('"').trim_matches('\'');
        if p == ".env" || p.starts_with(".env.") || p == ".harness" {
            return Some(format!(
                "reading secret values is denied in every mode (path contains '{part}')"
            ));
        }
    }
    None
}

/// Compute the class of a built-in call, together with a possible hard-deny
/// reason (checked by the gate before mode logic).
fn classify_builtin(req: &ToolCallRequest, ctx: &PolicyContext) -> (ActionClass, Option<String>) {
    match req.tool {
        Tool::Read | Tool::Grep | Tool::Glob | Tool::ListChecks | Tool::VerifyDiff => {
            // Hard boundary: reading/printing secret values is denied in every
            // mode. `.env` files carry runtime secrets and `~/.harness` holds
            // stored approvals/config — neither may be read by the model.
            if matches!(req.tool, Tool::Read | Tool::Grep) {
                if let Some(reason) = secret_target_reason(req) {
                    return (ActionClass::OutOfBounds, Some(reason));
                }
            }
            (ActionClass::ReadOnly, None)
        }
        Tool::RunCheck => (ActionClass::CheckRun, None),
        Tool::Write | Tool::Edit => {
            let raw = req
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Role write-scope check: Planner → Plans/ only, Coder → workspace.
            let policy = RolePolicy::for_role(ctx.role);
            match ctx.role {
                Role::Planner => {
                    if policy
                        .check_write(&ctx.project_root, None, raw)
                        .is_ok()
                    {
                        (ActionClass::WorkspaceWrite, None)
                    } else {
                        // Writing outside Plans/ is out-of-bounds for Planner.
                        (
                            ActionClass::OutOfBounds,
                            Some(format!(
                                "Planner may only write beneath Plans/ (got '{raw}')"
                            )),
                        )
                    }
                }
                Role::Coder => match &ctx.workspace_root {
                    Some(ws) => {
                        // Relative paths resolve against the workspace root;
                        // absolute paths are accepted only when they already
                        // lie inside it (strip the prefix first).
                        let rel: Option<String> = {
                            let p = std::path::Path::new(raw);
                            if p.is_absolute() {
                                p.strip_prefix(ws)
                                    .ok()
                                    .and_then(|r| crate::roles::normalize_rel(&r.to_string_lossy()))
                            } else {
                                crate::roles::normalize_rel(raw)
                            }
                        };
                        match rel {
                            Some(norm) if crate::roles::path_within(&ws.join(&norm), ws) => {
                                (ActionClass::WorkspaceWrite, None)
                            }
                            _ => (
                                ActionClass::OutOfBounds,
                                Some(format!(
                                    "Coder may only write inside the task workspace (got '{raw}')"
                                )),
                            ),
                        }
                    }
                    None => (
                        ActionClass::OutOfBounds,
                        Some(format!(
                            "Coder has no task workspace; refusing write to '{raw}'"
                        )),
                    ),
                },
                Role::Manager => (
                    ActionClass::OutOfBounds,
                    Some("Manager cannot write project files".to_string()),
                ),
            }
        }
        Tool::Bash => {
            let cmd = req
                .arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // `rm` inside the workspace is row 3 (destructive-in-workspace, ask).
            let class = classify_shell(cmd);
            let class = if class == ActionClass::Shell && is_workspace_mutating(cmd) {
                ActionClass::WorkspaceWriteDestructive
            } else {
                class
            };
            // Forbidden git (row 15) is decided in `Policy::check` so that
            // `permissions.destructive_git_policy = "ask"` can downgrade it to
            // a per-call prompt (never `A`); the default is a hard deny.
            (class, None)
        }
        Tool::WritePlan => {
            let raw = req
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let policy = RolePolicy::for_role(ctx.role);
            if ctx.role != Role::Planner {
                return (
                    ActionClass::OutOfBounds,
                    Some(format!(
                        "role '{}' cannot write plan files",
                        ctx.role.key()
                    )),
                );
            }
            match policy.check_write(&ctx.project_root, None, raw) {
                Ok(_) => (ActionClass::WorkspaceWrite, None),
                Err(e) => (ActionClass::OutOfBounds, Some(e.to_string())),
            }
        }
        Tool::DelegateCoder => (ActionClass::ReadOnly, None), // capability-checked by role
        Tool::Fetch => {
            let url = req.arguments.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if url.to_ascii_lowercase().contains("deploy") || url.to_ascii_lowercase().contains("publish") {
                (ActionClass::Deploy, None)
            } else {
                (ActionClass::External, None)
            }
        }
    }
}

/// The runtime policy gate.
#[derive(Debug, Clone)]
pub struct Policy {
    pub ctx: PolicyContext,
    /// Destructive git policy: "deny" (default) or "ask".
    pub destructive_git_policy: String,
    /// `permissions.allow_workspace_writes`: auto-allow workspace writes in
    /// Non-destructive mode (default true).
    pub allow_workspace_writes: bool,
    /// `permissions.allow_configured_checks`: auto-allow configured checks in
    /// Non-destructive mode (default true).
    pub allow_configured_checks: bool,
    /// `permissions.allow_readonly_shell`: auto-allow read-only shell commands
    /// in Non-destructive mode (default true).
    pub allow_readonly_shell: bool,
    /// Session approvals helper (loads `approvals.json`).
    pub store: Option<SessionStore>,
    /// In-memory approvals loaded for this session.
    pub approvals: Vec<crate::session::Approval>,
}

impl Policy {
    pub fn new(ctx: PolicyContext) -> Policy {
        Policy {
            ctx,
            destructive_git_policy: "deny".to_string(),
            allow_workspace_writes: true,
            allow_configured_checks: true,
            allow_readonly_shell: true,
            store: None,
            approvals: Vec::new(),
        }
    }

    /// Attach the session store and load the session-local `A` approvals.
    pub fn with_session_store(mut self, store: SessionStore) -> Result<Policy> {
        self.approvals = store.load_approvals(self.ctx.session).unwrap_or_default();
        self.store = Some(store);
        Ok(self)
    }

    /// Replace the in-memory approval list (tests / after external updates).
    pub fn set_approvals(&mut self, approvals: Vec<crate::session::Approval>) {
        self.approvals = approvals;
    }

    /// Is `(tool, target)` already approved for this session (`A`)?
    pub fn is_always_approved(&self, tool: &str, target: &str) -> bool {
        self.approvals.iter().any(|a| a.matches(tool, target))
    }

    /// Persist an `A` (always) approval for the current session. Refuses for
    /// classes where `A` is never offered.
    pub fn persist_always(&mut self, tool: &str, target: &str, class: ActionClass) -> Result<bool> {
        if class.no_always() {
            return Err(HarnessError::other(format!(
                "'always' is never offered for {} actions",
                class.key()
            )));
        }
        let approval = crate::session::Approval::new(tool, target);
        if self.approvals.iter().any(|a| a.matches(tool, target)) {
            return Ok(false);
        }
        self.approvals.push(approval.clone());
        if let Some(store) = &self.store {
            store.add_approval(self.ctx.session, approval)?;
        }
        Ok(true)
    }

    /// Evaluate one call (build plan §6). Never executes anything.
    pub fn check(&self, req: &ToolCallRequest) -> Decision {
        // ---- MCP calls (row 11) ------------------------------------------
        if let Some(server) = &req.mcp_server {
            let tool_name = req.mcp_tool.as_deref().unwrap_or("?");
            let full = format!("mcp:{server}/{tool_name}");
            // MCP tools are not in the built-in allowlist; the role must be
            // allowed to call MCP at all. Only roles with network/external or
            // read scope may: Planner and Manager may call read_only MCP
            // tools; Coder may call any MCP tool that passes the gate below.
            if self.ctx.role == Role::Planner && req.mcp_class != Some(McpClass::ReadOnly) {
                return Decision::Deny {
                    class: ActionClass::OutOfBounds,
                    reason: format!(
                        "Planner may only use read_only MCP tools (got {full}: {:?})",
                        req.mcp_class
                    ),
                };
            }
            let target = format!("{server}/{tool_name}");
            let class = match req.mcp_class {
                Some(McpClass::ReadOnly) => ActionClass::ReadOnly,
                Some(McpClass::Write) | None => ActionClass::Mcp,
                Some(McpClass::External) => ActionClass::External,
            };
            // Undeclared defaults to ask; declared read_only may be auto in
            // non-destructive/auto; write defaults to ask in every mode.
            let needs_ask = match self.ctx.mode {
                PermissionMode::Auto => match req.mcp_class {
                    Some(McpClass::ReadOnly) => false,
                    _ => true,
                },
                PermissionMode::NonDestructive => match req.mcp_class {
                    Some(McpClass::ReadOnly) => false,
                    _ => true,
                },
                PermissionMode::Ask => true,
            };
            if !needs_ask {
                return Decision::Allow;
            }
            if self.is_always_approved(&full, &target) {
                return Decision::Allow;
            }
            return Decision::Ask {
                class,
                target_key: target,
                can_always: true,
            };
        }

        let policy = RolePolicy::for_role(self.ctx.role);
        // ---- capability check (hard limit in every mode) -----------------
        if !policy.may_use_tool(req.tool) {
            return Decision::Deny {
                class: ActionClass::OutOfBounds,
                reason: format!(
                    "role '{}' cannot use tool '{}'",
                    self.ctx.role.key(),
                    req.tool.name()
                ),
            };
        }
        // Shell/check capability.
        if req.tool == Tool::Bash && !policy.may_run_shell() {
            return Decision::Deny {
                class: ActionClass::OutOfBounds,
                reason: format!("role '{}' cannot run shell commands", self.ctx.role.key()),
            };
        }
        if matches!(req.tool, Tool::RunCheck | Tool::ListChecks) && !policy.may_run_checks() {
            return Decision::Deny {
                class: ActionClass::OutOfBounds,
                reason: format!("role '{}' cannot run checks", self.ctx.role.key()),
            };
        }
        if req.tool == Tool::DelegateCoder && !self.ctx.role.can_delegate(Role::Coder) {
            return Decision::Deny {
                class: ActionClass::OutOfBounds,
                reason: format!("role '{}' cannot delegate", self.ctx.role.key()),
            };
        }

        // ---- classification + hard denies --------------------------------
        let (class, hard_reason) = classify_builtin(req, &self.ctx);
        if let Some(reason) = hard_reason {
            return Decision::Deny {
                class,
                reason: format!("denied: {reason}"),
            };
        }
        if class.is_hard_deny() {
            return Decision::Deny {
                class,
                reason: format!("denied: {} actions are never allowed", class.key()),
            };
        }
        if class == ActionClass::ForbiddenGit {
            // Policy override "ask" still applies only if configured; by
            // default deny in all modes.
            if self.destructive_git_policy != "ask" {
                return Decision::Deny {
                    class,
                    reason: "denied: forbidden git operations are denied in all modes (permissions.destructive_git_policy = \"deny\")".into(),
                };
            }
            let target = target_key_for(req, &self.ctx);
            return Decision::Ask {
                class,
                target_key: target,
                can_always: false,
            };
        }
        if class.is_destructive_system() {
            // Row 14: destructive system ops are denied by default and never
            // auto in any mode; `A` is never offered (build plan §6).
            return Decision::Deny {
                class,
                reason: "denied: destructive system operations are denied in every mode".into(),
            };
        }

        let target = target_key_for(req, &self.ctx);
        // ---- standing approval (`A`) -------------------------------------
        if !class.no_always() && self.is_always_approved(req.tool.name(), &target) {
            return Decision::Allow;
        }

        // ---- mode logic ---------------------------------------------------
        let ask = match self.ctx.mode {
            PermissionMode::Auto => {
                // No per-action prompts within capabilities; deploy (row 10)
                // and remote git writes (row 9) still prompt (never auto).
                matches!(class, ActionClass::Deploy | ActionClass::ExternalDestructive)
            }
            PermissionMode::NonDestructive => match class {
                ActionClass::ReadOnly | ActionClass::WorkspaceGitWrite => false,
                ActionClass::WorkspaceWrite => !self.allow_workspace_writes,
                ActionClass::CheckRun => !self.allow_configured_checks,
                ActionClass::ShellReadOnly => !self.allow_readonly_shell,
                _ => true,
            },
            PermissionMode::Ask => true,
        };
        if ask {
            Decision::Ask {
                class,
                target_key: target,
                can_always: !class.no_always(),
            }
        } else {
            Decision::Allow
        }
    }

    /// Evaluate a shell command string directly (used by the executor and
    /// tests): builds a `bash` call request.
    pub fn check_shell(&self, command: &str) -> Decision {
        let req = ToolCallRequest::builtin(
            Tool::Bash,
            crate::json::Json::obj(vec![("command", crate::json::Json::str(command))]),
        );
        self.check(&req)
    }

    /// Evaluate a file write directly (`write`/`edit` for non-Planner tools,
    /// `write_plan` for Planner).
    pub fn check_write(&self, raw_path: &str, plan: bool) -> Decision {
        let tool = if plan || self.ctx.role == Role::Planner {
            Tool::WritePlan
        } else {
            Tool::Write
        };
        let req = ToolCallRequest::builtin(
            tool,
            crate::json::Json::obj(vec![("path", crate::json::Json::str(raw_path))]),
        );
        self.check(&req)
    }
}

/// Apply the user's answer to an `Ask` decision.
///
/// - `y` → allowed for this call only.
/// - `n` → denied.
/// - `a` → allowed and, when `can_always` is true, persisted as a session-local
///   `A` approval `(tool, target)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Always,
    /// A per-call approval that is granted only for this invocation, never
    /// persisted (`A` not offered).
    YesOnce,
}

impl Answer {
    /// Parse a single prompt character (`y`/`n`/`a`). Returns `None` for
    /// anything else (caller re-prompts).
    pub fn parse(input: &str) -> Option<Answer> {
        match input.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => Some(Answer::Yes),
            "n" | "no" => Some(Answer::No),
            "a" | "always" => Some(Answer::Always),
            _ => None,
        }
    }
}

/// Result of applying an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub allowed: bool,
    /// True when an `A` approval was newly persisted.
    pub persisted: bool,
}

impl Policy {
    /// Apply an answer for `decision` on `req`.
    pub fn apply_answer(
        &mut self,
        req: &ToolCallRequest,
        decision: &Decision,
        answer: Answer,
    ) -> Result<Resolved> {
        match decision {
            Decision::Allow => Ok(Resolved {
                allowed: true,
                persisted: false,
            }),
            Decision::Deny { .. } => Ok(Resolved {
                allowed: false,
                persisted: false,
            }),
            Decision::Ask {
                class,
                target_key,
                can_always,
            } => match answer {
                Answer::Yes | Answer::YesOnce => Ok(Resolved {
                    allowed: true,
                    persisted: false,
                }),
                Answer::No => Ok(Resolved {
                    allowed: false,
                    persisted: false,
                }),
                Answer::Always => {
                    if !*can_always {
                        return Err(HarnessError::other(format!(
                            "'always' is not offered for {} actions; answer y (once) or n",
                            class.key()
                        )));
                    }
                    let tool_key = match &req.mcp_server {
                        Some(server) => format!(
                            "mcp:{}/{}",
                            server,
                            req.mcp_tool.as_deref().unwrap_or("?")
                        ),
                        None => req.tool.name().to_string(),
                    };
                    let persisted = self.persist_always(&tool_key, target_key, *class)?;
                    Ok(Resolved {
                        allowed: true,
                        persisted,
                    })
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Built-in tool definitions (JSON schemas for the model)
// ---------------------------------------------------------------------------

/// JSON-schema tool definition for a built-in tool.
pub fn tool_def(tool: Tool) -> crate::client::ToolDef {
    use crate::json::Json;
    let obj = |props: Vec<(&str, Json)>, required: Vec<&str>| {
        Json::obj(vec![
            ("type", Json::str("object")),
            ("properties", Json::Obj(props.into_iter().map(|(k, v)| (k.to_string(), v)).collect())),
            (
                "required",
                Json::Arr(required.into_iter().map(Json::str).collect()),
            ),
        ])
    };
    let s = |desc: &str| Json::obj(vec![("type", Json::str("string")), ("description", Json::str(desc))]);
    let name = tool.name();
    let (description, parameters) = match tool {
        Tool::Read => (
            "Read a text file (relative to the workspace/project root). Returns up to max_bytes.",
            obj(
                vec![
                    ("path", s("File path")),
                    ("max_bytes", Json::obj(vec![("type", Json::str("integer")), ("description", Json::str("Maximum bytes to return (default 65536)"))])),
                ],
                vec!["path"],
            ),
        ),
        Tool::Grep => (
            "Search file contents with a regular expression.",
            obj(
                vec![
                    ("pattern", s("Regular expression")),
                    ("path", s("Directory or file to search (default '.')")),
                ],
                vec!["pattern"],
            ),
        ),
        Tool::Glob => (
            "List files matching a glob pattern (supports * and **).",
            obj(vec![("pattern", s("Glob pattern, e.g. src/**/*.rs"))], vec!["pattern"]),
        ),
        Tool::Write => (
            "Create or overwrite a file inside the task workspace.",
            obj(
                vec![("path", s("Workspace-relative file path")), ("content", s("Full file content"))],
                vec!["path", "content"],
            ),
        ),
        Tool::Edit => (
            "Replace an exact text occurrence in a workspace file.",
            obj(
                vec![
                    ("path", s("Workspace-relative file path")),
                    ("old", s("Exact text to replace")),
                    ("new", s("Replacement text")),
                ],
                vec!["path", "old", "new"],
            ),
        ),
        Tool::Bash => (
            "Run a shell command inside the task workspace (subject to permission policy).",
            obj(vec![("command", s("Command line"))], vec!["command"]),
        ),
        Tool::RunCheck => (
            "Run one configured verification check from the project's harness.toml.",
            obj(vec![("name", s("Check name from list_checks"))], vec!["name"]),
        ),
        Tool::ListChecks => ("List configured verification checks (name + command).", obj(vec![], vec![])),
        Tool::VerifyDiff => (
            "Summarize the task diff vs the baseline (files added/modified/deleted, +n/-m, capped unified diff).",
            obj(vec![], vec![]),
        ),
        Tool::WritePlan => (
            "Write the agreed plan file beneath Plans/ (Planner only).",
            obj(
                vec![("path", s("Plan path beneath Plans/, e.g. Plans/my-plan.md")), ("content", s("Plan markdown"))],
                vec!["path", "content"],
            ),
        ),
        Tool::DelegateCoder => (
            "Delegate one focused implementation task to the Coder (Manager only). Provide the brief and acceptance criteria.",
            obj(
                vec![
                    ("brief", s("Detailed task brief including acceptance criteria")),
                    ("acceptance_criteria", s("Explicit acceptance criteria (one per line)")) ,
                ],
                vec!["brief"],
            ),
        ),
        Tool::Fetch => (
            "Fetch a URL over the network (subject to permission policy; host-scoped approvals).",
            obj(vec![("url", s("URL to fetch"))], vec!["url"]),
        ),
    };
    crate::client::ToolDef {
        name: name.to_string(),
        description: description.to_string(),
        parameters,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Json;
    use crate::paths::{ensure_dir_private, HarnessPaths};
    use crate::session::Approval;

    fn ctx(role: Role, mode: PermissionMode) -> PolicyContext {
        PolicyContext {
            role,
            mode,
            session: 1,
            project_root: std::path::PathBuf::from("/tmp/proj"),
            workspace_root: Some(std::path::PathBuf::from("/tmp/ws/repo")),
            has_task_workspace: true,
        }
    }

    fn bash(cmd: &str) -> ToolCallRequest {
        ToolCallRequest::builtin(
            Tool::Bash,
            Json::obj(vec![("command", Json::str(cmd))]),
        )
    }

    fn write(path: &str) -> ToolCallRequest {
        ToolCallRequest::builtin(
            Tool::Write,
            Json::obj(vec![("path", Json::str(path)), ("content", Json::str("x"))]),
        )
    }

    #[test]
    fn classification_table_rows() {
        assert_eq!(classify_shell("ls -la"), ActionClass::ShellReadOnly);
        assert_eq!(classify_shell("cat README.md"), ActionClass::ShellReadOnly);
        assert_eq!(classify_shell("grep -r foo src"), ActionClass::ShellReadOnly);
        assert_eq!(classify_shell("wc -l src/main.rs"), ActionClass::ShellReadOnly);
        assert_eq!(classify_shell("find . -name '*.rs'"), ActionClass::ShellReadOnly);
        assert_eq!(classify_shell("sed -i 's/a/b/' f"), ActionClass::Shell);
        assert_eq!(classify_shell("find . -delete"), ActionClass::Shell);
        assert_eq!(classify_shell("cargo build"), ActionClass::Shell);
        assert_eq!(classify_shell("python3 script.py"), ActionClass::Shell);
        // Row 7 git write inside workspace.
        assert_eq!(classify_shell("git add -A"), ActionClass::WorkspaceGitWrite);
        assert_eq!(classify_shell("git commit -m x"), ActionClass::WorkspaceGitWrite);
        assert_eq!(classify_shell("git status"), ActionClass::ReadOnly);
        assert_eq!(classify_shell("git diff HEAD"), ActionClass::ReadOnly);
        // Row 8 external.
        assert_eq!(classify_shell("curl https://example.com"), ActionClass::External);
        assert_eq!(classify_shell("pip install requests"), ActionClass::External);
        assert_eq!(classify_shell("npm install"), ActionClass::External);
        assert_eq!(classify_shell("cargo add serde"), ActionClass::External);
        // Row 9 remote git writes.
        assert_eq!(classify_shell("git push origin main"), ActionClass::ExternalDestructive);
        assert_eq!(classify_shell("git push --force origin main"), ActionClass::ExternalDestructive);
        // Row 14 destructive system ops.
        assert_eq!(classify_shell("rm -rf /"), ActionClass::Destructive);
        assert_eq!(classify_shell("sudo apt-get install x"), ActionClass::Destructive);
        assert_eq!(classify_shell("kill -9 1234"), ActionClass::Destructive);
        assert_eq!(classify_shell("systemctl restart nginx"), ActionClass::Destructive);
        assert_eq!(classify_shell("chmod 777 /etc/passwd"), ActionClass::Destructive);
        // Row 15 forbidden git.
        assert_eq!(classify_shell("git reset --hard"), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("git clean -fdx"), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("git stash"), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("git checkout -- ."), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("git restore ."), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("git branch -D old"), ActionClass::ForbiddenGit);
        // Chained commands take the worst segment.
        assert_eq!(classify_shell("ls && git reset --hard"), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("echo ok; curl https://x"), ActionClass::External);
    }

    #[test]
    fn shell_classification_edges_chains_substitutions_quotes_redirects() {
        // Destructive system ops are recognized in every position, not only
        // when the command starts with `rm`.
        assert_eq!(classify_shell("cd x && rm -rf /"), ActionClass::Destructive);
        assert_eq!(classify_shell("true; rm -rf /etc"), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf /var/lib/x"), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf \"/var/lib/x\""), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf \"$HOME\""), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf \"$HOME/\""), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf \"~\""), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf '~'"), ActionClass::Destructive);
        assert_eq!(classify_shell("rm -rf ~/projects"), ActionClass::Destructive);
        // Boundary-aware: `/varxxx` is not `/var`.
        assert_eq!(classify_shell("rm -rf /varxxx"), ActionClass::Shell);
        // Command substitution and backticks are classified by inner command.
        assert_eq!(classify_shell("echo $(rm -rf /)"), ActionClass::Destructive);
        assert_eq!(classify_shell("echo `git reset --hard`"), ActionClass::ForbiddenGit);
        assert_eq!(classify_shell("ls $(git status)"), ActionClass::ReadOnly);
        // `sh -c` nested scripts are classified by their content.
        assert_eq!(classify_shell("sh -c 'rm -rf /'"), ActionClass::Destructive);
        assert_eq!(classify_shell("bash -lc \"git reset --hard\""), ActionClass::ForbiddenGit);
        // A nested shell script is conservative by design: at least `Shell`.
        assert_eq!(classify_shell("sh -c 'ls -la'"), ActionClass::Shell);
        // Output redirection writes a file: not read-only.
        assert_eq!(classify_shell("echo hi > out.txt"), ActionClass::Shell);
        assert_eq!(classify_shell("cat a.txt >> b.txt"), ActionClass::Shell);
        // File-descriptor duplication is not a file write.
        assert_eq!(classify_shell("ls 2>&1"), ActionClass::ShellReadOnly);
    }

    #[test]
    fn workspace_mutating_rm_is_destructive_in_workspace_in_any_position() {
        // Row 3: `rm`/`mv` anywhere in a chained or nested command ask in
        // Non-destructive mode (not auto-allowed as plain `Shell` would not
        // be — both ask, but the recorded class must be the destructive row).
        let p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        for cmd in [
            "rm -rf target",
            "cd sub && rm -f file.txt",
            "echo hi; rm file.txt",
            "sh -c 'rm file.txt'",
            "echo $(rm file.txt)",
            "mv a.txt b.txt",
            "true && mv a.txt b.txt",
        ] {
            assert!(
                matches!(p.check_shell(cmd), Decision::Ask { class, .. } if class == ActionClass::WorkspaceWriteDestructive),
                "expected workspace-write-destructive ask for `{cmd}`, got {:?}",
                p.check_shell(cmd)
            );
        }
    }

    #[test]
    fn destructive_git_policy_deny_default_and_ask_downgrades_to_prompt() {
        // Default: row 15 is a hard deny in every mode.
        let p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        assert!(p.check_shell("git reset --hard").is_denied());
        // With `destructive_git_policy = "ask"` it becomes a per-call prompt,
        // never `A`.
        let mut pa = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        pa.destructive_git_policy = "ask".to_string();
        let d = pa.check_shell("git reset --hard");
        assert!(
            matches!(d, Decision::Ask { can_always: false, .. }),
            "expected non-A ask, got {d:?}"
        );
        // The ask is honored per call only: `y` allows, `a` is refused.
        let req = bash("git reset --hard");
        let resolved = pa.apply_answer(&req, &d, Answer::Yes).unwrap();
        assert!(resolved.allowed && !resolved.persisted);
        assert!(pa.apply_answer(&req, &d, Answer::Always).is_err());
        // `deny` stays a hard deny in Auto and Ask modes too.
        for mode in [PermissionMode::Ask, PermissionMode::Auto] {
            let p = Policy::new(ctx(Role::Coder, mode));
            assert!(p.check_shell("git reset --hard").is_denied());
        }
    }

    #[test]
    fn reading_secret_files_is_a_hard_denial_in_every_mode() {
        for mode in [PermissionMode::Ask, PermissionMode::Auto, PermissionMode::NonDestructive] {
            let p = Policy::new(ctx(Role::Coder, mode));
            for path in [".env", ".env.local", "config/.env", ".harness/config.toml"] {
                let r = ToolCallRequest::builtin(
                    Tool::Read,
                    Json::obj(vec![("path", Json::str(path))]),
                );
                let d = p.check(&r);
                assert!(
                    d.is_denied(),
                    "mode {mode:?}: read '{path}' must be denied, got {d:?}"
                );
                let g = ToolCallRequest::builtin(
                    Tool::Grep,
                    Json::obj(vec![("pattern", Json::str("KEY")), ("path", Json::str(path))]),
                );
                assert!(
                    p.check(&g).is_denied(),
                    "mode {mode:?}: grep '{path}' must be denied"
                );
            }
            // Ordinary files still read fine.
            let ok = ToolCallRequest::builtin(
                Tool::Read,
                Json::obj(vec![("path", Json::str("src/main.rs"))]),
            );
            assert!(p.check(&ok).is_allowed() || p.check(&ok).needs_ask());
            // A name that merely contains `.env` as a substring is not a target.
            let other = ToolCallRequest::builtin(
                Tool::Read,
                Json::obj(vec![("path", Json::str("docs/environment.md"))]),
            );
            assert!(!p.check(&other).is_denied(), "unrelated path must not be denied");
        }
    }

    #[test]
    fn config_permission_flags_gate_non_destructive_auto_allow() {
        // Defaults auto-allow workspace writes, configured checks, and
        // read-only shell in Non-destructive mode.
        let p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        let w = write("/tmp/ws/repo/a.rs");
        assert!(p.check(&w).is_allowed());
        let rc = ToolCallRequest::builtin(Tool::RunCheck, Json::obj(vec![("name", Json::str("build"))]));
        assert!(p.check(&rc).is_allowed());
        assert!(p.check_shell("ls -la").is_allowed());

        // Turning each flag off turns those safe rows into prompts.
        let mut no_writes = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        no_writes.allow_workspace_writes = false;
        assert!(matches!(no_writes.check(&w), Decision::Ask { .. }));

        let mut no_checks = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        no_checks.allow_configured_checks = false;
        assert!(matches!(no_checks.check(&rc), Decision::Ask { .. }));

        let mut no_ro_shell = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        no_ro_shell.allow_readonly_shell = false;
        assert!(matches!(no_ro_shell.check_shell("ls -la"), Decision::Ask { .. }));
        // Other modes are unaffected by the flags.
        let mut ask = Policy::new(ctx(Role::Coder, PermissionMode::Ask));
        ask.allow_workspace_writes = false;
        assert!(matches!(ask.check(&w), Decision::Ask { .. }));
        let mut auto = Policy::new(ctx(Role::Coder, PermissionMode::Auto));
        auto.allow_workspace_writes = false;
        assert!(auto.check(&w).is_allowed());
    }

    #[test]
    fn non_destructive_mode_auto_and_ask() {
        // Coder in Non-destructive: workspace write auto, rm ask, shell ask,
        // read-only shell auto, network ask, forbidden git deny.
        let p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        let ws_write = ToolCallRequest::builtin(
            Tool::Write,
            Json::obj(vec![
                ("path", Json::str("/tmp/ws/repo/src/a.rs")),
                ("content", Json::str("x")),
            ]),
        );
        assert!(p.check(&ws_write).is_allowed());
        assert!(p.check_shell("ls -la").is_allowed());
        assert!(p.check_shell("git status").is_allowed());
        assert!(p.check_shell("git add -A").is_allowed());
        assert!(matches!(p.check_shell("cargo build"), Decision::Ask { .. }));
        assert!(matches!(p.check_shell("curl https://x.test"), Decision::Ask { .. }));
        assert!(matches!(p.check_shell("rm -rf target"), Decision::Ask { .. }));
        assert!(matches!(p.check_shell("git push origin main"), Decision::Ask { can_always: true, .. }));
        assert!(p.check_shell("git reset --hard").is_denied());
        assert!(p.check_shell("rm -rf /").is_denied());
        // Check-run is auto in non-destructive.
        let rc = ToolCallRequest::builtin(Tool::RunCheck, Json::obj(vec![("name", Json::str("build"))]));
        assert!(p.check(&rc).is_allowed());
        // Read-only shell: cat /etc is ask (#not read-only).
        assert!(matches!(p.check_shell("cat /etc/passwd"), Decision::Ask { .. }));
    }

    #[test]
    fn ask_mode_prompts_everything_but_respects_hard_denies() {
        let p = Policy::new(ctx(Role::Coder, PermissionMode::Ask));
        assert!(matches!(p.check_shell("ls"), Decision::Ask { .. }));
        assert!(matches!(p.check_shell("cargo build"), Decision::Ask { .. }));
        assert!(p.check_shell("git reset --hard").is_denied());
        assert!(p.check_shell("rm -rf /").is_denied());
        // Destructive system ops are denied in every mode (never a prompt).
        assert!(p.check_shell("kill -9 1").is_denied());
        // Forbidden git: denied by default in every mode.
        assert!(p.check_shell("git stash").is_denied());
    }

    #[test]
    fn auto_mode_never_asks_within_capabilities_but_keeps_hard_limits() {
        let p = Policy::new(ctx(Role::Coder, PermissionMode::Auto));
        assert!(p.check_shell("cargo build").is_allowed());
        assert!(p.check_shell("curl https://x.test").is_allowed());
        assert!(matches!(p.check_shell("git push origin main"), Decision::Ask { .. }));
        assert!(p.check_shell("git reset --hard").is_denied());
        assert!(p.check_shell("rm -rf /").is_denied());
        // Out-of-bounds write denied even in Auto.
        let oob = write("/etc/passwd");
        assert!(p.check(&oob).is_denied());
        // Role capability violations denied even in Auto.
        let planner = Policy::new(ctx(Role::Planner, PermissionMode::Auto));
        assert!(planner.check_shell("ls").is_denied());
        assert!(planner.check(&bash("ls")).is_denied());
        let manager = Policy::new(ctx(Role::Manager, PermissionMode::Auto));
        assert!(manager.check(&write("/tmp/ws/repo/a.rs")).is_denied());
        let coder = Policy::new(ctx(Role::Coder, PermissionMode::Auto));
        let delegate = ToolCallRequest::builtin(Tool::DelegateCoder, Json::obj(vec![("brief", Json::str("x"))]));
        assert!(coder.check(&delegate).is_denied());
    }

    #[test]
    fn planner_write_plan_only_under_plans() {
        let p = Policy::new(ctx(Role::Planner, PermissionMode::NonDestructive));
        let ok = ToolCallRequest::builtin(
            Tool::WritePlan,
            Json::obj(vec![
                ("path", Json::str("Plans/x.md")),
                ("content", Json::str("plan")),
            ]),
        );
        assert!(p.check(&ok).is_allowed());
        let bad = ToolCallRequest::builtin(
            Tool::WritePlan,
            Json::obj(vec![
                ("path", Json::str("src/main.rs")),
                ("content", Json::str("x")),
            ]),
        );
        assert!(p.check(&bad).is_denied());
        let traversal = ToolCallRequest::builtin(
            Tool::WritePlan,
            Json::obj(vec![
                ("path", Json::str("Plans/../src/main.rs")),
                ("content", Json::str("x")),
            ]),
        );
        assert!(p.check(&traversal).is_denied());
    }

    #[test]
    fn always_is_session_scoped_target_scoped_and_never_offered_for_hard_rows() {
        let mut p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        let req = bash("cargo build");
        let d = p.check(&req);
        let Decision::Ask { target_key, can_always, .. } = d.clone() else {
            panic!("expected ask, got {d:?}");
        };
        assert_eq!(target_key, "cargo build");
        assert!(can_always);
        let r = p.apply_answer(&req, &d, Answer::Always).unwrap();
        assert!(r.allowed && r.persisted);
        // Same command (whitespace-normalized) is now allowed for the session.
        assert!(p.check(&bash("cargo   build")).is_allowed());
        // A different command is still asked.
        assert!(matches!(p.check(&bash("cargo test")), Decision::Ask { .. }));
        // Persisted approvals are session-scoped: a different session's
        // policy starts without them.
        let other = Policy::new(PolicyContext { session: 2, ..ctx(Role::Coder, PermissionMode::NonDestructive) });
        assert!(!other.is_always_approved("bash", "cargo build"));
        // File-edit A is exactly path-scoped (exercised in Ask-first mode,
        // where every edit prompts).
        let mut pa2 = Policy::new(ctx(Role::Coder, PermissionMode::Ask));
        let f1 = write("/tmp/ws/repo/src/a.rs");
        let d1 = pa2.check(&f1);
        let Decision::Ask { target_key: tk, .. } = &d1 else { panic!("ask expected, got {d1:?}") };
        assert_eq!(tk, "src/a.rs");
        let _ = pa2.apply_answer(&f1, &d1, Answer::Always).unwrap();
        assert!(pa2.check(&write("/tmp/ws/repo/src/b.rs")).needs_ask());
        assert!(pa2.is_always_approved("write", "src/a.rs"));
        // A is never offered for deploy/external-destructive rows 10/13/14/15.
        let push = bash("git push origin main");
        let d = p.check(&push);
        let Decision::Ask { can_always, .. } = d else { panic!("push must ask") };
        assert!(can_always, "row 9 allows A");
        // Row 10 deploy (never auto, no A): a Fetch to a deploy URL from a
        // role without fetch capability is a capability denial; the class
        // itself never offers `A` (checked below via persist_always).
        let pa = Policy::new(ctx(Role::Coder, PermissionMode::Auto));
        assert!(pa.check_shell("git push origin main").needs_ask());
        // persist_always refuses no-always classes.
        let mut p2 = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        assert!(p2.persist_always("bash", "x", ActionClass::Deploy).is_err());
        assert!(p2.persist_always("bash", "x", ActionClass::Destructive).is_err());
        assert!(p2.persist_always("bash", "x", ActionClass::ForbiddenGit).is_err());
        assert!(p2.persist_always("bash", "x", ActionClass::OutOfBounds).is_err());
    }

    #[test]
    fn approvals_persist_to_session_store() {
        let root = std::env::temp_dir().join(format!("harness-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = HarnessPaths::at(root.join("home"));
        ensure_dir_private(&paths.sessions_dir()).unwrap();
        let store = SessionStore::new(paths.clone(), crate::redact::Redactor::new());
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let meta = store.create(&proj, PermissionMode::NonDestructive).unwrap();
        let mut p = Policy::new(PolicyContext {
            role: Role::Coder,
            mode: PermissionMode::NonDestructive,
            session: meta.id,
            project_root: proj.clone(),
            workspace_root: Some(root.join("ws/repo")),
            has_task_workspace: true,
        })
        .with_session_store(store.clone())
        .unwrap();
        let req = bash("cargo build");
        let d = p.check(&req);
        let _ = p.apply_answer(&req, &d, Answer::Always).unwrap();
        // Persisted on disk under the session's approvals.json.
        let loaded = store.load_approvals(meta.id).unwrap();
        assert_eq!(loaded, vec![Approval::new("bash", "cargo build")]);
        // A fresh policy for the same session loads it.
        let p2 = Policy::new(PolicyContext {
            role: Role::Coder,
            mode: PermissionMode::NonDestructive,
            session: meta.id,
            project_root: proj.clone(),
            workspace_root: Some(root.join("ws/repo")),
            has_task_workspace: true,
        })
        .with_session_store(store.clone())
        .unwrap();
        assert!(p2.check(&bash("cargo build")).is_allowed());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_classification_and_readonly_auto() {
        let mk = |class: Option<McpClass>| ToolCallRequest {
            tool: Tool::Fetch, // unused for MCP
            arguments: Json::obj(vec![]),
            mcp_server: Some("docs".into()),
            mcp_tool: Some("search".into()),
            mcp_class: class,
        };
        // Undeclared MCP tool defaults to ask in every mode.
        for mode in [PermissionMode::Auto, PermissionMode::NonDestructive, PermissionMode::Ask] {
            let p = Policy::new(ctx(Role::Coder, mode));
            assert!(p.check(&mk(None)).needs_ask(), "mode {mode}");
            assert!(p.check(&mk(Some(McpClass::Write))).needs_ask(), "mode {mode}");
        }
        // Declared read_only: auto in Auto and Non-destructive, ask in Ask.
        let p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        assert!(p.check(&mk(Some(McpClass::ReadOnly))).is_allowed());
        let p = Policy::new(ctx(Role::Coder, PermissionMode::Auto));
        assert!(p.check(&mk(Some(McpClass::ReadOnly))).is_allowed());
        let p = Policy::new(ctx(Role::Coder, PermissionMode::Ask));
        assert!(p.check(&mk(Some(McpClass::ReadOnly))).needs_ask());
        // Planner may only call read_only MCP tools.
        let p = Policy::new(ctx(Role::Planner, PermissionMode::NonDestructive));
        assert!(p.check(&mk(Some(McpClass::ReadOnly))).is_allowed());
        assert!(p.check(&mk(Some(McpClass::Write))).is_denied());
        assert!(p.check(&mk(None)).is_denied());
        // A for MCP is keyed server/tool.
        let mut p = Policy::new(ctx(Role::Coder, PermissionMode::NonDestructive));
        let req = mk(Some(McpClass::Write));
        let d = p.check(&req);
        let Decision::Ask { target_key, .. } = &d else { panic!() };
        assert_eq!(target_key, "docs/search");
        let _ = p.apply_answer(&req, &d, Answer::Always).unwrap();
        assert!(p.is_always_approved("mcp:docs/search", "docs/search"));
        assert!(p.check(&mk(Some(McpClass::Write))).is_allowed());
    }

    #[test]
    fn target_keys_and_normalizers() {
        assert_eq!(normalize_command("  cargo   build \n"), "cargo build");
        assert_eq!(url_host("https://Example.COM:8443/a/b?c=1"), "example.com:8443");
        assert_eq!(url_host("http://user@host.test/x"), "host.test");
        assert_eq!(url_host("host.test/path"), "host.test");
    }

    #[test]
    fn tool_defs_have_schemas_for_every_builtin() {
        for t in Tool::ALL {
            let d = tool_def(t);
            assert_eq!(d.name, t.name());
            assert!(!d.description.is_empty());
            let params = &d.parameters;
            assert_eq!(params.get("type").unwrap().as_str(), Some("object"));
            assert!(params.get("properties").is_some());
            assert!(params.get("required").is_some());
        }
    }
}
