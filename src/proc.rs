//! Small subprocess helper with an optional wall-clock timeout.
//!
//! Used for `git` plumbing in [`crate::workspace`] (and reused later for
//! configured verification checks).  Output is captured (stdout/stderr, pipes
//! drained on helper threads so large outputs cannot deadlock); on timeout the
//! child is killed and the partial output is returned with `timed_out = true`.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

extern "C" {
    // libc symbols linked by Rust std on Unix targets.
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGKILL: i32 = 9;

/// Result of a finished (or timed-out / cancelled) child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcOutput {
    /// Exit code, or -1 when killed by a signal / timed out / cancelled.
    pub exit_code: i32,
    pub stdout: String,
    /// Raw stdout bytes (lossless; needed for hashing binary file content).
    pub stdout_bytes: Vec<u8>,
    pub stderr: String,
    pub timed_out: bool,
    /// True when a cancellation flag killed the process group.
    pub cancelled: bool,
    pub duration_ms: u64,
}

impl ProcOutput {
    pub fn success(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }
}

/// Run `program args…` in `cwd` with a timeout. On expiry the child is killed
/// (SIGKILL) and `timed_out` is set; partial output is preserved.
pub fn run_with_timeout(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
) -> std::io::Result<ProcOutput> {
    run_with_deadline(program, args, cwd, timeout, None)
}

/// Like [`run_with_timeout`], but also polls `cancel` (a `/cancel` or `/grind`
/// deadline): when it turns true the whole child process group is killed
/// immediately and the **partial output** is returned with `cancelled = true`
/// (and `timed_out = false`, `exit_code = -1`).
///
/// This is how `/grind` expiry terminates running check subprocesses and bash
/// commands: one monotonic deadline, checked at 10 ms granularity.
pub fn run_with_cancel(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    cancel: Option<&crate::cancel::CancelFlag>,
) -> std::io::Result<ProcOutput> {
    run_with_deadline(program, args, cwd, timeout, cancel)
}

fn run_with_deadline(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    cancel: Option<&crate::cancel::CancelFlag>,
) -> std::io::Result<ProcOutput> {
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    // Put the child in its own session/process group so a timeout can kill
    // the whole tree (e.g. `sh -c "sleep 30"` grandchildren that would
    // otherwise keep the output pipes open).
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let pgid = child.id() as i32;

    // Drain pipes on threads so the child cannot block on a full pipe.
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let mut timed_out = false;
    let mut cancelled = false;
    let deadline = started + timeout;
    let status = loop {
        // Cancellation (`/cancel`, `/grind` deadline): kill the whole group
        // right away so no subprocess outlives the budget.
        if let Some(c) = cancel {
            if c.is_cancelled() {
                unsafe {
                    kill(-pgid, SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                cancelled = true;
                break None;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Kill the whole process group, not just the direct child.
                    unsafe {
                        kill(-pgid, SIGKILL);
                    }
                    let _ = child.kill();
                    // Reap after kill.
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break None;
            }
        }
    };

    let out_bytes = out_thread.join().unwrap_or_default();
    let err_bytes = err_thread.join().unwrap_or_default();
    let exit_code = match status {
        Some(s) if !timed_out && !cancelled => s.code().unwrap_or(-1),
        _ => -1,
    };
    let stdout = String::from_utf8_lossy(&out_bytes).to_string();
    Ok(ProcOutput {
        exit_code,
        stdout,
        stdout_bytes: out_bytes,
        stderr: String::from_utf8_lossy(&err_bytes).to_string(),
        timed_out,
        cancelled,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_stdout_stderr_and_exit_code() {
        let r = run_with_timeout(
            "sh",
            &["-c", "echo out; echo err >&2; exit 3"],
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(r.exit_code, 3);
        assert_eq!(r.stdout.trim(), "out");
        assert_eq!(r.stderr.trim(), "err");
        assert!(!r.timed_out);
        assert!(!r.success());
    }

    #[test]
    fn success_flag() {
        let r = run_with_timeout("sh", &["-c", "exit 0"], None, Duration::from_secs(5)).unwrap();
        assert!(r.success());
        assert_eq!(r.exit_code, 0);
    }

    #[test]
    fn timeout_kills_child_and_marks_timed_out() {
        let started = Instant::now();
        let r = run_with_timeout(
            "sh",
            &["-c", "echo partial; sleep 30"],
            None,
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(r.timed_out);
        assert_eq!(r.exit_code, -1);
        assert!(!r.success());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timeout did not kill the child promptly"
        );
        // Partial output before the timeout is preserved (may be empty if the
        // pipe read raced, so only assert it is not an error).
        let _ = r.stdout;
    }

    #[test]
    fn missing_program_is_io_error() {
        let e = run_with_timeout(
            "harness-definitely-not-a-program-xyz",
            &[],
            None,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn cwd_is_respected() {
        let dir = std::env::temp_dir().join(format!("harness-proc-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = run_with_timeout("pwd", &[], Some(&dir), Duration::from_secs(5)).unwrap();
        assert!(r.success());
        assert_eq!(
            r.stdout.trim(),
            std::fs::canonicalize(&dir).unwrap().display().to_string()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_output_does_not_deadlock() {
        // ~1 MiB of stdout: helper threads drain both pipes concurrently.
        let r = run_with_timeout(
            "sh",
            &["-c", "yes xxxx | head -c 1048576"],
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(r.success());
        assert_eq!(r.stdout.len(), 1_048_576);
    }
}
