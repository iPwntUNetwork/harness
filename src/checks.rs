//! Verification: project-local checks (`<project>/harness.toml` `[[checks]]`)
//! and the evidence helpers exposed to the Manager (build plan §5).
//!
//! - [`load_project_checks`] reads `<project>/harness.toml` (configured checks
//!   only — the Manager or Coder can never invent arbitrary commands).
//! - [`run_check`] executes one check argv in the task workspace with a
//!   timeout (whole process group killed on timeout) and returns
//!   `{exit_code, duration_s, stdout_tail, stderr_tail, truncated}`.
//! - [`verify_diff`] summarizes the task diff versus the baseline: files
//!   added/modified/deleted, `+n/-m` per file, and a unified diff capped at N
//!   lines.

use crate::config::{parse_check, Check};
use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::proc::run_with_timeout;
use crate::toml::{expand_env, parse_toml, EnvLookup};
use crate::workspace::{self, Baseline, WorkspaceInfo};
use std::path::Path;
use std::time::Duration;

/// Output tail length (characters) kept from each check stream.
pub const TAIL_CHARS: usize = 4000;
/// Maximum lines in the unified diff returned by `verify_diff`.
pub const DEFAULT_DIFF_LINES: usize = 200;

/// Load checks from `<project>/harness.toml`. A missing file yields an empty
/// list; an invalid file is an error (config error).
pub fn load_project_checks(project_root: &Path, env: &EnvLookup) -> Result<Vec<Check>> {
    let path = project_root.join("harness.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(HarnessError::io(format!("read {}", path.display()), e)),
    };
    let raw = parse_toml(&text).map_err(|e| {
        HarnessError::config(format!("harness.toml: {e}"))
    })?;
    let expanded = expand_env(&raw, env, false)?;
    let mut checks = Vec::new();
    if let Some(c) = expanded.get("checks") {
        let items = c
            .as_arr()
            .ok_or_else(|| HarnessError::config("harness.toml: checks must be an array of tables"))?;
        for (i, item) in items.iter().enumerate() {
            checks.push(parse_check(item, &format!("harness.toml checks[{i}]"))?);
        }
    }
    // Reject duplicate names (ambiguous for run_check(<name>)).
    for (i, c) in checks.iter().enumerate() {
        if checks[..i].iter().any(|o| o.name == c.name) {
            return Err(HarnessError::config(format!(
                "harness.toml: duplicate check name '{}'",
                c.name
            )));
        }
    }
    Ok(checks)
}

/// Evidence from one check run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub command: Vec<String>,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub stdout_tail: String,
    pub stderr_tail: String,
    /// True when stdout or stderr was cut to the tail window.
    pub truncated: bool,
}

impl CheckResult {
    pub fn success(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }

    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("name", Json::str(&self.name)),
            (
                "command",
                Json::Arr(self.command.iter().map(Json::str).collect()),
            ),
            ("exit_code", Json::int(self.exit_code as i64)),
            ("duration_s", Json::Num(self.duration_ms as f64 / 1000.0)),
            ("timed_out", Json::bool(self.timed_out)),
            ("stdout_tail", Json::str(&self.stdout_tail)),
            ("stderr_tail", Json::str(&self.stderr_tail)),
            ("truncated", Json::bool(self.truncated)),
            ("ok", Json::bool(self.success())),
        ])
    }

    /// Short human-readable summary line for the activity view.
    pub fn summary_line(&self) -> String {
        format!(
            "check '{}': {} ({:.1}s){}",
            self.name,
            if self.timed_out {
                "TIMEOUT".to_string()
            } else if self.exit_code == 0 {
                "ok".to_string()
            } else {
                format!("exit {}", self.exit_code)
            },
            self.duration_ms as f64 / 1000.0,
            if self.truncated { " [output truncated]" } else { "" }
        )
    }
}

/// Keep the last `max_chars` characters of `s` (char boundary safe).
pub fn tail_chars(s: &str, max_chars: usize) -> (String, bool) {
    let count = s.chars().count();
    if count <= max_chars {
        return (s.to_string(), false);
    }
    let skip = count - max_chars;
    let tail: String = s.chars().skip(skip).collect();
    (tail, true)
}

/// Run one configured check in `cwd` (argv form, no shell interpolation).
pub fn run_check(check: &Check, cwd: &Path, cancel: Option<&crate::cancel::CancelFlag>) -> CheckResult {
    let prog = &check.command[0];
    let args: Vec<String> = check.command[1..].to_vec();
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let timeout = Duration::from_secs(check.timeout_seconds.max(1));
    let started = std::time::Instant::now();
    // Cancellation: run in a helper thread when a flag is supplied so the
    // polling loop can abort early; otherwise a straight timeout call.
    let out = match cancel {
        None => run_with_timeout(prog, &arg_refs, Some(cwd), timeout),
        Some(flag) => {
            let (tx, rx) = std::sync::mpsc::channel();
            let prog_owned = prog.clone();
            let args_owned = args.clone();
            let cwd_owned = cwd.to_path_buf();
            std::thread::spawn(move || {
                let refs: Vec<&str> = args_owned.iter().map(|s| s.as_str()).collect();
                let r = run_with_timeout(&prog_owned, &refs, Some(&cwd_owned), timeout);
                let _ = tx.send(r);
            });
            let deadline = started + timeout + Duration::from_secs(2);
            loop {
                if flag.is_cancelled() {
                    break Ok(crate::proc::ProcOutput {
                        exit_code: -1,
                        stdout: String::new(),
                        stdout_bytes: Vec::new(),
                        stderr: "cancelled".into(),
                        timed_out: false,
                        duration_ms: started.elapsed().as_millis() as u64,
                    });
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(r) => break r,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if std::time::Instant::now() >= deadline {
                            break Ok(crate::proc::ProcOutput {
                                exit_code: -1,
                                stdout: String::new(),
                                stdout_bytes: Vec::new(),
                                stderr: "check thread did not finish".into(),
                                timed_out: true,
                                duration_ms: started.elapsed().as_millis() as u64,
                            });
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        break Err(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            "check thread panicked",
                        ))
                    }
                }
            }
        }
    };
    match out {
        Ok(o) => {
            let (so, t1) = tail_chars(&o.stdout, TAIL_CHARS);
            let (se, t2) = tail_chars(&o.stderr, TAIL_CHARS);
            CheckResult {
                name: check.name.clone(),
                command: check.command.clone(),
                exit_code: o.exit_code,
                duration_ms: o.duration_ms,
                timed_out: o.timed_out,
                stdout_tail: so,
                stderr_tail: se,
                truncated: t1 || t2,
            }
        }
        Err(e) => CheckResult {
            name: check.name.clone(),
            command: check.command.clone(),
            exit_code: -1,
            duration_ms: started.elapsed().as_millis() as u64,
            timed_out: false,
            stdout_tail: String::new(),
            stderr_tail: format!("could not start check: {e}"),
            truncated: false,
        },
    }
}

/// Diff evidence returned by `verify_diff` (build plan §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEvidence {
    pub files: Vec<DiffFile>,
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    pub unified_diff: String,
    pub diff_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub kind: &'static str,
    pub added_lines: u64,
    pub deleted_lines: u64,
    pub binary: bool,
}

impl DiffEvidence {
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            (
                "files",
                Json::Arr(
                    self.files
                        .iter()
                        .map(|f| {
                            Json::obj(vec![
                                ("path", Json::str(&f.path)),
                                ("kind", Json::str(f.kind)),
                                ("added", Json::uint(f.added_lines as usize)),
                                ("deleted", Json::uint(f.deleted_lines as usize)),
                                ("binary", Json::bool(f.binary)),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("added", Json::uint(self.added)),
            ("modified", Json::uint(self.modified)),
            ("deleted", Json::uint(self.deleted)),
            ("truncated", Json::bool(self.diff_truncated)),
            ("unified_diff", Json::str(&self.unified_diff)),
        ])
    }

    /// Compact text rendering for the model / activity view.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "diff vs baseline: {} added, {} modified, {} deleted\n",
            self.added, self.modified, self.deleted
        ));
        for f in &self.files {
            if f.binary {
                out.push_str(&format!("  {} {} (binary)\n", f.kind, f.path));
            } else {
                out.push_str(&format!(
                    "  {} {} (+{}/-{})\n",
                    f.kind, f.path, f.added_lines, f.deleted_lines
                ));
            }
        }
        if !self.unified_diff.is_empty() {
            out.push_str("--- unified diff ---\n");
            out.push_str(&self.unified_diff);
            if !self.unified_diff.ends_with('\n') {
                out.push('\n');
            }
            if self.diff_truncated {
                out.push_str("(diff truncated)\n");
            }
        }
        out
    }
}

/// Compute diff evidence for the task workspace versus its baseline.
pub fn verify_diff(
    info: &WorkspaceInfo,
    baseline: &Baseline,
    max_lines: usize,
) -> Result<DiffEvidence> {
    let changes = workspace::task_changes(info, baseline)?;
    let mut files = Vec::new();
    let (mut added, mut modified, mut deleted) = (0, 0, 0);
    for c in &changes {
        let kind = match c.kind {
            workspace::ChangeKind::Added => {
                added += 1;
                "added"
            }
            workspace::ChangeKind::Modified => {
                modified += 1;
                "modified"
            }
            workspace::ChangeKind::Deleted => {
                deleted += 1;
                "deleted"
            }
        };
        let stats = workspace::change_line_stats(info, c);
        let (al, dl) = stats.unwrap_or((0, 0));
        let binary = stats.is_none() && c.kind != workspace::ChangeKind::Deleted;
        files.push(DiffFile {
            path: c.path.clone(),
            kind,
            added_lines: al,
            deleted_lines: dl,
            binary,
        });
    }
    let unified = unified_diff_for_task(info, baseline, &changes, max_lines)?;
    Ok(DiffEvidence {
        files,
        added,
        modified,
        deleted,
        unified_diff: unified.0,
        diff_truncated: unified.1,
    })
}

/// Build a capped unified diff for the task changes.
fn unified_diff_for_task(
    info: &WorkspaceInfo,
    baseline: &Baseline,
    changes: &[workspace::Change],
    max_lines: usize,
) -> Result<(String, bool)> {
    if changes.is_empty() {
        return Ok((String::new(), false));
    }
    let work_dir = Path::new(&info.work_dir);
    let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();

    // Git worktree: one path-filtered `git diff` against the workspace HEAD.
    // (Dirty state that pre-dates the task is excluded because only task
    // changes are listed; the diff may include the user's line edits inside a
    // touched file, which is acceptable context for the verifier.)
    if info.kind == workspace::WorkspaceKind::GitWorktree {
        let mut args: Vec<&str> = vec!["diff", "--no-color", "HEAD", "--"];
        for p in &paths {
            args.push(p.as_str());
        }
        if let Ok(out) = run_with_timeout("git", &args, Some(work_dir), Duration::from_secs(30)) {
            if out.success() && !out.stdout.trim().is_empty() {
                // `git diff HEAD` does not show untracked files; append
                // synthetic sections for added files that are untracked.
                let mut text = out.stdout;
                for c in changes {
                    if c.kind == workspace::ChangeKind::Added
                        && !text.contains(&format!("+++ b/{}", c.path))
                    {
                        let sec = synthetic_diff_section(info, baseline, c);
                        if !sec.is_empty() {
                            text.push_str(&sec);
                        }
                    }
                }
                return Ok(cap_lines(text, max_lines));
            }
        }
    }

    let mut text = String::new();
    for c in changes {
        let sec = synthetic_diff_section(info, baseline, c);
        if !sec.is_empty() {
            text.push_str(&sec);
        }
    }
    Ok(cap_lines(text, max_lines))
}

/// Keep at most `max_lines` lines; reports whether anything was cut.
fn cap_lines(text: String, max_lines: usize) -> (String, bool) {
    let count = text.lines().count();
    if count <= max_lines {
        return (text, false);
    }
    let kept: Vec<&str> = text.lines().take(max_lines).collect();
    let mut out = kept.join("\n");
    out.push('\n');
    (out, true)
}

/// Best-effort textual diff for non-git workspaces / new files.
fn synthetic_diff_section(
    info: &WorkspaceInfo,
    baseline: &Baseline,
    c: &workspace::Change,
) -> String {
    match c.kind {
        workspace::ChangeKind::Added => {
            let p = Path::new(&info.work_dir).join(&c.path);
            let Ok(bytes) = std::fs::read(&p) else {
                return String::new();
            };
            if bytes.iter().take(8000).any(|b| *b == 0) {
                return format!("Binary file {} added\n", c.path);
            }
            let text = String::from_utf8_lossy(&bytes);
            let mut out = format!("--- /dev/null\n+++ b/{}\n", c.path);
            for line in text.lines().take(200) {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        workspace::ChangeKind::Deleted => {
            format!("--- a/{}\n+++ /dev/null\n(deleted)\n", c.path)
        }
        workspace::ChangeKind::Modified => {
            let _ = baseline;
            format!(
                "--- a/{}\n+++ b/{}\n(modified; content hash changed)\n",
                c.path, c.path
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::HarnessPaths;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness-checks-{tag}-{}-{}",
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
    fn load_project_checks_from_harness_toml() {
        let dir = tmp("load");
        fs::write(
            dir.join("harness.toml"),
            r#"
[[checks]]
name = "echo"
command = ["python3", "-c", "print('ok')"]
timeout_seconds = 10

[[checks]]
name = "true"
command = ["true"]
"#,
        )
        .unwrap();
        let env = EnvLookup::from_pairs(&[]);
        let checks = load_project_checks(&dir, &env).unwrap();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].name, "echo");
        assert_eq!(checks[0].command, vec!["python3", "-c", "print('ok')"]);
        assert_eq!(checks[0].timeout_seconds, 10);
        assert_eq!(checks[1].timeout_seconds, 600);
        // Missing file → no checks (diff inspection only).
        let empty = tmp("empty");
        assert!(load_project_checks(&empty, &env).unwrap().is_empty());
        // Duplicate names rejected.
        fs::write(
            dir.join("harness.toml"),
            "[[checks]]\nname = \"a\"\ncommand = [\"true\"]\n[[checks]]\nname = \"a\"\ncommand = [\"true\"]\n",
        )
        .unwrap();
        assert!(load_project_checks(&dir, &env).is_err());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn run_check_captures_exit_code_and_tails() {
        let dir = tmp("run");
        let ok = Check {
            name: "ok".into(),
            command: vec!["python3".into(), "-c".into(), "print('hello check')".into()],
            timeout_seconds: 10,
        };
        let r = run_check(&ok, &dir, None);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.exit_code, 0);
        assert!(r.stdout_tail.contains("hello check"));
        assert!(!r.truncated);
        assert!(r.summary_line().contains("check 'ok': ok"));

        let fail = Check {
            name: "fail".into(),
            command: vec![
                "python3".into(),
                "-c".into(),
                "import sys; print('out'); print('err', file=sys.stderr); sys.exit(3)".into(),
            ],
            timeout_seconds: 10,
        };
        let r = run_check(&fail, &dir, None);
        assert!(!r.success());
        assert_eq!(r.exit_code, 3);
        assert!(r.stdout_tail.contains("out"));
        assert!(r.stderr_tail.contains("err"));
        assert!(r.summary_line().contains("exit 3"));

        // Timeout: whole process group killed, timed_out set.
        let slow = Check {
            name: "slow".into(),
            command: vec!["sh".into(), "-c".into(), "echo start; sleep 30".into()],
            timeout_seconds: 1,
        };
        let t0 = std::time::Instant::now();
        let r = run_check(&slow, &dir, None);
        assert!(r.timed_out, "{r:?}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert!(r.summary_line().contains("TIMEOUT"));

        // Missing binary.
        let missing = Check {
            name: "missing".into(),
            command: vec!["definitely-not-a-binary-xyz".into()],
            timeout_seconds: 5,
        };
        let r = run_check(&missing, &dir, None);
        assert!(!r.success());
        assert!(r.stderr_tail.contains("could not start"), "{r:?}");

        // Cancellation.
        let flag = crate::cancel::CancelFlag::new();
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            f2.cancel();
        });
        let slow2 = Check {
            name: "slow2".into(),
            command: vec!["sh".into(), "-c".into(), "sleep 30".into()],
            timeout_seconds: 30,
        };
        let t0 = std::time::Instant::now();
        let r = run_check(&slow2, &dir, Some(&flag));
        assert!(t0.elapsed() < Duration::from_secs(3));
        assert!(!r.success());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_chars_keeps_the_end() {
        let (t, cut) = tail_chars("abcdefghij", 4);
        assert_eq!(t, "ghij");
        assert!(cut);
        let (t, cut) = tail_chars("abc", 10);
        assert_eq!(t, "abc");
        assert!(!cut);
        let (t, cut) = tail_chars("héllo→wörld", 5);
        assert_eq!(t, "wörld");
        assert!(cut);
    }

    #[test]
    fn verify_diff_reports_added_modified_deleted_with_capped_diff() {
        // Build a git project + workspace with one of each change.
        let root = tmp("viff");
        let paths = HarnessPaths::at(root.join("home"));
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();
        let git = |args: &[&str]| {
            let out = crate::proc::run_with_timeout(
                "git",
                args,
                Some(&proj),
                Duration::from_secs(30),
            )
            .unwrap();
            assert!(out.success(), "git {args:?}: {}", out.stderr);
        };
        git(&["init", "-q", "."]);
        git(&["config", "user.email", "t@example.test"]);
        git(&["config", "user.name", "test"]);
        fs::write(proj.join("a.txt"), "line1\nline2\n").unwrap();
        fs::write(proj.join("b.txt"), "bye\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);

        let outcome = workspace::create_workspace(
            &paths,
            1,
            "t1",
            &proj,
            100_000_000,
            100_000,
        )
        .unwrap();
        let info = match outcome {
            workspace::CreateOutcome::Created(i) => i,
            other => panic!("unexpected {other:?}"),
        };
        let baseline = workspace::read_baseline(Path::new(&info.task_dir)).unwrap();
        let ws = Path::new(&info.work_dir);
        fs::write(ws.join("a.txt"), "line1\nCHANGED\nline3\n").unwrap();
        fs::remove_file(ws.join("b.txt")).unwrap();
        fs::write(ws.join("new.txt"), "fresh\nfile\n").unwrap();

        let ev = verify_diff(&info, &baseline, 200).unwrap();
        assert_eq!(ev.added, 1);
        assert_eq!(ev.modified, 1);
        assert_eq!(ev.deleted, 1);
        let kinds: Vec<(&str, &str)> = ev.files.iter().map(|f| (f.kind, f.path.as_str())).collect();
        assert!(kinds.contains(&("added", "new.txt")), "{kinds:?}");
        assert!(kinds.contains(&("modified", "a.txt")), "{kinds:?}");
        assert!(kinds.contains(&("deleted", "b.txt")), "{kinds:?}");
        let text = ev.to_text();
        assert!(text.contains("1 added, 1 modified, 1 deleted"), "{text}");
        assert!(text.contains("+CHANGED") || text.contains("+2/-1") || text.contains("modified a.txt"), "{text}");
        // Capping: with max_lines = 2 the diff is truncated.
        let ev2 = verify_diff(&info, &baseline, 2).unwrap();
        assert!(ev2.diff_truncated, "{}", ev2.unified_diff);
        assert!(ev2.unified_diff.lines().count() <= 2);
        // JSON shape for the model.
        let j = ev.to_json();
        assert_eq!(j.get("added").unwrap().as_u64(), Some(1));
        assert_eq!(j.get("modified").unwrap().as_u64(), Some(1));
        assert_eq!(j.get("deleted").unwrap().as_u64(), Some(1));
        assert_eq!(j.get("files").unwrap().as_arr().unwrap().len(), 3);
        // Clean up.
        workspace::remove_workspace(&info).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
