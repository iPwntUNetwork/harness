//! Isolated task workspaces (build plan §4, Phase 3).
//!
//! A **task workspace** lives at `~/.harness/workspaces/<session>/<task>/`:
//!
//! ```text
//! <task>/
//!   repo/          # Git project: `git worktree add --detach <task>/repo HEAD` + dirty overlay
//!                  # Non-Git project: full copy of the project tree
//!   backup/        # pre-write backups of files overwritten during promotion
//!   workspace.json # record of the workspace (kind, project root, head, baseline ref, …)
//! ```
//!
//! **Git projects** (a `.git` file or directory at the project root):
//! 1. `git worktree add --detach <task>/repo HEAD` creates an isolated checkout
//!    without touching the original's index or worktree.
//! 2. The user's current on-disk state is overlaid: every modified / staged /
//!    deleted / renamed / untracked path reported by
//!    `git status --porcelain -z -uall` is copied (or deleted) in the task
//!    workspace. The original index is copied over the worktree's index so
//!    staged state matches too.
//! 3. The overlay is verified by comparing `git status --porcelain -z -uall` of
//!    the task workspace with the original's; a mismatch aborts with a clear
//!    error (never proceed on an unverified copy).
//!
//! **Non-Git projects**: the tree is copied into `<task>/repo`. Trees larger
//! than `limits.non_git_max_bytes` or `limits.non_git_max_files` are refused;
//! the caller may then opt into **in-place mode** (workspace `kind = "inplace"`,
//! no copy — the project root itself is the workspace) or abort.
//!
//! **Never destructive:** this module never runs stash/clean/reset/checkout/
//! restore against the user's project. Only `git worktree add/remove/list` and
//! read-only plumbing (`status`, `rev-parse`, `hash-object`, `diff`,
//! `ls-files`, `cat-file`, `apply --check/--index`) are used.
//!
//! **Baseline record** (`<task>/baseline.json` and a copy in session meta):
//! `{project_root, head_commit, files: {path: sha256}, timestamp}` — the
//! hashes cover the user's dirty/untracked files at workspace creation, so
//! promotion can detect whether the user changed those files since.
//!
//! **Promotion** (harness-owned; build plan §4.7): computes the task changes
//! versus the baseline, checks the baseline hashes of the user's originals
//! (change ⇒ conflict, never clobber), backs up overwritten files under
//! `<task>/backup/<n>/`, and applies copies (non-Git) or a context-checked
//! patch plus copies (Git). The caller decides whether to prompt per file
//! (Ask first / Non-destructive) or auto-apply (Auto approval); conflicts are
//! always reported and skipped.

use crate::error::{HarnessError, Result};
use crate::json::{self, Json};
use crate::paths::{ensure_dir_private, HarnessPaths};
use crate::proc::run_with_timeout;
use crate::session::now_unix;
use crate::sha256::sha256_file;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Default timeout for git plumbing commands.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Name for the project copy inside a task workspace directory.
pub const REPO_DIR: &str = "repo";
pub const BACKUP_DIR: &str = "backup";
pub const WORKSPACE_FILE: &str = "workspace.json";
pub const BASELINE_FILE: &str = "baseline.json";

// ---------------------------------------------------------------------------
// Workspace kinds
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceKind {
    /// Git project: worktree + overlay.
    GitWorktree,
    /// Non-Git project: full directory copy.
    NonGitCopy,
    /// Non-Git project edited in place (explicit user opt-in; no copy).
    InPlace,
}

impl WorkspaceKind {
    pub fn key(self) -> &'static str {
        match self {
            WorkspaceKind::GitWorktree => "git-worktree",
            WorkspaceKind::NonGitCopy => "non-git-copy",
            WorkspaceKind::InPlace => "in-place",
        }
    }
    pub fn parse(s: &str) -> Option<WorkspaceKind> {
        match s {
            "git-worktree" => Some(WorkspaceKind::GitWorktree),
            "non-git-copy" => Some(WorkspaceKind::NonGitCopy),
            "in-place" => Some(WorkspaceKind::InPlace),
            _ => None,
        }
    }
}

/// Persisted record of one task workspace (`<task>/workspace.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub session: u32,
    pub task: String,
    pub kind: WorkspaceKind,
    /// Canonical project root.
    pub project_root: String,
    /// Git HEAD commit at workspace creation (Git only).
    pub head_commit: Option<String>,
    /// Directory holding the editable copy (`<task>/repo`), or the project
    /// root itself for in-place mode.
    pub work_dir: String,
    /// Directory holding the baseline record.
    pub task_dir: String,
    pub created_at: u64,
}

impl WorkspaceInfo {
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("session", Json::uint(self.session as usize)),
            ("task", Json::str(&self.task)),
            ("kind", Json::str(self.kind.key())),
            ("project_root", Json::str(&self.project_root)),
            (
                "head_commit",
                match &self.head_commit {
                    Some(h) => Json::str(h),
                    None => Json::Null,
                },
            ),
            ("work_dir", Json::str(&self.work_dir)),
            ("task_dir", Json::str(&self.task_dir)),
            ("created_at", Json::uint(self.created_at as usize)),
        ])
    }

    pub fn from_json(v: &Json) -> Result<WorkspaceInfo> {
        let get_str = |k: &str| -> Result<String> {
            v.get(k)
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .ok_or_else(|| HarnessError::Other(format!("workspace.json: missing '{k}'")))
        };
        let kind_str = get_str("kind")?;
        let kind = WorkspaceKind::parse(&kind_str)
            .ok_or_else(|| HarnessError::Other(format!("workspace.json: bad kind '{kind_str}'")))?;
        Ok(WorkspaceInfo {
            session: v.get("session").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
            task: get_str("task")?,
            kind,
            project_root: get_str("project_root")?,
            head_commit: v
                .get("head_commit")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            work_dir: get_str("work_dir")?,
            task_dir: get_str("task_dir")?,
            created_at: v.get("created_at").and_then(|x| x.as_u64()).unwrap_or(0),
        })
    }
}

// ---------------------------------------------------------------------------
// Validation of relative paths
// ---------------------------------------------------------------------------

/// Normalize and validate a relative path from git output: must be relative,
/// must not escape (`..`), must not be absolute, must not be empty.
pub fn clean_rel_path(raw: &str) -> Option<String> {
    let p = Path::new(raw);
    if raw.is_empty() || p.is_absolute() {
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
            // ParentDir / RootDir / Prefix escape or are absolute → reject.
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Join a validated relative path under `base`.
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
    }
    p
}

// ---------------------------------------------------------------------------
// File helpers (symlink-aware, mirroring copies)
// ---------------------------------------------------------------------------

/// Copy a file, symlink, or directory tree `src` → `dst` preserving symlinks
/// (a symlink is recreated, not followed). Creates parent directories.
pub fn copy_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        let _ = fs::remove_file(dst);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)?;
        Ok(())
    } else if meta.is_dir() {
        fs::create_dir_all(dst)?;
        copy_dir_contents(src, dst)
    } else {
        let _ = fs::remove_file(dst);
        fs::copy(src, dst)?;
        Ok(())
    }
}

/// Copy all entries of directory `src` into existing directory `dst`.
pub fn copy_dir_contents(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        copy_path(&entry.path(), &dst.join(&name))?;
    }
    Ok(())
}

/// Remove a path if it exists (file, symlink, or directory tree).
fn remove_path(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Git plumbing (read-only + worktree add/remove only)
// ---------------------------------------------------------------------------

fn git(project_root: &Path, args: &[&str]) -> Result<String> {
    let out = run_with_timeout("git", args, Some(project_root), GIT_TIMEOUT)
        .map_err(|e| HarnessError::io("run git", e))?;
    if out.timed_out {
        return Err(HarnessError::other(format!(
            "git {} timed out after {}s in {}",
            args.join(" "),
            GIT_TIMEOUT.as_secs(),
            project_root.display()
        )));
    }
    if out.exit_code != 0 {
        return Err(HarnessError::other(format!(
            "git {} failed (exit {}): {}",
            args.join(" "),
            out.exit_code,
            out.stderr.trim()
        )));
    }
    Ok(out.stdout)
}

/// Does `dir` look like a Git work tree root (`.git` dir or file)?
pub fn is_git_project(dir: &Path) -> bool {
    dir.join(".git").exists()
}

/// Detect `git rev-parse --show-toplevel` for a directory (None when not a repo).
pub fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let out = run_with_timeout("git", &["rev-parse", "--show-toplevel"], Some(dir), GIT_TIMEOUT).ok()?;
    if !out.success() {
        return None;
    }
    let s = out.stdout.trim();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// One parsed `git status --porcelain -z` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    /// Two-character status code as git prints it (e.g. ` M`, `D `, `R `, `??`, `AD`).
    pub code: String,
    /// Path relative to the repo root (for renames: the new path).
    pub path: String,
    /// Original path for renamed/copied entries.
    pub orig_path: Option<String>,
}

impl StatusEntry {
    pub fn is_untracked(&self) -> bool {
        self.code == "??"
    }
    pub fn is_ignored(&self) -> bool {
        self.code == "!!"
    }
    /// A staged deletion or worktree deletion.
    pub fn is_deleted(&self) -> bool {
        self.code.contains('D')
    }
    /// The file exists on disk in the current state (not deleted, not ignored).
    pub fn exists_now(&self) -> bool {
        !self.is_deleted() && !self.is_ignored()
    }
}

/// Parse `git status --porcelain -z` output into entries (handles renames/copies).
pub fn parse_status_z(raw: &str) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    let mut it = raw.split('\0');
    while let Some(item) = it.next() {
        if item.is_empty() {
            continue;
        }
        if item.len() < 3 {
            // Malformed; skip.
            continue;
        }
        let code = item[..2].to_string();
        let path = item[3..].to_string();
        let mut orig = None;
        if code.starts_with('R') || code.starts_with('C') {
            // Next NUL-separated field is the original path.
            if let Some(orig_item) = it.next() {
                if !orig_item.is_empty() {
                    orig = Some(orig_item.to_string());
                }
            }
        }
        out.push(StatusEntry {
            code,
            path,
            orig_path: orig,
        });
    }
    out
}

fn status_entries(repo: &Path) -> Result<Vec<StatusEntry>> {
    // `--porcelain -z -uall` lists individual untracked files, NUL-terminated.
    let raw = git(repo, &["status", "--porcelain", "-z", "-uall"])?;
    Ok(parse_status_z(&raw))
}

fn status_canonical(entries: &[StatusEntry]) -> Vec<(String, String, Option<String>)> {
    let mut v: Vec<(String, String, Option<String>)> = entries
        .iter()
        .map(|e| (e.code.clone(), e.path.clone(), e.orig_path.clone()))
        .collect();
    v.sort();
    v
}

/// List untracked files (not ignored) in `repo`.
fn untracked_files(repo: &Path) -> Result<Vec<String>> {
    let raw = git(repo, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut out: Vec<String> = raw
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    out.sort();
    Ok(out)
}

fn head_commit(repo: &Path) -> Result<Option<String>> {
    let out = run_with_timeout("git", &["rev-parse", "--verify", "HEAD"], Some(repo), GIT_TIMEOUT)
        .map_err(|e| HarnessError::io("run git rev-parse HEAD", e))?;
    if out.success() {
        Ok(Some(out.stdout.trim().to_string()))
    } else {
        // Unborn HEAD (no commits yet) — not an error.
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Hashing and baseline
// ---------------------------------------------------------------------------

/// Hash a file the way git does for content comparison: symlink → hash of its
/// target; regular file → sha256 of contents. Returns None when absent.
pub fn content_hash(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        let bytes = target.to_string_lossy().into_owned().into_bytes();
        Some(crate::sha256::sha256_hex(&bytes))
    } else if meta.is_file() {
        sha256_file(path).ok()
    } else {
        None
    }
}

/// Persisted baseline record used for conflict detection (build plan §4.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub project_root: String,
    pub head_commit: Option<String>,
    /// Dirty/untracked files present in the user's project at workspace
    /// creation → their content hashes. `None` means "recorded as deleted"
    /// (present in the index/HEAD but absent on disk at baseline time).
    pub files: BTreeMap<String, Option<String>>,
    /// Files from `git ls-files --others --exclude-standard` (non-Git: empty).
    pub untracked: BTreeSet<String>,
    pub created_at: u64,
}

impl Baseline {
    pub fn to_json(&self) -> Json {
        let mut files = Vec::new();
        for (path, hash) in &self.files {
            files.push(Json::obj(vec![
                ("path", Json::str(path)),
                (
                    "sha256",
                    match hash {
                        Some(h) => Json::str(h),
                        None => Json::Null,
                    },
                ),
            ]));
        }
        Json::obj(vec![
            ("project_root", Json::str(&self.project_root)),
            (
                "head_commit",
                match &self.head_commit {
                    Some(h) => Json::str(h),
                    None => Json::Null,
                },
            ),
            ("files", Json::Arr(files)),
            (
                "untracked",
                Json::Arr(self.untracked.iter().map(Json::str).collect()),
            ),
            ("created_at", Json::uint(self.created_at as usize)),
        ])
    }

    pub fn from_json(v: &Json) -> Result<Baseline> {
        let project_root = v
            .get("project_root")
            .and_then(|x| x.as_str())
            .ok_or_else(|| HarnessError::other("baseline.json: missing project_root"))?
            .to_string();
        let head_commit = v
            .get("head_commit")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let mut files = BTreeMap::new();
        if let Some(arr) = v.get("files").and_then(|x| x.as_arr()) {
            for item in arr {
                if let Some(path) = item.get("path").and_then(|x| x.as_str()) {
                    let hash = item.get("sha256").and_then(|x| x.as_str()).map(|s| s.to_string());
                    files.insert(path.to_string(), hash);
                }
            }
        }
        let mut untracked = BTreeSet::new();
        if let Some(arr) = v.get("untracked").and_then(|x| x.as_arr()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    untracked.insert(s.to_string());
                }
            }
        }
        Ok(Baseline {
            project_root,
            head_commit,
            files,
            untracked,
            created_at: v.get("created_at").and_then(|x| x.as_u64()).unwrap_or(0),
        })
    }
}

// ---------------------------------------------------------------------------
// Workspace creation — non-Git
// ---------------------------------------------------------------------------

/// Result of a workspace creation attempt that may be refused by caps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created(WorkspaceInfo),
    /// Non-Git tree exceeds the configured cap. The caller may opt into
    /// in-place mode (`make_in_place`) or abort.
    TooLarge {
        bytes: u64,
        files: u64,
        max_bytes: u64,
        max_files: u64,
    },
}

/// Size/file-count of a directory tree (symlinks are not followed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeSize {
    pub bytes: u64,
    pub files: u64,
}

/// Walk `dir` and compute total file bytes and count (symlinks counted as
/// files, not followed; unreadable entries are skipped).
pub fn tree_size(dir: &Path) -> TreeSize {
    let mut size = TreeSize::default();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = match fs::read_dir(&d) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                size.files += 1;
                size.bytes = size.bytes.saturating_add(meta.len());
            }
        }
    }
    size
}

/// Create the isolated workspace for task `task` of session `session`.
///
/// `project_root` is canonicalized. For Git projects a worktree + overlay is
/// created (verified by status comparison). For non-Git projects the tree is
/// copied unless it exceeds `max_bytes`/`max_files` → `CreateOutcome::TooLarge`.
pub fn create_workspace(
    paths: &HarnessPaths,
    session: u32,
    task: &str,
    project_root: &Path,
    max_bytes: u64,
    max_files: u64,
) -> Result<CreateOutcome> {
    let project_root = fs::canonicalize(project_root)
        .map_err(|e| HarnessError::io(format!("canonicalize {}", project_root.display()), e))?;
    let task_dir = task_dir(paths, session, task);
    if task_dir.exists() {
        return Err(HarnessError::other(format!(
            "task workspace already exists: {}",
            task_dir.display()
        )));
    }
    ensure_dir_private(&paths.session_workspaces_dir(session))?;
    ensure_dir_private(&task_dir)?;
    ensure_dir_private(&task_dir.join(BACKUP_DIR))?;

    // Never let the workspace live inside the project root (would recurse).
    if project_root.starts_with(&task_dir) {
        return Err(HarnessError::other(format!(
            "project root {} is inside the workspace directory {}",
            project_root.display(),
            task_dir.display()
        )));
    }

    if is_git_project(&project_root) {
        create_git_workspace(session, task, &project_root, &task_dir)
    } else {
        let size = tree_size(&project_root);
        if size.bytes > max_bytes || size.files > max_files {
            // Roll back the empty task dir so the caller can choose in-place.
            let _ = fs::remove_dir_all(&task_dir);
            return Ok(CreateOutcome::TooLarge {
                bytes: size.bytes,
                files: size.files,
                max_bytes,
                max_files,
            });
        }
        create_non_git_workspace(session, task, &project_root, &task_dir)
    }
}

/// In-place mode workspace: explicit user opt-in for an oversized non-Git
/// project. The work dir is the project root itself; nothing is copied and
/// promotion is a no-op.
pub fn make_in_place(
    paths: &HarnessPaths,
    session: u32,
    task: &str,
    project_root: &Path,
) -> Result<WorkspaceInfo> {
    let project_root = fs::canonicalize(project_root)
        .map_err(|e| HarnessError::io(format!("canonicalize {}", project_root.display()), e))?;
    let task_dir = task_dir(paths, session, task);
    ensure_dir_private(&task_dir)?;
    ensure_dir_private(&task_dir.join(BACKUP_DIR))?;
    let info = WorkspaceInfo {
        session,
        task: task.to_string(),
        kind: WorkspaceKind::InPlace,
        project_root: project_root.display().to_string(),
        head_commit: None,
        work_dir: project_root.display().to_string(),
        task_dir: task_dir.display().to_string(),
        created_at: now_unix(),
    };
    write_workspace_info(&task_dir, &info)?;
    // Baseline of the working tree at opt-in time (hashes of all files).
    let baseline = baseline_for_plain_dir(&project_root)?;
    write_baseline(&task_dir, &baseline)?;
    Ok(info)
}

/// `~/.harness/workspaces/<session>/<task>` — validate `task` is a safe name.
pub fn task_dir(paths: &HarnessPaths, session: u32, task: &str) -> PathBuf {
    let safe = sanitize_task_name(task);
    paths.session_workspaces_dir(session).join(safe)
}

/// Task names become directory names: keep `[A-Za-z0-9._-]`, replace the rest
/// with `-`; never allow empty, `.`, or `..`.
pub fn sanitize_task_name(task: &str) -> String {
    let mut out = String::new();
    for c in task.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('.').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "task".to_string()
    } else {
        trimmed
    }
}

fn write_workspace_info(task_dir: &Path, info: &WorkspaceInfo) -> Result<()> {
    let path = task_dir.join(WORKSPACE_FILE);
    fs::write(&path, info.to_json().to_string_pretty())
        .map_err(|e| HarnessError::io("write workspace.json", e))?;
    Ok(())
}

/// Persist the baseline snapshot to `<task>/baseline.json`.
pub fn write_baseline(task_dir: &Path, baseline: &Baseline) -> Result<()> {
    let path = task_dir.join(BASELINE_FILE);
    fs::write(&path, baseline.to_json().to_string_pretty())
        .map_err(|e| HarnessError::io("write baseline.json", e))?;
    Ok(())
}

/// Read the workspace record from a task directory.
pub fn read_workspace_info(task_dir: &Path) -> Result<WorkspaceInfo> {
    let path = task_dir.join(WORKSPACE_FILE);
    let text = fs::read_to_string(&path).map_err(|e| {
        HarnessError::io(format!("read {}", path.display()), e)
    })?;
    let v = json::parse(&text)?;
    WorkspaceInfo::from_json(&v)
}

/// Read the baseline record from a task directory.
pub fn read_baseline(task_dir: &Path) -> Result<Baseline> {
    let path = task_dir.join(BASELINE_FILE);
    let text = fs::read_to_string(&path).map_err(|e| {
        HarnessError::io(format!("read {}", path.display()), e)
    })?;
    let v = json::parse(&text)?;
    Baseline::from_json(&v)
}

/// List task directories for a session (sorted).
pub fn list_tasks(paths: &HarnessPaths, session: u32) -> Vec<String> {
    let dir = paths.session_workspaces_dir(session);
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for e in entries.flatten() {
            if e.path().join(WORKSPACE_FILE).is_file() {
                if let Some(name) = e.file_name().to_str() {
                    out.push(name.to_string());
                }
            }
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Git workspace: worktree + dirty overlay + verification
// ---------------------------------------------------------------------------

fn create_git_workspace(
    session: u32,
    task: &str,
    project_root: &Path,
    task_dir: &Path,
) -> Result<CreateOutcome> {
    let repo_dir = task_dir.join(REPO_DIR);
    let head = head_commit(project_root)?;
    let head = match head {
        Some(h) => h,
        None => {
            let _ = fs::remove_dir_all(task_dir);
            return Err(HarnessError::other(format!(
                "cannot create a worktree for {}: the repository has no commits yet (unborn HEAD)",
                project_root.display()
            )));
        }
    };

    // Original state BEFORE anything else (so failures can roll back cleanly).
    let original_status = status_entries(project_root)?;

    // 1. Isolated checkout.
    let repo_str = repo_dir.display().to_string();
    git(project_root, &["worktree", "add", "--detach", &repo_str, "HEAD"])?;

    // 2. Overlay the user's on-disk state.
    let overlay_result = overlay_dirty_state(project_root, &repo_dir, &original_status);
    if let Err(e) = overlay_result {
        rollback_worktree(project_root, &repo_dir);
        let _ = fs::remove_dir_all(task_dir);
        return Err(e);
    }

    // 3. Verify: identical porcelain status, identical untracked list.
    let verified = verify_overlay(project_root, &repo_dir, &original_status);
    if let Err(e) = verified {
        rollback_worktree(project_root, &repo_dir);
        let _ = fs::remove_dir_all(task_dir);
        return Err(e);
    }

    // 4. Baseline record of the user's dirty/untracked files (hashes).
    let baseline = build_baseline_git(project_root, &head, &original_status)?;
    write_baseline(task_dir, &baseline)?;

    let info = WorkspaceInfo {
        session,
        task: task.to_string(),
        kind: WorkspaceKind::GitWorktree,
        project_root: project_root.display().to_string(),
        head_commit: Some(head),
        work_dir: repo_dir.display().to_string(),
        task_dir: task_dir.display().to_string(),
        created_at: now_unix(),
    };
    write_workspace_info(task_dir, &info)?;
    Ok(CreateOutcome::Created(info))
}

/// Best-effort rollback of a half-built worktree (never touches the original
/// worktree or index).
fn rollback_worktree(project_root: &Path, repo_dir: &Path) {
    let repo_str = repo_dir.display().to_string();
    let _ = run_with_timeout(
        "git",
        &["worktree", "remove", "--force", &repo_str],
        Some(project_root),
        GIT_TIMEOUT,
    );
    // If it is still registered, prune stale administrative entries.
    let _ = run_with_timeout("git", &["worktree", "prune"], Some(project_root), GIT_TIMEOUT);
}

/// Copy the user's index over the worktree's index so staged state aligns.
/// Returns an error when the original has no index (fresh repo) or the
/// worktree index path cannot be resolved.
fn copy_index(src_root: &Path, dst_repo: &Path) -> Result<()> {
    let src_index = git_path(src_root, "index")?;
    let dst_index = git_path(dst_repo, "index")?;
    if !src_index.is_file() {
        // No index at all (nothing staged, no HEAD tree checkout state to
        // mirror) — the worktree's own index is fine.
        return Ok(());
    }
    if let Some(parent) = dst_index.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| HarnessError::io("create worktree git dir", e))?;
    }
    fs::copy(&src_index, &dst_index)
        .map_err(|e| HarnessError::io("copy index into worktree", e))?;
    Ok(())
}

/// Resolve `git rev-parse --git-path <name>` relative to `dir`.
fn git_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let out = git(dir, &["rev-parse", "--git-path", name])?;
    let p = PathBuf::from(out.trim());
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(dir.join(p))
    }
}

/// Overlay the original's dirty/untracked files onto the worktree `repo_dir`.
fn overlay_dirty_state(
    project_root: &Path,
    repo_dir: &Path,
    status: &[StatusEntry],
) -> Result<()> {
    // Mirror the index first so staged additions/renames/deletions match.
    copy_index(project_root, repo_dir)?;

    for entry in status {
        if entry.is_ignored() {
            continue;
        }
        let Some(rel) = clean_rel_path(&entry.path) else {
            return Err(HarnessError::other(format!(
                "refusing unsafe path from git status: {:?}",
                entry.path
            )));
        };
        let src = join_rel(project_root, &rel);
        let dst = join_rel(repo_dir, &rel);
        if entry.is_deleted() {
            // Delete in the workspace (and the original path for renames).
            remove_path(&dst).map_err(|e| HarnessError::io(format!("remove {rel}"), e))?;
            if let Some(orig) = &entry.orig_path {
                if let Some(orel) = clean_rel_path(orig) {
                    let odst = join_rel(repo_dir, &orel);
                    let _ = remove_path(&odst);
                }
            }
            continue;
        }
        // Rename/copy entries carry the original path. After the index was
        // mirrored, the worktree still holds the old file from HEAD; if the
        // original project no longer has it on disk (a real move), remove it
        // in the workspace too so `git status` matches the original.
        if entry.code.starts_with('R') || entry.code.starts_with('C') {
            if let Some(orig) = &entry.orig_path {
                if let Some(orel) = clean_rel_path(orig) {
                    let osrc = join_rel(project_root, &orel);
                    if fs::symlink_metadata(&osrc).is_err() {
                        let odst = join_rel(repo_dir, &orel);
                        let _ = remove_path(&odst);
                    }
                }
            }
        }
        if fs::symlink_metadata(&src).is_err() {
            // A staged add deleted from the worktree (AD) has no source file:
            // recreate the "added then removed" state by keeping the index
            // entry but deleting the file in the workspace.
            let _ = remove_path(&dst);
            continue;
        }
        copy_path(&src, &dst).map_err(|e| HarnessError::io(format!("overlay {rel}"), e))?;
    }

    // Untracked files (git status -uall lists them too, but be thorough for
    // untracked directories that status might compress in some git versions).
    for rel in untracked_files(project_root)? {
        let Some(rel) = clean_rel_path(&rel) else {
            return Err(HarnessError::other(format!(
                "refusing unsafe untracked path: {rel:?}"
            )));
        };
        let src = join_rel(project_root, &rel);
        let dst = join_rel(repo_dir, &rel);
        if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        if fs::symlink_metadata(&src).is_ok() {
            copy_path(&src, &dst)
                .map_err(|e| HarnessError::io(format!("overlay untracked {rel}"), e))?;
        }
    }
    Ok(())
}

/// Compare the workspace's porcelain status and untracked files to the
/// original's; mismatch aborts with a clear error.
fn verify_overlay(
    project_root: &Path,
    repo_dir: &Path,
    original_status: &[StatusEntry],
) -> Result<()> {
    let ws_status = status_entries(repo_dir)?;
    let a = status_canonical(original_status);
    let b = status_canonical(&ws_status);
    if a != b {
        return Err(HarnessError::other(format!(
            "workspace overlay verification failed: git status of the task workspace differs from the original project\n  original:  {}\n  workspace: {}\nthe workspace was rolled back; nothing was changed in the original project",
            summarize_status(&a),
            summarize_status(&b)
        )));
    }
    let orig_untracked = untracked_files(project_root)?;
    let ws_untracked = untracked_files(repo_dir)?;
    if orig_untracked != ws_untracked {
        let missing: Vec<&String> = orig_untracked
            .iter()
            .filter(|u| !ws_untracked.contains(u))
            .collect();
        let extra: Vec<&String> = ws_untracked
            .iter()
            .filter(|u| !orig_untracked.contains(u))
            .collect();
        return Err(HarnessError::other(format!(
            "workspace overlay verification failed: untracked file lists differ (missing in workspace: {:?}, extra in workspace: {:?})\nthe workspace was rolled back; nothing was changed in the original project",
            missing, extra
        )));
    }
    Ok(())
}

fn summarize_status(entries: &[(String, String, Option<String>)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (code, path, orig) in entries.iter().take(20) {
        match orig {
            Some(o) => parts.push(format!("{code} {o} -> {path}")),
            None => parts.push(format!("{code} {path}")),
        }
    }
    if entries.len() > 20 {
        parts.push(format!("… ({} more)", entries.len() - 20));
    }
    parts.join("; ")
}

/// Baseline for a Git project: hash every dirty/untracked path on disk now
/// (`None` hash = recorded deleted). Files are keyed by repo-relative path.
fn build_baseline_git(
    project_root: &Path,
    head: &str,
    status: &[StatusEntry],
) -> Result<Baseline> {
    let mut files: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut untracked: BTreeSet<String> = BTreeSet::new();
    for e in status {
        if e.is_ignored() {
            continue;
        }
        let Some(rel) = clean_rel_path(&e.path) else {
            continue;
        };
        if e.is_untracked() {
            untracked.insert(rel.clone());
        }
        let p = join_rel(project_root, &rel);
        let hash = if e.is_deleted() {
            None
        } else {
            content_hash(&p)
        };
        files.insert(rel, hash);
        if let Some(orig) = &e.orig_path {
            if let Some(orel) = clean_rel_path(orig) {
                // The rename source is (usually) deleted on disk; record its state.
                let op = join_rel(project_root, &orel);
                files.insert(orel, content_hash(&op));
            }
        }
    }
    Ok(Baseline {
        project_root: project_root.display().to_string(),
        head_commit: Some(head.to_string()),
        files,
        untracked,
        created_at: now_unix(),
    })
}

// ---------------------------------------------------------------------------
// Non-Git workspace: full copy
// ---------------------------------------------------------------------------

fn create_non_git_workspace(
    session: u32,
    task: &str,
    project_root: &Path,
    task_dir: &Path,
) -> Result<CreateOutcome> {
    let repo_dir = task_dir.join(REPO_DIR);
    fs::create_dir_all(&repo_dir)
        .map_err(|e| HarnessError::io("create non-git workspace dir", e))?;
    if let Err(e) = copy_dir_contents(project_root, &repo_dir) {
        let _ = fs::remove_dir_all(task_dir);
        return Err(HarnessError::io("copy project into workspace", e));
    }
    // Baseline: hash all files in the user's copy.
    let baseline = baseline_for_plain_dir(project_root)?;
    write_baseline(task_dir, &baseline)?;
    let info = WorkspaceInfo {
        session,
        task: task.to_string(),
        kind: WorkspaceKind::NonGitCopy,
        project_root: project_root.display().to_string(),
        head_commit: None,
        work_dir: repo_dir.display().to_string(),
        task_dir: task_dir.display().to_string(),
        created_at: now_unix(),
    };
    write_workspace_info(task_dir, &info)?;
    Ok(CreateOutcome::Created(info))
}

/// Hash every file under `dir` (relative paths, `/` separators; symlinks hash
/// their target string).
fn hash_tree(dir: &Path) -> Result<BTreeMap<String, Option<String>>> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = fs::read_dir(&d)
            .map_err(|e| HarnessError::io(format!("read_dir {}", d.display()), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| HarnessError::io("read_dir entry", e))?;
            let p = entry.path();
            let meta = fs::symlink_metadata(&p)
                .map_err(|e| HarnessError::io(format!("stat {}", p.display()), e))?;
            if meta.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
                    .ok()
                    .and_then(|r| clean_rel_path(&r.to_string_lossy()))
                    .unwrap_or_default();
                if !rel.is_empty() {
                    out.insert(rel, content_hash(&p));
                }
            }
        }
    }
    Ok(out)
}

fn baseline_for_plain_dir(dir: &Path) -> Result<Baseline> {
    let files = hash_tree(dir)?;
    Ok(Baseline {
        project_root: dir.display().to_string(),
        head_commit: None,
        files,
        untracked: BTreeSet::new(),
        created_at: now_unix(),
    })
}

// ---------------------------------------------------------------------------
// Change detection: what did the task change?
// ---------------------------------------------------------------------------

/// One changed file between the baseline and the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Workspace-relative path (`/` separators).
    pub path: String,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

impl ChangeKind {
    pub fn key(self) -> &'static str {
        match self {
            ChangeKind::Added => "added",
            ChangeKind::Modified => "modified",
            ChangeKind::Deleted => "deleted",
        }
    }
}

/// Enumerate the changes a task made relative to the baseline.
///
/// - Git worktree: `git diff --name-status -z <head>` (vs the worktree's HARD
///   baseline commit, which includes the overlaid dirty state? No — the
///   overlay lives in the index/worktree, so diff vs HEAD gives changes vs
///   the commit; we intersect with the baseline snapshot to separate
///   pre-existing edits from task edits). Plus untracked files not in the
///   baseline.
/// - Non-Git copy / in-place: compare tree hashes to the baseline hashes.
pub fn task_changes(info: &WorkspaceInfo, baseline: &Baseline) -> Result<Vec<Change>> {
    match info.kind {
        WorkspaceKind::GitWorktree => git_task_changes(info, baseline),
        WorkspaceKind::NonGitCopy => plain_task_changes(Path::new(&info.work_dir), baseline),
        WorkspaceKind::InPlace => {
            // In-place mode: the workspace IS the project; changes are relative
            // to the opt-in baseline but promotion is a no-op (nothing is copied).
            plain_task_changes(Path::new(&info.work_dir), baseline)
        }
    }
}

fn plain_task_changes(work_dir: &Path, baseline: &Baseline) -> Result<Vec<Change>> {
    let current = hash_tree(work_dir)?;
    let mut changes = Vec::new();
    for (path, hash) in &current {
        match baseline.files.get(path) {
            None => changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Added,
            }),
            Some(Some(old)) if hash.as_deref() != Some(old.as_str()) => changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Modified,
            }),
            _ => {}
        }
    }
    for path in baseline.files.keys() {
        if !current.contains_key(path) {
            changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Deleted,
            });
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

fn git_task_changes(info: &WorkspaceInfo, baseline: &Baseline) -> Result<Vec<Change>> {
    let work_dir = Path::new(&info.work_dir);
    let head = info
        .head_commit
        .as_deref()
        .ok_or_else(|| HarnessError::other("git workspace record has no head_commit"))?;
    // Candidate paths: everything git reports as changed in the workspace
    // (modified, staged, deleted, renamed, untracked). Pre-existing dirty
    // state is filtered out by comparing hashes against the baseline state.
    let status = status_entries(work_dir)?;
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    for e in &status {
        if e.is_ignored() {
            continue;
        }
        if let Some(rel) = clean_rel_path(&e.path) {
            candidates.insert(rel);
        }
        if let Some(orig) = &e.orig_path {
            if let Some(rel) = clean_rel_path(orig) {
                candidates.insert(rel);
            }
        }
    }
    for u in untracked_files(work_dir)? {
        if let Some(rel) = clean_rel_path(&u) {
            candidates.insert(rel);
        }
    }
    let mut changes: Vec<Change> = Vec::new();
    for rel in candidates {
        // Expected state at baseline: the recorded dirty hash when the path
        // was dirty/untracked at baseline, otherwise the HEAD blob (clean).
        let expected: Option<String> = match baseline.files.get(&rel) {
            Some(v) => v.clone(),
            None => head_blob_hash(work_dir, head, &rel),
        };
        let current = content_hash(&join_rel(work_dir, &rel));
        if current != expected {
            let kind = match (&expected, &current) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Deleted,
                _ => ChangeKind::Modified,
            };
            changes.push(Change { path: rel, kind });
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

/// SHA-256 of a file's content as stored in the given commit (`git cat-file
/// blob <head>:<rel>`), or None when the path does not exist in that commit.
pub fn head_blob_hash(repo: &Path, head: &str, rel: &str) -> Option<String> {
    let spec = format!("{head}:{rel}");
    let exists = run_with_timeout("git", &["cat-file", "-e", &spec], Some(repo), GIT_TIMEOUT).ok()?;
    if !exists.success() {
        return None;
    }
    let blob = run_with_timeout("git", &["cat-file", "blob", &spec], Some(repo), GIT_TIMEOUT).ok()?;
    if !blob.success() {
        return None;
    }
    Some(crate::sha256::sha256_hex(&blob.stdout_bytes))
}

/// One `git diff --name-status -z` record (renames yield two paths).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameStatus {
    pub kind: String,
    pub path: String,
    pub orig_path: Option<String>,
}

/// Parse `git diff --name-status -z` output. For renames the status token is
/// `R100` (similarity score suffix); the kind is the first letter.
///
/// git emits the **old** path first, then the **new** path for `R`/`C`
/// entries (`R100\0old.txt\0new.txt\0`), unlike `git status --porcelain -z`
/// which emits new first.
pub fn parse_name_status_z(raw: &str) -> Vec<NameStatus> {
    let mut out = Vec::new();
    let mut it = raw.split('\0');
    while let Some(tok) = it.next() {
        if tok.is_empty() {
            continue;
        }
        let kind_full = tok.to_string();
        let kind = kind_full.chars().next().unwrap_or('?').to_string();
        let Some(first) = it.next() else { break };
        if first.is_empty() {
            continue;
        }
        if kind == "R" || kind == "C" {
            let Some(second) = it.next() else { break };
            out.push(NameStatus {
                kind,
                path: second.to_string(),
                orig_path: Some(first.to_string()),
            });
        } else {
            out.push(NameStatus {
                kind,
                path: first.to_string(),
                orig_path: None,
            });
        }
    }
    out
}


/// Line-change statistics for a task change (added lines, deleted lines), when
/// computable from git (git worktree workspaces). Returns `None` for non-Git
/// workspaces or when git cannot produce a number (binary files).
pub fn change_line_stats(info: &WorkspaceInfo, change: &Change) -> Option<(u64, u64)> {
    match info.kind {
        WorkspaceKind::GitWorktree => {
            let work_dir = Path::new(&info.work_dir);
            let head = info.head_commit.as_deref()?;
            let out = run_with_timeout(
                "git",
                &["diff", "--numstat", "-z", head, "--", &change.path],
                Some(work_dir),
                GIT_TIMEOUT,
            )
            .ok()?;
            if !out.success() {
                return None;
            }
            // Format: "added\tdeleted\tpath\0" (binary files use "-").
            let first = out.stdout.split('\0').next()?;
            let mut parts = first.split('\t');
            let added = parts.next()?.trim().parse::<u64>().ok();
            let deleted = parts.next()?.trim().parse::<u64>().ok();
            match (added, deleted) {
                (Some(a), Some(d)) => Some((a, d)),
                _ => None,
            }
        }
        WorkspaceKind::NonGitCopy | WorkspaceKind::InPlace => match change.kind {
            ChangeKind::Added => {
                let p = join_rel(Path::new(&info.work_dir), &change.path);
                let text = fs::read(&p).ok()?;
                let lines = text.iter().filter(|b| **b == b'\n').count() as u64
                    + if text.is_empty() || text.ends_with(b"\n") { 0 } else { 1 };
                Some((lines, 0))
            }
            _ => None,
        },
    }
}

/// Human-readable diff summary line for one change: `modified  a.txt  +2/-1`.
pub fn describe_change(info: &WorkspaceInfo, change: &Change) -> String {
    let stats = match change_line_stats(info, change) {
        Some((a, d)) => format!("  +{a}/-{d}"),
        None => String::new(),
    };
    format!("{:<8} {}{}", change.kind.key(), change.path, stats)
}

// ---------------------------------------------------------------------------
// Conflict detection + promotion
// ---------------------------------------------------------------------------

/// Whether the user's original project changed an affected file since the
/// baseline was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    /// The user's original file had state `baseline` at baseline time and now
    /// has a different state (content hash, or `None` when absent).
    UserChanged { baseline: Option<String>, now: Option<String> },
}

/// The state the user's file `rel` is expected to have if untouched since the
/// baseline: the recorded dirty/untracked hash, else the HEAD blob for Git
/// projects, else "absent".
pub fn expected_user_state(info: &WorkspaceInfo, baseline: &Baseline, rel: &str) -> Option<String> {
    match baseline.files.get(rel) {
        Some(v) => v.clone(),
        None => match (&info.head_commit, info.kind) {
            (Some(head), WorkspaceKind::GitWorktree) => {
                head_blob_hash(Path::new(&info.project_root), head, rel)
            }
            _ => None,
        },
    }
}

/// Check whether a path in the user's project still matches its baseline
/// state. Returns `Some(Conflict)` when it does not (never clobber).
///
/// A file whose current content already equals the workspace's target content
/// is not a conflict (it was already promoted, or edited identically) — this
/// keeps promotion idempotent.
pub fn check_conflict(info: &WorkspaceInfo, baseline: &Baseline, rel: &str) -> Option<Conflict> {
    let expected = expected_user_state(info, baseline, rel);
    let user_path = join_rel(Path::new(&info.project_root), rel);
    let now = content_hash(&user_path);
    if now == expected {
        return None;
    }
    let ws_path = join_rel(Path::new(&info.work_dir), rel);
    let target = content_hash(&ws_path);
    if now == target {
        return None;
    }
    Some(Conflict::UserChanged {
        baseline: expected,
        now,
    })
}

/// Result of planning (not yet applying) a promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionPlan {
    pub changes: Vec<Change>,
    /// Paths where the user's project changed since baseline → never clobber.
    pub conflicts: Vec<String>,
    /// Paths added in the workspace (not present in the user's project).
    pub new_files: Vec<String>,
}

/// Compute the promotion plan: task changes minus nothing, flagged with
/// conflicts detected against the baseline. Deleted files in the workspace
/// are reported in `changes`; they are conflicts when the user modified them.
pub fn plan_promotion(info: &WorkspaceInfo, baseline: &Baseline) -> Result<PromotionPlan> {
    let changes = task_changes(info, baseline)?;
    let project_root = Path::new(&info.project_root);
    let mut conflicts = Vec::new();
    let mut new_files = Vec::new();
    for c in &changes {
        let user_path = join_rel(project_root, &c.path);
        let user_exists = fs::symlink_metadata(&user_path).is_ok();
        if c.kind == ChangeKind::Added && !user_exists {
            new_files.push(c.path.clone());
        }
        // Conflict when the user's copy no longer matches its baseline state.
        if check_conflict(info, baseline, &c.path).is_some() {
            conflicts.push(c.path.clone());
        }
        // Conflict also when the workspace deletes a file the user changed:
        // covered above (baseline hash mismatch).
    }
    Ok(PromotionPlan {
        changes,
        conflicts,
        new_files,
    })
}

/// Outcome of applying one file's change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    /// Skipped because it conflicts with user changes (never clobber).
    SkippedConflict,
    /// Nothing to do (content identical).
    Unchanged,
}

/// Result of a promotion run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromotionReport {
    pub applied: Vec<String>,
    pub skipped_conflicts: Vec<String>,
    pub backups: Vec<String>,
    /// Directory holding pre-write backups (`<task>/backup/<n>/`).
    pub backup_dir: Option<String>,
}

/// Apply the selected subset of task changes to the user's project.
///
/// `selected` lists the workspace-relative paths to promote (the caller has
/// already obtained Y/approval and excluded conflicts as desired; conflicts
/// are still skipped defensively). A pre-write backup of every overwritten
/// or deleted original file is stored under `<task>/backup/<n>/`.
pub fn promote(
    info: &WorkspaceInfo,
    baseline: &Baseline,
    selected: &[String],
) -> Result<PromotionReport> {
    if info.kind == WorkspaceKind::InPlace {
        return Err(HarnessError::other(
            "in-place mode: the task workspace is the project itself; promotion is a no-op",
        ));
    }
    let project_root = Path::new(&info.project_root);
    let work_dir = Path::new(&info.work_dir);
    let task_dir = Path::new(&info.task_dir);
    let all_changes = task_changes(info, baseline)?;

    // Backup directory for this promotion run.
    let backup_root = task_dir.join(BACKUP_DIR);
    ensure_dir_private(&backup_root)?;
    let mut n = 1u32;
    let backup_dir = loop {
        let cand = backup_root.join(format!("{n}"));
        if !cand.exists() {
            ensure_dir_private(&cand)?;
            break cand;
        }
        n += 1;
    };

    let mut report = PromotionReport {
        backup_dir: Some(backup_dir.display().to_string()),
        ..PromotionReport::default()
    };

    for rel in selected {
        let Some(clean) = clean_rel_path(rel) else {
            return Err(HarnessError::other(format!("refusing unsafe path: {rel:?}")));
        };
        let Some(change) = all_changes.iter().find(|c| c.path == clean) else {
            // Not a task change → nothing to promote.
            continue;
        };
        // Defensive conflict check: never clobber user changes.
        if check_conflict(info, baseline, &clean).is_some() {
            report.skipped_conflicts.push(clean);
            continue;
        }
        let user_path = join_rel(project_root, &clean);
        let ws_path = join_rel(work_dir, &clean);
        // Already applied? (identical content → nothing to do, no backup)
        if change.kind != ChangeKind::Deleted
            && content_hash(&user_path).is_some()
            && content_hash(&user_path) == content_hash(&ws_path)
        {
            continue;
        }
        if change.kind == ChangeKind::Deleted && fs::symlink_metadata(&user_path).is_err() {
            continue;
        }
        match change.kind {
            ChangeKind::Added | ChangeKind::Modified => {
                // Backup the current original (if any) before overwriting.
                if fs::symlink_metadata(&user_path).is_ok() {
                    let bpath = backup_dir.join(&clean);
                    copy_path(&user_path, &bpath)
                        .map_err(|e| HarnessError::io(format!("backup {clean}"), e))?;
                    report.backups.push(clean.clone());
                }
                let src_meta = fs::symlink_metadata(&ws_path)
                    .map_err(|e| HarnessError::io(format!("stat workspace {clean}"), e))?;
                if src_meta.is_dir() {
                    copy_dir_contents(&ws_path, &user_path)
                        .map_err(|e| HarnessError::io(format!("promote {clean}"), e))?;
                } else {
                    copy_path(&ws_path, &user_path)
                        .map_err(|e| HarnessError::io(format!("promote {clean}"), e))?;
                }
                report.applied.push(clean);
            }
            ChangeKind::Deleted => {
                if fs::symlink_metadata(&user_path).is_ok() {
                    let bpath = backup_dir.join(&clean);
                    copy_path(&user_path, &bpath)
                        .map_err(|e| HarnessError::io(format!("backup {clean}"), e))?;
                    report.backups.push(clean.clone());
                    remove_path(&user_path)
                        .map_err(|e| HarnessError::io(format!("delete {clean}"), e))?;
                }
                report.applied.push(clean);
            }
        }
    }
    // Advance the persisted baseline for the files actually applied, so later
    // task edits are diffed against the promoted state (not flagged as conflicts).
    if !report.applied.is_empty() {
        let mut updated = baseline.clone();
        for rel in &report.applied {
            let now = content_hash(&join_rel(project_root, rel));
            match now {
                Some(h) => {
                    updated.files.insert(rel.clone(), Some(h));
                }
                None => {
                    updated.files.insert(rel.clone(), None);
                    updated.untracked.remove(rel);
                }
            }
        }
        write_baseline(task_dir, &updated)?;
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

/// Remove a task workspace directory. For Git worktrees the worktree is
/// unregistered with `git worktree remove --force` first (safe: it only
/// touches the workspace checkout, never the original project files).
pub fn remove_workspace(info: &WorkspaceInfo) -> Result<()> {
    let task_dir = Path::new(&info.task_dir);
    if info.kind == WorkspaceKind::GitWorktree {
        let project_root = Path::new(&info.project_root);
        let work_dir = Path::new(&info.work_dir);
        if is_git_project(project_root) && work_dir.exists() {
            let wd = work_dir.display().to_string();
            let _ = run_with_timeout(
                "git",
                &["worktree", "remove", "--force", &wd],
                Some(project_root),
                GIT_TIMEOUT,
            );
            // If the directory is still on disk, prune and remove manually.
            if work_dir.exists() {
                let _ = run_with_timeout("git", &["worktree", "prune"], Some(project_root), GIT_TIMEOUT);
            }
        }
    }
    if task_dir.exists() {
        fs::remove_dir_all(task_dir)
            .map_err(|e| HarnessError::io(format!("remove {}", task_dir.display()), e))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness-ws-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn git_cmd(dir: &Path, args: &[&str]) {
        let out = run_with_timeout("git", args, Some(dir), Duration::from_secs(30)).unwrap();
        assert!(out.success(), "git {args:?} failed: {} {}", out.stdout, out.stderr);
    }

    fn init_git_repo(dir: &Path) {
        git_cmd(dir, &["init", "-q", "."]);
        git_cmd(dir, &["config", "user.email", "t@example.test"]);
        git_cmd(dir, &["config", "user.name", "test"]);
    }

    fn commit_all(dir: &Path, msg: &str) {
        git_cmd(dir, &["add", "-A"]);
        git_cmd(dir, &["commit", "-q", "-m", msg]);
    }

    // ---- path safety -------------------------------------------------------

    #[test]
    fn clean_rel_path_rejects_escapes_and_absolutes() {
        assert_eq!(clean_rel_path("a/b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(clean_rel_path("./a/./b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(clean_rel_path("a//b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(clean_rel_path("../evil.txt"), None);
        assert_eq!(clean_rel_path("a/../../evil.txt"), None);
        assert_eq!(clean_rel_path("/etc/passwd"), None);
        assert_eq!(clean_rel_path(""), None);
        assert_eq!(clean_rel_path("."), None);
    }

    #[test]
    fn sanitize_task_names() {
        assert_eq!(sanitize_task_name("task-1"), "task-1");
        assert_eq!(sanitize_task_name("fix bug/one"), "fix-bug-one");
        assert_eq!(sanitize_task_name(".."), "task");
        assert_eq!(sanitize_task_name("."), "task");
        assert_eq!(sanitize_task_name(""), "task");
        assert_eq!(sanitize_task_name("...weird..."), "weird");
        assert_eq!(sanitize_task_name("a b\tc"), "a-b-c");
    }

    // ---- status parsing ----------------------------------------------------

    #[test]
    fn parse_status_z_handles_renames() {
        let raw = " M a.txt\0 D b.txt\0A  c.txt\0R  new.txt\0old.txt\0?? u.txt\0MM m.txt\0";
        let entries = parse_status_z(raw);
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].code, " M");
        assert_eq!(entries[0].path, "a.txt");
        assert!(entries[0].exists_now());
        let del = &entries[1];
        assert!(del.is_deleted());
        assert!(!del.exists_now());
        assert_eq!(entries[2].code, "A ");
        let ren = &entries[3];
        assert_eq!(ren.code, "R ");
        assert_eq!(ren.path, "new.txt");
        assert_eq!(ren.orig_path.as_deref(), Some("old.txt"));
        let untracked = &entries[4];
        assert!(untracked.is_untracked());
        assert_eq!(entries[5].code, "MM");
    }

    #[test]
    fn parse_name_status_z_handles_renames() {
        // Real git order: `git diff --name-status -z` emits the old path first.
        let raw = "M\0a.txt\0D\0b.txt\0A\0c.txt\0R100\0old.txt\0new.txt\0";
        let ns = parse_name_status_z(raw);
        assert_eq!(ns.len(), 4);
        assert_eq!(ns[0], NameStatus { kind: "M".into(), path: "a.txt".into(), orig_path: None });
        assert_eq!(ns[1].kind, "D");
        assert_eq!(ns[2].kind, "A");
        assert_eq!(ns[3].kind, "R");
        assert_eq!(ns[3].path, "new.txt");
        assert_eq!(ns[3].orig_path.as_deref(), Some("old.txt"));
    }

    // ---- git workspace -----------------------------------------------------

    fn make_dirty_git_project(tag: &str) -> (HarnessPaths, PathBuf) {
        let base = tmp(tag);
        let project = base.join("project");
        fs::create_dir_all(project.join("sub")).unwrap();
        init_git_repo(&project);
        fs::write(project.join("a.txt"), "a1\n").unwrap();
        fs::write(project.join("b.txt"), "b1\n").unwrap();
        fs::write(project.join("sub/s.txt"), "s1\n").unwrap();
        fs::write(project.join("gone.txt"), "g1\n").unwrap();
        commit_all(&project, "init");
        // Dirty the project: modify, delete, add untracked, stage an add,
        // staged+modified, rename.
        fs::write(project.join("a.txt"), "a2\n").unwrap();
        fs::remove_file(project.join("b.txt")).unwrap();
        fs::write(project.join("sub/u.txt"), "u1\n").unwrap();
        fs::write(project.join("new_staged.txt"), "n1\n").unwrap();
        git_cmd(&project, &["add", "new_staged.txt"]);
        fs::write(project.join("sub/s.txt"), "s2\n").unwrap();
        fs::write(project.join("m.txt"), "m1\n").unwrap();
        git_cmd(&project, &["add", "m.txt"]);
        fs::write(project.join("m.txt"), "m2\n").unwrap();
        let hp = HarnessPaths::at(base.join("home"));
        (hp, project)
    }

    #[test]
    fn git_workspace_copies_dirty_state_and_verifies() {
        let (hp, project) = make_dirty_git_project("git-dirty");
        let out = create_workspace(&hp, 1, "task1", &project, u64::MAX, u64::MAX).unwrap();
        let info = match out {
            CreateOutcome::Created(i) => i,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(info.kind, WorkspaceKind::GitWorktree);
        let ws = Path::new(&info.work_dir);
        // Worktree exists and is detached at HEAD.
        assert!(ws.join("a.txt").is_file());
        assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "a2\n");
        assert!(!ws.join("b.txt").exists());
        assert_eq!(fs::read_to_string(ws.join("sub/u.txt")).unwrap(), "u1\n");
        assert_eq!(fs::read_to_string(ws.join("new_staged.txt")).unwrap(), "n1\n");
        assert_eq!(fs::read_to_string(ws.join("m.txt")).unwrap(), "m2\n");
        // Statuses match the original exactly.
        let orig = status_entries(&project).unwrap();
        let wss = status_entries(ws).unwrap();
        assert_eq!(
            status_canonical(&orig),
            status_canonical(&wss),
            "porcelain status must match"
        );
        assert_eq!(
            untracked_files(&project).unwrap(),
            untracked_files(ws).unwrap()
        );
        // Original project untouched.
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "a2\n");
        assert!(!project.join("b.txt").exists());
        // Baseline recorded hashes for dirty files.
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        assert!(baseline.files.contains_key("a.txt"));
        assert!(baseline.files["a.txt"].is_some());
        assert_eq!(baseline.files["b.txt"], None); // recorded deletion
        assert!(baseline.untracked.contains("sub/u.txt"));
        assert_eq!(baseline.head_commit.as_deref(), info.head_commit.as_deref());
        // Workspace record round-trips.
        let again = read_workspace_info(Path::new(&info.task_dir)).unwrap();
        assert_eq!(again, info);
        // Cleanup removes the task dir and unregisters the worktree.
        remove_workspace(&info).unwrap();
        assert!(!Path::new(&info.task_dir).exists());
        let wl = run_with_timeout("git", &["worktree", "list"], Some(&project), Duration::from_secs(30)).unwrap();
        assert!(!wl.stdout.contains(&info.work_dir), "worktree still registered: {}", wl.stdout);
    }

    #[test]
    fn git_workspace_overlays_staged_rename_without_verify_failure() {
        // Regression: a staged `git mv` leaves the old path absent on disk;
        // the worktree must drop it too so status verification succeeds.
        let base = tmp("git-rename");
        let project = base.join("project");
        fs::create_dir_all(&project).unwrap();
        init_git_repo(&project);
        fs::write(project.join("old.txt"), "content\n").unwrap();
        fs::write(project.join("keep.txt"), "k\n").unwrap();
        commit_all(&project, "init");
        git_cmd(&project, &["mv", "old.txt", "renamed.txt"]);

        let hp = HarnessPaths::at(base.join("home"));
        let out = create_workspace(&hp, 1, "rename", &project, u64::MAX, u64::MAX)
            .expect("staged rename must not fail overlay verification");
        let info = match out {
            CreateOutcome::Created(i) => i,
            other => panic!("unexpected {other:?}"),
        };
        let ws = Path::new(&info.work_dir);
        assert_eq!(fs::read_to_string(ws.join("renamed.txt")).unwrap(), "content\n");
        assert!(
            !ws.join("old.txt").exists(),
            "old rename source must not linger in the worktree"
        );
        let orig = status_entries(&project).unwrap();
        let wss = status_entries(ws).unwrap();
        assert_eq!(status_canonical(&orig), status_canonical(&wss));
        remove_workspace(&info).unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn git_workspace_change_detection_and_promotion() {
        let (hp, project) = make_dirty_git_project("git-promote");
        let info = match create_workspace(&hp, 1, "t", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        let ws = Path::new(&info.work_dir);
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();

        // No task changes yet.
        assert!(task_changes(&info, &baseline).unwrap().is_empty());

        // The task: modify a.txt, add a new file, delete m.txt, add untracked.
        fs::write(ws.join("a.txt"), "a-task\n").unwrap();
        fs::write(ws.join("task_new.txt"), "new\n").unwrap();
        fs::remove_file(ws.join("m.txt")).unwrap();
        fs::write(ws.join("sub/task_u.txt"), "tu\n").unwrap();

        let changes = task_changes(&info, &baseline).unwrap();
        let by_path: BTreeMap<_, _> = changes.iter().map(|c| (c.path.clone(), c.kind)).collect();
        assert_eq!(by_path.get("a.txt"), Some(&ChangeKind::Modified));
        assert_eq!(by_path.get("task_new.txt"), Some(&ChangeKind::Added));
        assert_eq!(by_path.get("m.txt"), Some(&ChangeKind::Deleted));
        assert_eq!(by_path.get("sub/task_u.txt"), Some(&ChangeKind::Added));
        assert!(!by_path.contains_key("b.txt"), "pre-existing deletion is not a task change");

        let plan = plan_promotion(&info, &baseline).unwrap();
        assert!(plan.conflicts.is_empty(), "no conflicts yet: {:?}", plan.conflicts);
        assert!(plan.new_files.contains(&"task_new.txt".to_string()));

        // Promote the selected subset.
        let selected = vec![
            "a.txt".to_string(),
            "task_new.txt".to_string(),
            "sub/task_u.txt".to_string(),
        ];
        let report = promote(&info, &baseline, &selected).unwrap();
        assert_eq!(report.applied.len(), 3);
        assert!(report.skipped_conflicts.is_empty());
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "a-task\n");
        assert_eq!(fs::read_to_string(project.join("task_new.txt")).unwrap(), "new\n");
        assert_eq!(fs::read_to_string(project.join("sub/task_u.txt")).unwrap(), "tu\n");
        // m.txt was not selected → unchanged in the original.
        assert_eq!(fs::read_to_string(project.join("m.txt")).unwrap(), "m2\n");
        // Backups: a.txt was dirty at baseline and existed → backed up.
        let backup_dir = report.backup_dir.unwrap();
        assert_eq!(fs::read_to_string(Path::new(&backup_dir).join("a.txt")).unwrap(), "a2\n");
        assert!(!Path::new(&backup_dir).join("task_new.txt").exists());
    }

    #[test]
    fn git_workspace_conflict_is_detected_and_never_clobbered() {
        let (hp, project) = make_dirty_git_project("git-conflict");
        let info = match create_workspace(&hp, 1, "t", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        let ws = Path::new(&info.work_dir);
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        fs::write(ws.join("a.txt"), "a-task\n").unwrap();

        // The user edits a.txt in their project after the baseline.
        fs::write(project.join("a.txt"), "a-user-changed\n").unwrap();
        let plan = plan_promotion(&info, &baseline).unwrap();
        assert!(plan.conflicts.contains(&"a.txt".to_string()), "{:?}", plan.conflicts);

        // Promotion skips the conflicted file and leaves the user's edit alone.
        let report = promote(&info, &baseline, &["a.txt".to_string()]).unwrap();
        assert!(report.applied.is_empty());
        assert_eq!(report.skipped_conflicts, vec!["a.txt".to_string()]);
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "a-user-changed\n");
        assert!(fs::read_to_string(ws.join("a.txt")).unwrap() == "a-task\n");
    }

    #[test]
    fn git_workspace_refuses_unborn_head_and_existing_task() {
        let base = tmp("git-unborn");
        let project = base.join("p");
        fs::create_dir_all(&project).unwrap();
        init_git_repo(&project);
        fs::write(project.join("x.txt"), "x").unwrap();
        let hp = HarnessPaths::at(base.join("home"));
        let e = create_workspace(&hp, 1, "t", &project, u64::MAX, u64::MAX).unwrap_err();
        assert!(format!("{e}").contains("no commits yet"), "{e}");

        // Existing task dir is refused.
        fs::create_dir_all(hp.session_workspaces_dir(1).join("dup")).unwrap();
        let e = create_workspace(&hp, 1, "dup", &project, u64::MAX, u64::MAX).unwrap_err();
        assert!(format!("{e}").contains("already exists"), "{e}");
    }

    #[test]
    fn git_workspace_detached_clean_repo_overlay_is_noop() {
        // A clean repo: worktree matches HEAD, statuses both empty.
        let base = tmp("git-clean");
        let project = base.join("p");
        fs::create_dir_all(&project).unwrap();
        init_git_repo(&project);
        fs::write(project.join("a.txt"), "a1\n").unwrap();
        commit_all(&project, "init");
        let hp = HarnessPaths::at(base.join("home"));
        let info = match create_workspace(&hp, 3, "clean", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        let ws = Path::new(&info.work_dir);
        assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "a1\n");
        assert!(status_entries(ws).unwrap().is_empty());
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        assert!(baseline.files.is_empty());
        // A task change is seen as Modified of a tracked file.
        fs::write(ws.join("a.txt"), "a2\n").unwrap();
        let changes = task_changes(&info, &baseline).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "a.txt");
        assert_eq!(changes[0].kind, ChangeKind::Modified);
    }

    #[test]
    fn git_workspace_symlink_is_preserved() {
        let base = tmp("git-symlink");
        let project = base.join("p");
        fs::create_dir_all(&project).unwrap();
        init_git_repo(&project);
        fs::write(project.join("a.txt"), "a1\n").unwrap();
        std::os::unix::fs::symlink("a.txt", project.join("link.txt")).unwrap();
        commit_all(&project, "init");
        // Dirty symlink + a new untracked symlink.
        std::os::unix::fs::symlink("a.txt", project.join("untracked_link")).unwrap();
        let hp = HarnessPaths::at(base.join("home"));
        let info = match create_workspace(&hp, 1, "sym", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        let ws = Path::new(&info.work_dir);
        let meta = fs::symlink_metadata(ws.join("link.txt")).unwrap();
        assert!(meta.file_type().is_symlink(), "worktree symlink preserved");
        let meta = fs::symlink_metadata(ws.join("untracked_link")).unwrap();
        assert!(meta.file_type().is_symlink(), "untracked symlink preserved");
        assert_eq!(
            fs::read_link(ws.join("untracked_link")).unwrap(),
            PathBuf::from("a.txt")
        );
    }

    // ---- non-git workspace -------------------------------------------------

    fn make_plain_project(tag: &str) -> (HarnessPaths, PathBuf) {
        let base = tmp(tag);
        let project = base.join("plain");
        fs::create_dir_all(project.join("sub")).unwrap();
        fs::write(project.join("a.txt"), "a1\n").unwrap();
        fs::write(project.join("sub/b.txt"), "b1\n").unwrap();
        let hp = HarnessPaths::at(base.join("home"));
        (hp, project)
    }

    #[test]
    fn non_git_workspace_copies_and_detects_changes() {
        let (hp, project) = make_plain_project("nongit");
        let info = match create_workspace(&hp, 2, "task", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        assert_eq!(info.kind, WorkspaceKind::NonGitCopy);
        let ws = Path::new(&info.work_dir);
        assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "a1\n");
        assert_eq!(fs::read_to_string(ws.join("sub/b.txt")).unwrap(), "b1\n");
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        assert!(task_changes(&info, &baseline).unwrap().is_empty());

        // Task edits.
        fs::write(ws.join("a.txt"), "a2\n").unwrap();
        fs::write(ws.join("new.txt"), "n\n").unwrap();
        fs::remove_file(ws.join("sub/b.txt")).unwrap();
        let changes = task_changes(&info, &baseline).unwrap();
        let by_path: BTreeMap<_, _> = changes.iter().map(|c| (c.path.clone(), c.kind)).collect();
        assert_eq!(by_path.get("a.txt"), Some(&ChangeKind::Modified));
        assert_eq!(by_path.get("new.txt"), Some(&ChangeKind::Added));
        assert_eq!(by_path.get("sub/b.txt"), Some(&ChangeKind::Deleted));

        let report = promote(
            &info,
            &baseline,
            &["a.txt".into(), "new.txt".into(), "sub/b.txt".into()],
        )
        .unwrap();
        assert_eq!(report.applied.len(), 3);
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "a2\n");
        assert_eq!(fs::read_to_string(project.join("new.txt")).unwrap(), "n\n");
        assert!(!project.join("sub/b.txt").exists());
        // Backups for overwritten/deleted originals.
        let backup_dir = report.backup_dir.clone().unwrap();
        let bdir = Path::new(&backup_dir);
        assert_eq!(fs::read_to_string(bdir.join("a.txt")).unwrap(), "a1\n");
        assert_eq!(fs::read_to_string(bdir.join("sub/b.txt")).unwrap(), "b1\n");
    }

    #[test]
    fn non_git_workspace_refuses_when_over_cap() {
        let (hp, project) = make_plain_project("nongit-cap");
        // Cap smaller than the tree → TooLarge and no task dir left behind.
        let out = create_workspace(&hp, 1, "big", &project, 5, 50_000).unwrap();
        match out {
            CreateOutcome::TooLarge { bytes, files, max_bytes, max_files } => {
                assert!(bytes > max_bytes);
                assert_eq!(files, 2);
                assert_eq!(max_files, 50_000);
            }
            o => panic!("expected TooLarge, got {o:?}"),
        }
        assert!(!hp.session_workspaces_dir(1).join("big").exists());
        // File-count cap.
        let out = create_workspace(&hp, 1, "many", &project, u64::MAX, 1).unwrap();
        assert!(matches!(out, CreateOutcome::TooLarge { files: 2, max_files: 1, .. }));

        // Explicit in-place opt-in: the project root itself is the workspace.
        let info = make_in_place(&hp, 1, "inplace", &project).unwrap();
        assert_eq!(info.kind, WorkspaceKind::InPlace);
        assert_eq!(Path::new(&info.work_dir), fs::canonicalize(&project).unwrap());
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        assert_eq!(baseline.files.len(), 2);
        // Promotion in in-place mode is a no-op error.
        let e = promote(&info, &baseline, &["a.txt".into()]).unwrap_err();
        assert!(format!("{e}").contains("in-place"), "{e}");
        // Changes are still detected relative to opt-in baseline.
        fs::write(project.join("a.txt"), "edited in place\n").unwrap();
        let changes = task_changes(&info, &baseline).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Modified);
    }

    #[test]
    fn non_git_workspace_conflict_detection() {
        let (hp, project) = make_plain_project("nongit-conflict");
        let info = match create_workspace(&hp, 1, "t", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        let ws = Path::new(&info.work_dir);
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        fs::write(ws.join("a.txt"), "task\n").unwrap();
        fs::write(project.join("a.txt"), "user\n").unwrap();
        let plan = plan_promotion(&info, &baseline).unwrap();
        assert!(plan.conflicts.contains(&"a.txt".to_string()));
        let report = promote(&info, &baseline, &["a.txt".into()]).unwrap();
        assert!(report.applied.is_empty());
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "user\n");
    }

    #[test]
    fn promote_normalizes_traversal_paths() {
        let (hp, project) = make_plain_project("nongit-traversal");
        let info = match create_workspace(&hp, 1, "t", &project, u64::MAX, u64::MAX).unwrap() {
            CreateOutcome::Created(i) => i,
            o => panic!("{o:?}"),
        };
        let baseline = read_baseline(Path::new(&info.task_dir)).unwrap();
        let e = promote(&info, &baseline, &["../outside.txt".into()]).unwrap_err();
        assert!(format!("{e}").contains("refusing unsafe path"), "{e}");
    }

    #[test]
    fn task_changes_for_missing_task_dir_fails_cleanly() {
        let info = WorkspaceInfo {
            session: 1,
            task: "gone".into(),
            kind: WorkspaceKind::NonGitCopy,
            project_root: "/nonexistent/project".into(),
            head_commit: None,
            work_dir: "/nonexistent/workspace".into(),
            task_dir: "/nonexistent/task".into(),
            created_at: 0,
        };
        let baseline = Baseline {
            project_root: "/nonexistent/project".into(),
            head_commit: None,
            files: BTreeMap::new(),
            untracked: BTreeSet::new(),
            created_at: 0,
        };
        // Reading a missing dir is an error (not a panic).
        assert!(task_changes(&info, &baseline).is_err());
    }

    #[test]
    fn baseline_json_round_trip() {
        let mut files = BTreeMap::new();
        files.insert("a.txt".to_string(), Some("hash1".to_string()));
        files.insert("b.txt".to_string(), None);
        let mut untracked = BTreeSet::new();
        untracked.insert("u.txt".to_string());
        let b = Baseline {
            project_root: "/proj".into(),
            head_commit: Some("abc123".into()),
            files,
            untracked,
            created_at: 42,
        };
        let json = b.to_json();
        let text = json.to_string_pretty();
        let parsed = json::parse(&text).unwrap();
        assert_eq!(Baseline::from_json(&parsed).unwrap(), b);
    }
}
