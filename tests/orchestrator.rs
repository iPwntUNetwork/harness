//! Phase 6 integration tests: orchestrator flows (Manager → Coder delegation,
//! verification evidence, repair cap, workspace confinement) against the
//! fixture mock model server.
//!
//! Requires `python3`, `curl`, and `git`.

mod common;

use common::{json_str, Mock};
use harness::json::{self, Json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_harness")
}

fn fresh_home(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "harness-orch-home-{tag}-{}-{}",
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

fn project_dir(tag: &str, git: bool) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "harness-orch-proj-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    if git {
        let ok = Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(&d)
            .status()
            .expect("git init")
            .success();
        assert!(ok);
        for (k, v) in [("user.email", "t@example.test"), ("user.name", "test")] {
            assert!(Command::new("git")
                .args(["config", k, v])
                .current_dir(&d)
                .status()
                .unwrap()
                .success());
        }
        fs::write(d.join("README.md"), "# demo\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "-A"])
            .current_dir(&d)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["commit", "-qm", "init"])
            .current_dir(&d)
            .status()
            .unwrap()
            .success());
    }
    d
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .current_dir(cwd)
        .env("HARNESS_HOME", home)
        .env_remove("HARNESS_CONFIG")
        .stdin(Stdio::null())
        .output()
        .expect("run harness")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

/// Build a native NDJSON stream body for a plain text answer.
fn native_text(text: &str) -> String {
    let line1 = Json::obj(vec![
        ("model", Json::str("test:model")),
        (
            "message",
            Json::obj(vec![
                ("role", Json::str("assistant")),
                ("content", Json::str(text)),
            ]),
        ),
        ("done", Json::bool(false)),
    ])
    .to_string_compact();
    let line2 = r#"{"model":"test:model","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":20,"eval_count":5}"#;
    format!("{line1}\n{line2}\n")
}

/// Build a native NDJSON stream body for a tool call.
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
                        ("id", Json::str("call_test_1")),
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
    let line2 = r#"{"model":"test:model","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":20,"eval_count":5}"#;
    format!("{line1}\n{line2}\n")
}

/// Route config for a POST /api/chat matched by `body_contains`.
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

[permissions]
auto_promote = true

[limits]
max_repair_cycles = 1

[checks]
name = "placeholder"
"#,
        ),
    )
    .ok();
    // The above [checks] block is invalid TOML shape; write the real config.
    fs::write(
        home.join("config.toml"),
        format!(
            r#"[general]
protocol = "native"
default_mode = "non-destructive"

[permissions]
auto_promote = true

[limits]
max_repair_cycles = 1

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

fn read_events(home: &Path, session: u32) -> Vec<Json> {
    let path = home.join(format!("sessions/{session}/events.jsonl"));
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| json::parse(l).unwrap())
        .collect()
}

fn event_kinds(events: &[Json]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| e.get("kind").and_then(|k| k.as_str()).map(|s| s.to_string()))
        .collect()
}

// ---------------------------------------------------------------------------
// Manager → Coder → verification → promotion
// ---------------------------------------------------------------------------

#[test]
fn manager_delegates_to_coder_verifies_and_promotes() {
    let routes = [
        // Manager final judgement (after Coder report + evidence).
        chat_route(
            &["Coder report"],
            &native_text("All acceptance criteria met. Status: complete."),
            Some(1),
        ),
        // Coder final answer (after tool result).
        chat_route(&[r#""role":"tool""#], &native_text("Implemented hello.txt in the workspace."), Some(1)),
        // Coder first turn: write the file.
        chat_route(
            &["Work inside the task workspace"],
            &native_tool_call(
                "write",
                json::parse(r#"{"path":"hello.txt","content":"hi there\n"}"#).unwrap(),
            ),
            Some(1),
        ),
        // Manager first turn: delegate to the Coder.
        chat_route(
            &["Add a greeting file"],
            &native_tool_call(
                "delegate_coder",
                json::parse(
                    r#"{"task":"greet","brief":"Create hello.txt containing the words hi there","acceptance_criteria":"hello.txt exists in the workspace and contains hi there"}"#,
                )
                .unwrap(),
            ),
            Some(1),
        ),
    ];
    let mock = Mock::start(&routes.join(","));
    let home = fresh_home("mgr-flow");
    let proj = project_dir("mgr-flow", true);
    write_config(&home, &mock);
    // Project-local check: hello.txt must exist in the workspace.
    fs::write(
        proj.join("harness.toml"),
        "[[checks]]\nname = \"hello-exists\"\ncommand = [\"sh\", \"-c\", \"test -f hello.txt\"]\ntimeout_seconds = 20\n",
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());

    let out = run(
        &home,
        &proj,
        &["run", "manager", "Add", "a", "greeting", "file", "--task", "greet", "--yes"],
    );
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let so = stdout(&out);
    assert!(so.contains("[delegate #1] task 'greet'"), "stdout: {so}");
    assert!(so.contains("[tool] manager: delegate_coder"), "stdout: {so}");
    assert!(so.contains("[tool] coder: write {\"path\":\"hello.txt\""), "stdout: {so}");
    assert!(so.contains("[check] hello-exists: ok"), "stdout: {so}");
    assert!(so.contains("[manager done] status=complete delegations=1 task=greet"), "stdout: {so}");
    assert!(so.contains("promoted: hello.txt"), "stdout: {so}");

    // The file arrived in the user's project (promoted after verification).
    assert_eq!(
        fs::read_to_string(proj.join("hello.txt")).unwrap(),
        "hi there\n"
    );
    // The original README is untouched.
    assert_eq!(fs::read_to_string(proj.join("README.md")).unwrap(), "# demo\n");

    // Events recorded the whole evidence trail for the session.
    let events = read_events(&home, 1);
    let kinds = event_kinds(&events);
    for expected in [
        "workspace_created",
        "delegation",
        "coder_start",
        "tool_call",
        "tool_result",
        "check_start",
        "check_result",
        "coder_done",
        "promotion_plan",
        "promotion",
        "solve_done",
    ] {
        assert!(
            kinds.iter().any(|k| k == expected),
            "missing event kind '{expected}' in {kinds:?}"
        );
    }
    // Evidence: the check result carries exit code + timing.
    let check_result = events
        .iter()
        .find(|e| e.get("kind").and_then(|k| k.as_str()) == Some("check_result"))
        .unwrap();
    assert_eq!(check_result.get("name").and_then(|v| v.as_str()), Some("hello-exists"));
    assert_eq!(check_result.get("exit_code").and_then(|v| v.as_i64()), Some(0));
    assert!(check_result.get("duration_s").and_then(|v| v.as_f64()).is_some());
    assert_eq!(check_result.get("ok").and_then(|v| v.as_bool()), Some(true));
    // Evidence: coder_done carries the diff summary and checks.
    let coder_done = events
        .iter()
        .find(|e| e.get("kind").and_then(|k| k.as_str()) == Some("coder_done"))
        .unwrap();
    let diff = coder_done.get("diff").unwrap();
    assert_eq!(diff.get("added").and_then(|v| v.as_u64()), Some(1), "{diff:?}");
    let files = diff.get("files").unwrap().as_arr().unwrap();
    assert!(files
        .iter()
        .any(|f| f.get("path").and_then(|p| p.as_str()) == Some("hello.txt")));
    // The delegation event holds the brief and acceptance criteria verbatim.
    let delegation = events
        .iter()
        .find(|e| e.get("kind").and_then(|k| k.as_str()) == Some("delegation"))
        .unwrap();
    assert!(delegation
        .get("acceptance_criteria")
        .and_then(|v| v.as_str())
        .unwrap()
        .contains("hello.txt exists"));

    // The Manager's request carried only its role's tools; the Coder's request
    // also offered its implementation tools, and the Coder's prompt included
    // the acceptance criteria.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 4, "manager×2 + coder×2 turns");
    let manager_req = common::req_json(&reqs[0]);
    let tool_names = |req: &Json| -> Vec<String> {
        req.get("tools")
            .and_then(|t| t.as_arr())
            .map(|a| {
                a.iter()
                    .filter_map(|t| {
                        t.get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            .map(|s| s.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let mgr_tools = tool_names(&manager_req);
    assert!(mgr_tools.contains(&"delegate_coder".to_string()), "{mgr_tools:?}");
    assert!(mgr_tools.contains(&"verify_diff".to_string()), "{mgr_tools:?}");
    assert!(!mgr_tools.contains(&"write".to_string()), "manager must not be offered write: {mgr_tools:?}");
    assert!(!mgr_tools.contains(&"bash".to_string()), "{mgr_tools:?}");
    let coder_req = common::req_json(&reqs[2]);
    let coder_tools = tool_names(&coder_req);
    assert!(coder_tools.contains(&"write".to_string()), "{coder_tools:?}");
    assert!(coder_tools.contains(&"bash".to_string()), "{coder_tools:?}");
    assert!(
        !coder_tools.contains(&"delegate_coder".to_string()),
        "coder must not be offered delegate_coder: {coder_tools:?}"
    );
    let coder_body = coder_req.get("messages").unwrap().as_arr().unwrap();
    let coder_user = coder_body
        .iter()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .unwrap()
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap();
    assert!(coder_user.contains("hello.txt exists in the workspace"), "{coder_user}");
    // The workspace path handed to the Coder is the isolated task worktree.
    assert!(coder_user.contains("/workspaces/1/greet/"), "{coder_user}");

    // Session meta reflects the final status and the task workspace ref.
    let meta: Json = json::parse(&fs::read_to_string(home.join("sessions/1/meta.json")).unwrap()).unwrap();
    assert_eq!(meta.get("status").and_then(|s| s.as_str()), Some("complete"));
    assert!(!meta.get("workspaces").unwrap().as_arr().unwrap().is_empty());

    // Project has exactly the new file (clean promotion, conflict-free).
    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&proj)
        .output()
        .unwrap();
    let st = String::from_utf8_lossy(&dirty.stdout);
    assert!(st.contains("hello.txt"), "{st}");
    assert!(!st.contains("README.md"), "{st}");

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Repair cap: Manager cannot loop the Coder forever
// ---------------------------------------------------------------------------

#[test]
fn repair_cycle_cap_stops_delegation_loop() {
    let delegate = native_tool_call(
        "delegate_coder",
        json::parse(r#"{"task":"fix","brief":"Try again","acceptance_criteria":"tests pass"}"#).unwrap(),
    );
    let routes = [
        // Manager final answer once it sees the cap error.
        chat_route(&["repair cycle cap reached"], &native_text("Blocked: repair cycle cap reached. Status: blocked."), Some(1)),
        // Manager turn after the first Coder attempt: delegate again (repair #1).
        chat_route(&["Verification evidence"], &delegate.clone(), Some(1)),
        // Manager turn 2 (after repair #1): delegate a third time → cap error.
        chat_route(&["Coder report"], &delegate.clone(), Some(1)),
        // Coder answers without changing anything (two turns: one per attempt).
        chat_route(&[r#""role":"tool""#], &native_text("Nothing else to do."), Some(2)),
        chat_route(&["Work inside the task workspace"], &native_text("No changes made."), Some(2)),
        // Manager first turn.
        chat_route(&["make tests pass"], &native_tool_call("delegate_coder", json::parse(r#"{"task":"fix","brief":"Make tests pass","acceptance_criteria":"cargo test green"}"#).unwrap()), Some(1)),
    ];
    let mock = Mock::start(&routes.join(","));
    let home = fresh_home("repair-cap");
    let proj = project_dir("repair-cap", true);
    write_config(&home, &mock);
    assert!(run(&home, &proj, &["init"]).status.success());

    // limits.max_repair_cycles = 1 → 1 initial attempt + 1 repair = 2 delegations.
    let out = run(&home, &proj, &["run", "manager", "make", "tests", "pass", "--task", "fix", "--yes", "--json"]);
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let so = stdout(&out);
    // Two delegations happened, then the third attempt was refused.
    let delegations: Vec<String> = so
        .lines()
        .filter_map(|l| json::parse(l).ok())
        .filter(|e| e.get("event").and_then(|v| v.as_str()) == Some("delegation"))
        .map(|e| e.get("n").and_then(|v| v.as_u64()).unwrap_or(0).to_string())
        .collect();
    assert_eq!(delegations, vec!["1", "2"], "expected exactly two delegations (cap=1): {so}");
    assert!(so.contains("repair_cap_reached"), "stdout: {so}");
    let done = so
        .lines()
        .filter_map(|l| json::parse(l).ok())
        .find(|e| e.get("event").and_then(|v| v.as_str()) == Some("run_done"))
        .unwrap();
    assert_eq!(done.get("status").and_then(|v| v.as_str()), Some("blocked"));

    // Events confirm the cap event and the blocked status.
    let events = read_events(&home, 1);
    let kinds = event_kinds(&events);
    assert!(kinds.iter().any(|k| k == "repair_cap_reached"), "{kinds:?}");
    let cap = events
        .iter()
        .find(|e| e.get("kind").and_then(|k| k.as_str()) == Some("repair_cap_reached"))
        .unwrap();
    assert_eq!(cap.get("delegations").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(cap.get("max_repair_cycles").and_then(|v| v.as_u64()), Some(1));

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Coder confinement: cannot write outside the workspace, cannot spawn, cannot
// use write_plan; attempts are denied by the policy gate in the event log.
// ---------------------------------------------------------------------------

#[test]
fn coder_cannot_escape_workspace_or_spawn() {
    let escape = native_tool_call("write", json::parse(r#"{"path":"../escape.txt","content":"bad"}"#).unwrap());
    let spawn = native_tool_call("delegate_coder", json::parse(r#"{"brief":"do it"}"#).unwrap());
    let plan = native_tool_call("write_plan", json::parse(r#"{"path":"Plans/x.md","content":"nope"}"#).unwrap());
    let absolute = native_tool_call("write", json::parse(r#"{"path":"/tmp/harness-escape-absolute.txt","content":"bad"}"#).unwrap());
    let routes = [
        // After all denials the Coder finishes.
        chat_route(&["DENIED"], &native_text("I cannot write outside the task workspace."), Some(1)),
        // Turn 4: absolute path write (denied).
        chat_route(&["attempt4"], &absolute.clone(), Some(1)),
        // Turn 3: write_plan (denied).
        chat_route(&["attempt3"], &plan.clone(), Some(1)),
        // Turn 2: delegate_coder (denied).
        chat_route(&["attempt2"], &spawn.clone(), Some(1)),
        // Turn 1: escape write (denied).
        chat_route(&["attempt1"], &escape.clone(), Some(1)),
        // Initial Coder turn: ask for attempt1.
        chat_route(&["escape tests"], &escape.clone(), Some(1)),
    ];
    let mock = Mock::start(&routes.join(","));
    let home = fresh_home("coder-confine");
    let proj = project_dir("coder-confine", true);
    write_config(&home, &mock);
    assert!(run(&home, &proj, &["init"]).status.success());

    // Drive the Coder directly with a prompt mentioning the attempts.
    let out = run(
        &home,
        &proj,
        &["run", "coder", "escape tests", "--task", "esc", "--yes", "--json"],
    );
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let events = read_events(&home, 1);
    // The escape write was denied.
    let denied_writes: Vec<&Json> = events
        .iter()
        .filter(|e| {
            e.get("kind").and_then(|k| k.as_str()) == Some("tool_result")
                && e.get("denied").and_then(|v| v.as_bool()) == Some(true)
        })
        .collect();
    assert!(!denied_writes.is_empty(), "expected denied tool results in {events:?}");
    // Nothing escaped: neither parent dir nor absolute path exists.
    assert!(!proj.join("escape.txt").exists());
    assert!(!proj.parent().unwrap().join("escape.txt").exists());
    assert!(!Path::new("/tmp/harness-escape-absolute.txt").exists());
    // The workspace itself is untouched (no changes → nothing promoted).
    let done = stdout(&out)
        .lines()
        .filter_map(|l| json::parse(l).ok())
        .find(|e| e.get("event").and_then(|v| v.as_str()) == Some("run_done"))
        .unwrap();
    assert_eq!(done.get("applied").unwrap().as_arr().unwrap().len(), 0);

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Planner: writes only under Plans/, never touches project code.
// ---------------------------------------------------------------------------

#[test]
fn planner_writes_plan_under_plans_only() {
    let plan_ok = native_tool_call(
        "write_plan",
        json::parse(r##"{"path":"Plans/greeting-plan.md","content":"# Plan\n1. Add hello.txt\n"}"##).unwrap(),
    );
    let code_edit = native_tool_call("write", json::parse(r#"{"path":"src/main.rs","content":"hack"}"#).unwrap());
    let bash = native_tool_call("bash", json::parse(r#"{"command":"touch touched.txt"}"#).unwrap());
    let routes = [
        // After both denials the planner finishes.
        chat_route(&["cannot use tool 'bash'"], &native_text("Done. Plan written."), Some(1)),
        // After the code edit was denied: try bash.
        chat_route(&["cannot use tool 'write'"], &bash.clone(), Some(1)),
        // After the plan write: try to edit code (denied).
        chat_route(&["Plans/greeting-plan.md"], &code_edit.clone(), Some(1)),
        // Initial planner turn: write the plan.
        chat_route(&["Plan a greeting feature"], &plan_ok.clone(), Some(1)),
    ];
    let mock = Mock::start(&routes.join(","));
    let home = fresh_home("planner");
    let proj = project_dir("planner", true);
    write_config(&home, &mock);
    assert!(run(&home, &proj, &["init"]).status.success());

    let out = run(
        &home,
        &proj,
        &["run", "planner", "Plan", "a", "greeting", "feature", "--yes"],
    );
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let so = stdout(&out);
    assert!(so.contains("plan files written: Plans/greeting-plan.md"), "stdout: {so}");
    // The plan exists in the user's project.
    assert!(proj.join("Plans/greeting-plan.md").exists());
    assert!(fs::read_to_string(proj.join("Plans/greeting-plan.md"))
        .unwrap()
        .contains("# Plan"));
    // No code was edited, no shell command ran.
    assert!(!proj.join("src/main.rs").exists());
    assert!(!proj.join("touched.txt").exists());
    // Events show both denials.
    let events = read_events(&home, 1);
    let denied = events
        .iter()
        .filter(|e| {
            e.get("kind").and_then(|k| k.as_str()) == Some("tool_result")
                && e.get("denied").and_then(|v| v.as_bool()) == Some(true)
        })
        .count();
    assert!(denied >= 2, "expected code-edit and bash denials, got {denied}: {events:?}");
    // Planner request only offered read/grep/glob/write_plan.
    let reqs = mock.requests();
    let body = common::req_json(&reqs[0]);
    let tools: Vec<String> = body
        .get("tools")
        .and_then(|t| t.as_arr())
        .map(|a| {
            a.iter()
                .filter_map(|t| {
                    t.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(tools, vec!["read", "grep", "glob", "write_plan"], "{tools:?}");

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Status inference + evidence shape (unit-level via library)
// ---------------------------------------------------------------------------

#[test]
fn status_inference_and_evidence_rules() {
    use harness::orchestrator::{infer_status, Evidence};
    assert_eq!(infer_status("The task is complete and verified."), "complete");
    assert_eq!(infer_status("Status: blocked — missing credentials"), "blocked");
    assert_eq!(infer_status("Verification unverified: no checks configured"), "partial");
    assert_eq!(infer_status("Awaiting input from the user"), "awaiting-input");
    // Empty check list is NOT a pass.
    let ev = Evidence {
        text: String::new(),
        diff: None,
        checks: Vec::new(),
    };
    assert!(!ev.all_checks_passed());
}

// ---------------------------------------------------------------------------
// Bug-sweep regressions: orchestrator wires config [permissions] into the
// runtime policy, and expands ${VAR} in harness.toml / servers.json.
// ---------------------------------------------------------------------------

#[test]
fn orchestrator_wires_permissions_and_env_expansion() {
    use harness::config::Config;
    use harness::json::Json as J;
    use harness::orchestrator::{Orchestrator, RunOptions};
    use harness::paths::{ensure_dir_private, HarnessPaths};
    use harness::redact::Redactor;
    use harness::session::SessionStore;
    use harness::toml::EnvLookup;
    use harness::types::{PermissionMode, Role};

    let home = fresh_home("orch-wiring");
    let proj = project_dir("orch-wiring", true);
    let mock = Mock::start(&[
        // Never called: we only construct the orchestrator and inspect it.
        chat_route(&["unused"], &native_text("ok"), Some(1)),
    ]
    .join(","));
    write_config(&home, &mock);
    // Override the config with permissions flags + destructive_git_policy=ask.
    fs::write(
        home.join("config.toml"),
        format!(
            r#"[general]
protocol = "native"
default_mode = "non-destructive"

[permissions]
allow_workspace_writes = false
allow_configured_checks = false
allow_readonly_shell = false
auto_promote = true
destructive_git_policy = "ask"

[agents.coder]
base_url = "{url}"
protocol = "native"
model = "test:model"
"#,
            url = mock.base_url
        ),
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());

    // harness.toml with ${VAR} expansion from HARNESS_HOME/.env.
    fs::write(
        proj.join("harness.toml"),
        "[[checks]]\nname = \"expanded\"\ncommand = [\"sh\", \"-c\", \"echo ${CHECK_GREETING}\"]\ntimeout_seconds = 20\n",
    )
    .unwrap();
    fs::write(home.join(".env"), "CHECK_GREETING=hello-from-env\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    let paths = HarnessPaths::at(home.clone());
    ensure_dir_private(&paths.sessions_dir()).unwrap();
    let redactor = Redactor::new();
    let store = SessionStore::new(paths.clone(), redactor.clone());
    let meta = store.create(&proj, PermissionMode::NonDestructive).unwrap();
    let env_file = harness::envfile::load_env_file(
        &paths.env_file(),
        harness::envfile::PermPolicy::Strict,
    )
    .unwrap();
    let env = EnvLookup::from_pairs(&env_file.entries);
    let cfg = Config::load(&paths.config_file(), &env).unwrap();
    assert_eq!(cfg.permissions.destructive_git_policy, "ask");
    assert!(!cfg.permissions.allow_workspace_writes);

    let mut orch = Orchestrator::new(
        paths.clone(),
        &env,
        cfg,
        store,
        meta.id,
        fs::canonicalize(&proj).unwrap(),
        PermissionMode::NonDestructive,
        redactor,
        RunOptions {
            auto_yes: true,
            task: "wiring".into(),
            ..RunOptions::default()
        },
    )
    .unwrap();
    orch.load_approvals().unwrap();

    // 1. destructive_git_policy = "ask" reached the runtime policy.
    assert_eq!(orch.policy.destructive_git_policy, "ask");
    let d = orch.policy.check_shell("git reset --hard");
    assert!(
        matches!(d, harness::policy::Decision::Ask { can_always: false, .. }),
        "expected per-call ask, got {d:?}"
    );

    // 2. The three non-destructive flags reached the runtime policy.
    assert!(!orch.policy.allow_workspace_writes);
    assert!(!orch.policy.allow_configured_checks);
    assert!(!orch.policy.allow_readonly_shell);
    assert!(orch
        .policy
        .check_shell("ls -la")
        .needs_ask());
    let w = harness::policy::ToolCallRequest::builtin(
        harness::types::Tool::Write,
        J::obj(vec![
            ("path", J::str("a.txt")),
            ("content", J::str("x")),
        ]),
    );
    orch.policy.ctx.role = Role::Coder;
    orch.policy.ctx.workspace_root = Some(fs::canonicalize(&proj).unwrap());
    assert!(orch.policy.check(&w).needs_ask());

    // 3. harness.toml ${CHECK_GREETING} expanded from .env.
    let check = orch
        .exec
        .checks
        .iter()
        .find(|c| c.name == "expanded")
        .expect("project check loaded");
    assert_eq!(
        check.command,
        vec!["sh", "-c", "echo hello-from-env"],
        "env var in harness.toml must be expanded"
    );

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}
