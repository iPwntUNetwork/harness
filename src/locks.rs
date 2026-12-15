//! Project lock files: `~/.harness/locks/<hash-of-project-root>.lock`.
//!
//! Concurrency rule (build plan §2): one Coder task at a time per session, and
//! a session holds the project lock while it is open. A second session against
//! the same project warns and requires explicit confirmation before taking the
//! lock over.
//!
//! The lock is advisory and process-scoped: it records the owning session and
//! its PID. A lock whose owning process is gone is **stale** and is taken over
//! silently (no prompt).

use crate::error::{HarnessError, Result};
use crate::json::{self, Json};
use crate::paths::ensure_dir_private;
use crate::paths::HarnessPaths;
use crate::session::now_unix;
use crate::sha256::sha256_hex;
use std::fs;
use std::path::{Path, PathBuf};

/// Owner record stored in a lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockInfo {
    pub session: u32,
    pub pid: u32,
    pub started_at: u64,
    pub project_root: String,
}

impl LockInfo {
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("session", Json::uint(self.session as usize)),
            ("pid", Json::uint(self.pid as usize)),
            ("started_at", Json::uint(self.started_at as usize)),
            ("project_root", Json::str(&self.project_root)),
        ])
    }
    pub fn from_json(v: &Json) -> Option<LockInfo> {
        Some(LockInfo {
            session: v.get("session")?.as_u64()? as u32,
            pid: v.get("pid")?.as_u64()? as u32,
            started_at: v.get("started_at").and_then(|x| x.as_u64()).unwrap_or(0),
            project_root: v
                .get("project_root")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        })
    }
}

/// What the lock file for a project currently says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    /// No lock file.
    Free,
    /// Lock file exists but its owning process is gone.
    Stale(LockInfo),
    /// Locked by another live session (or another live process).
    HeldByOther(LockInfo),
    /// Locked by this session in a live process.
    HeldBySelf(LockInfo),
}

/// `~/.harness/locks/<sha256(project_root)[..16]>.lock`
pub fn lock_file(paths: &HarnessPaths, project_root: &Path) -> PathBuf {
    let canon = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let hex = sha256_hex(canon.display().to_string().as_bytes());
    paths.locks_dir().join(format!("{}.lock", &hex[..16]))
}

fn read_lock(path: &Path) -> Option<LockInfo> {
    let text = fs::read_to_string(path).ok()?;
    let v = json::parse(&text).ok()?;
    LockInfo::from_json(&v)
}

/// Is a process with this PID alive? (Linux: `/proc/<pid>` exists.)
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Inspect the lock state for `project_root` from the perspective of `session`.
pub fn inspect(paths: &HarnessPaths, project_root: &Path, session: u32) -> LockState {
    let path = lock_file(paths, project_root);
    let Some(info) = read_lock(&path) else {
        return if path.exists() {
            // Unreadable/corrupt lock file: treat as stale.
            LockState::Stale(LockInfo {
                session: 0,
                pid: 0,
                started_at: 0,
                project_root: project_root.display().to_string(),
            })
        } else {
            LockState::Free
        };
    };
    if !pid_alive(info.pid) {
        return LockState::Stale(info);
    }
    if info.session == session && info.pid == std::process::id() {
        return LockState::HeldBySelf(info);
    }
    LockState::HeldByOther(info)
}

/// Write the lock file for `session`/this process (taking it over if stale,
/// or after the caller obtained confirmation for `HeldByOther`).
pub fn acquire(paths: &HarnessPaths, project_root: &Path, session: u32) -> Result<LockInfo> {
    ensure_dir_private(&paths.locks_dir())?;
    let canon = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let info = LockInfo {
        session,
        pid: std::process::id(),
        started_at: now_unix(),
        project_root: canon.display().to_string(),
    };
    let path = lock_file(paths, &canon);
    fs::write(&path, info.to_json().to_string_pretty())
        .map_err(|e| HarnessError::io(format!("write {}", path.display()), e))?;
    Ok(info)
}

/// Remove the lock file if it is owned by `session` in this process.
pub fn release(paths: &HarnessPaths, project_root: &Path, session: u32) -> Result<()> {
    let path = lock_file(paths, project_root);
    if let Some(info) = read_lock(&path) {
        if info.session == session && info.pid == std::process::id() {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(tag: &str) -> (HarnessPaths, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "harness-lock-{tag}-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let hp = HarnessPaths::at(root.join("home"));
        (hp, project)
    }

    #[test]
    fn free_then_acquire_then_release() {
        let (hp, project) = paths("flow");
        assert_eq!(inspect(&hp, &project, 1), LockState::Free);
        let info = acquire(&hp, &project, 1).unwrap();
        assert_eq!(info.session, 1);
        assert_eq!(info.pid, std::process::id());
        // Same session in the same process sees HeldBySelf.
        assert!(matches!(inspect(&hp, &project, 1), LockState::HeldBySelf(_)));
        // Another session sees HeldByOther (live pid).
        assert!(matches!(inspect(&hp, &project, 2), LockState::HeldByOther(_)));
        release(&hp, &project, 1).unwrap();
        assert_eq!(inspect(&hp, &project, 1), LockState::Free);
        assert!(!lock_file(&hp, &project).exists());
    }

    #[test]
    fn release_by_other_session_does_not_remove_lock() {
        let (hp, project) = paths("release");
        acquire(&hp, &project, 1).unwrap();
        release(&hp, &project, 2).unwrap();
        assert!(lock_file(&hp, &project).exists());
        release(&hp, &project, 1).unwrap();
        assert!(!lock_file(&hp, &project).exists());
    }

    #[test]
    fn dead_owner_is_stale() {
        let (hp, project) = paths("stale");
        ensure_dir_private(&hp.locks_dir()).unwrap();
        let path = lock_file(&hp, &project);
        let dead = LockInfo {
            session: 7,
            pid: 4_000_000, // almost certainly not running
            started_at: 1,
            project_root: project.display().to_string(),
        };
        fs::write(&path, dead.to_json().to_string_pretty()).unwrap();
        assert!(!pid_alive(dead.pid));
        assert_eq!(inspect(&hp, &project, 1), LockState::Stale(dead));
        // Acquiring takes it over.
        let info = acquire(&hp, &project, 1).unwrap();
        assert_eq!(info.session, 1);
    }

    #[test]
    fn corrupt_lock_file_is_stale_not_fatal() {
        let (hp, project) = paths("corrupt");
        ensure_dir_private(&hp.locks_dir()).unwrap();
        fs::write(lock_file(&hp, &project), "not json").unwrap();
        assert!(matches!(inspect(&hp, &project, 1), LockState::Stale(_)));
    }

    #[test]
    fn lock_file_name_is_stable_for_same_project() {
        let (hp, project) = paths("name");
        let a = lock_file(&hp, &project);
        let b = lock_file(&hp, &project);
        assert_eq!(a, b);
        let other = project.parent().unwrap().join("other");
        fs::create_dir_all(&other).unwrap();
        assert_ne!(lock_file(&hp, &project), lock_file(&hp, &other));
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with(".lock"));
        assert_eq!(name.len(), 16 + 5);
    }
}
