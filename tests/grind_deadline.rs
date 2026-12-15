//! Phase 7: `/grind` monotonic deadline behavior — one deadline covering model
//! waits, tool execution and check subprocesses; partial state preserved.

mod common;

use common::{json_str, Mock};
use harness::json::Json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_harness")
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "harness-grind-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Native NDJSON stream body for a tool call.
fn native_tool_call(name: &str, args: Json) -> String {
    let line1 = Json::obj(vec![
        ("model", Json::str("test:model")),
        (
            "message",
            Json::obj(vec![
                ("role", Json::str("assistant")),
                ("content", Json::str("")),
                (
                    "tool_calls",
                    Json::Arr(vec![Json::obj(vec![
                        ("id", Json::str("call_g1")),
                        (
                            "function",
                            Json::obj(vec![
                                ("index", Json::uint(0)),
                                ("name", Json::str(name)),
                                ("arguments", args),
                            ]),
                        ),
                    ])]),
                ),
            ]),
        ),
        ("done", Json::bool(false)),
    ])
    .to_string_compact();
    let line2 = r#"{"model":"test:model","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":10,"eval_count":2}"#;
    format!("{line1}\n{line2}\n")
}

fn chat_route(needles: &[&str], body: &str, times: Option<u32>) -> String {
    let mut parts = vec![
        r#""method":"POST""#.to_string(),
        r#""path":"/api/chat""#.to_string(),
        r#""content_type":"application/x-ndjson""#.to_string(),
        format!("\"body\":{}", json_str(body)),
        format!(
            "\"body_contains\":[{}]",
            needles.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(",")
        ),
    ];
    if let Some(t) = times {
        parts.push(format!("\"times\":{t}"));
    }
    format!("{{{}}}", parts.join(","))
}

fn write_config(home: &Path, mock: &Mock) {
    fs::write(
        home.join("config.toml"),
        format!(
            r#"[general]
protocol = "native"
default_mode = "non-destructive"

[agents.manager]
base_url = "{url}"
protocol = "native"
model = "test:model"
temperature = 0.3
context_limit = 16384

[agents.coder]
base_url = "{url}"
protocol = "native"
model = "test:model"
temperature = 0.2
context_limit = 32768

[agents.planner]
base_url = "{url}"
protocol = "native"
model = "test:model"
temperature = 0.4
context_limit = 16384
"#,
            url = mock.base_url
        ),
    )
    .unwrap();
}

fn run_stdin(home: &Path, cwd: &Path, args: &[&str], input: &str) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(bin())
        .args(args)
        .current_dir(cwd)
        .env("HARNESS_HOME", home)
        .env_remove("HARNESS_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn harness");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait harness")
}

#[test]
fn grind_deadline_kills_a_running_check_subprocess() {
    // The Manager delegates a task to the Coder. The Coder's reply is a
    // `run_check` call for a check that sleeps 60 s. `/grind 3s` must kill
    // that subprocess at the deadline and return promptly.
    let routes = [
        // Coder's tool turn: run the slow check (sleeps 60 s).
        chat_route(
            &["Work inside the task workspace"],
            &native_tool_call("run_check", Json::obj(vec![("name", Json::str("slow"))])),
            Some(1),
        ),
        // Manager's first turn: delegate the task to the Coder. `/grind 3s`
        // uses the default grind goal text.
        chat_route(
            &["Keep working on the current task"],
            &native_tool_call(
                "delegate_coder",
                Json::obj(vec![
                    ("task", Json::str("slowtask")),
                    ("brief", Json::str("Run the slow check")),
                    ("acceptance_criteria", Json::str("slow check passes")),
                ]),
            ),
            Some(1),
        ),
    ];
    let mock = Mock::start(&routes.join(","));
    let home = tmp("check-kill-home");
    let proj = tmp("check-kill-proj");
    // Initialize git project.
    assert!(Command::new("git").args(["init", "-q", "."]).current_dir(&proj).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.email", "t@example.test"]).current_dir(&proj).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.name", "test"]).current_dir(&proj).status().unwrap().success());
    fs::write(proj.join("README.md"), "# demo\n").unwrap();
    assert!(Command::new("git").args(["add", "-A"]).current_dir(&proj).status().unwrap().success());
    assert!(Command::new("git").args(["commit", "-qm", "init"]).current_dir(&proj).status().unwrap().success());
    // A check that leaves a marker and sleeps; the marker pid must be dead
    // after the deadline kills the process group.
    let pid_file = proj.join("slow-check.pid");
    fs::write(
        proj.join("harness.toml"),
        format!(
            "[[checks]]\nname = \"slow\"\ncommand = [\"sh\", \"-c\", \"echo $$ > {}; exec sleep 60\"]\ntimeout_seconds = 120\n",
            json_str(&pid_file.display().to_string()).trim_matches('"').replace('\\', "\\\\")
        ),
    )
    .unwrap();
    write_config(&home, &mock);
    assert!(Command::new(bin())
        .args(["init"])
        .current_dir(&proj)
        .env("HARNESS_HOME", &home)
        .status()
        .unwrap()
        .success());

    let t0 = Instant::now();
    let out = run_stdin(&home, &proj, &["--repl", "--yes"], "/grind 3s\n");
    let elapsed = t0.elapsed();
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "stderr: {se}\nstdout: {so}");
    assert!(
        elapsed < Duration::from_secs(20),
        "grind did not stop at the deadline: {elapsed:?}\nstdout: {so}"
    );
    assert!(elapsed >= Duration::from_secs(2), "deadline fired early: {elapsed:?}");
    assert!(
        so.contains("(stopped: deadline)") || so.contains("[stopped] deadline"),
        "expected a deadline stop in output: {so}"
    );
    // The check subprocess must be dead (killed as a process group).
    if let Ok(pid_text) = fs::read_to_string(&pid_file) {
        if let Ok(pid) = pid_text.trim().parse::<i32>() {
            // Give the kill a moment to reap.
            std::thread::sleep(Duration::from_millis(200));
            let alive = unsafe { libc_kill(pid, 0) == 0 };
            assert!(!alive, "check subprocess pid {pid} survived the deadline");
        }
    }
    // The workspace and attempt log are preserved: events contain the grind
    // and cancelled marks and the workspace directory still exists.
    let events = fs::read_to_string(home.join("sessions/1/events.jsonl")).unwrap_or_default();
    assert!(events.contains("workspace_created") || events.contains("delegation"), "{events}");
    let ws_root = home.join("workspaces/1");
    assert!(ws_root.is_dir(), "workspace dir was removed on deadline");
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&proj);
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[test]
fn grind_duration_normalization_equivalence() {
    // `300s`, `5m` and `300` (bare, only via parse_duration allow_bare) map to
    // the same budget. The REPL rejects bare numbers; `5m` and `300s` are
    // accepted forms — verify via parse_duration.
    use harness::cancel::{format_duration, parse_duration};
    let max = 86_400;
    assert_eq!(
        parse_duration("300s", max, false).unwrap(),
        parse_duration("5m", max, false).unwrap()
    );
    assert_eq!(
        parse_duration("1h30m", max, false).unwrap(),
        parse_duration("90m", max, false).unwrap()
    );
    assert_eq!(format_duration(parse_duration("90m", max, false).unwrap()), "1h30m");
    assert!(parse_duration("300", max, false).is_err());
    assert!(parse_duration("24h", max, false).is_ok());
    assert!(parse_duration("86401s", max, false).is_err());
}
