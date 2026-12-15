//! End-to-end CLI tests against the compiled binary, using an isolated
//! `HARNESS_HOME`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_harness"))
}

fn fresh_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-cli-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn project_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-cli-proj-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .current_dir(cwd)
        .env("HARNESS_HOME", home)
        .env_remove("HARNESS_LOG")
        .output()
        .expect("run harness")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

#[test]
fn version_flag() {
    let home = fresh_home("version");
    let proj = project_dir("version");
    let out = run(&home, &proj, &["version"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("harness 0.1.0"));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn init_creates_private_layout_and_is_idempotent() {
    let home = fresh_home("init");
    let proj = project_dir("init");
    let out = run(&home, &proj, &["init"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("initialised"));
    for rel in [
        "config.toml",
        ".env",
        "profiles/PLANNER.md",
        "profiles/MANAGER.md",
        "profiles/CODER.md",
        "profiles/AGENTS.md",
        "Skills",
        "mcp",
        "sessions",
        "workspaces",
        "locks",
    ] {
        assert!(home.join(rel).exists(), "{rel} missing");
    }
    // modes: .env must be 0600
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(home.join(".env")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // second init creates nothing
    let out2 = run(&home, &proj, &["init"]);
    assert!(out2.status.success());
    assert!(stdout(&out2).contains("already initialised"));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn config_check_defaults_ok() {
    let home = fresh_home("cfg");
    let proj = project_dir("cfg");
    assert!(run(&home, &proj, &["init"]).status.success());
    let out = run(&home, &proj, &["config", "check"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("config OK"), "{s}");
    assert!(s.contains("default_mode: ask"));
    assert!(s.contains("limits.max_repair_cycles: 3"));
    assert!(s.contains("enabled=false"), "{s}");
}

#[test]
fn config_check_redacts_api_key_and_env_refs() {
    let home = fresh_home("secrets");
    let proj = project_dir("secrets");
    assert!(run(&home, &proj, &["init"]).status.success());
    fs::write(home.join(".env"), "HARNESS_API_KEY=sk-very-secret-abcdef123\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(
        home.join("config.toml"),
        r#"
[agents.coder]
base_url = "https://example.invalid"
model = "m1"
api_key = "${HARNESS_API_KEY}"
"#,
    )
    .unwrap();
    let out = run(&home, &proj, &["config", "check"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(!combined.contains("sk-very-secret-abcdef123"), "secret leaked: {combined}");
    assert!(combined.contains("set (redacted)"), "{combined}");
    assert!(combined.contains("enabled=true"), "{combined}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn insecure_env_file_is_refused() {
    let home = fresh_home("perm");
    let proj = project_dir("perm");
    assert!(run(&home, &proj, &["init"]).status.success());
    fs::write(home.join(".env"), "HARNESS_API_KEY=secret-value-12345\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let out = run(&home, &proj, &["config", "check"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("insecure permissions"), "{}", stderr(&out));
    assert!(stderr(&out).contains("chmod 600"));
    // fix and it works
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let out = run(&home, &proj, &["config", "check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn sessions_are_numbered_listed_and_shown() {
    let home = fresh_home("sess");
    let proj = project_dir("sess");
    assert!(run(&home, &proj, &["init"]).status.success());

    let out = run(&home, &proj, &["session", "new"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("session 1 created"));
    let out = run(&home, &proj, &["session", "new"]);
    assert!(stdout(&out).contains("session 2 created"));

    let out = run(&home, &proj, &["session", "list"]);
    let s = stdout(&out);
    assert!(s.contains(" 1 ") && s.contains(" 2 "), "{s}");
    assert!(s.contains(&fs::canonicalize(&proj).unwrap().display().to_string()));

    let out = run(&home, &proj, &["session", "show", "1"]);
    let s = stdout(&out);
    assert!(s.contains("session 1"), "{s}");
    assert!(s.contains("events: 1"), "{s}");
    assert!(s.contains("session_created"), "{s}");

    let out = run(&home, &proj, &["session", "show", "99"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("session 99 does not exist"));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn session_resume_requires_same_project_root() {
    let home = fresh_home("resume");
    let proj = project_dir("resume");
    let other = project_dir("resume-other");
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());

    // Same directory: resumes; mode override is session-local.
    let out = run(&home, &proj, &["--session", "1", "--mode", "non-destructive"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("session 1"));
    assert!(s.contains("mode: non-destructive"));
    // log line on stderr
    assert!(stderr(&out).contains("\"event\":\"cli.start\""), "{}", stderr(&out));

    let meta = fs::read_to_string(home.join("sessions/1/meta.json")).unwrap();
    assert!(meta.contains("\"mode\": \"non-destructive\""), "{meta}");
    assert!(meta.contains("\"status\": \"active\""), "{meta}");

    // Different directory: refused with both paths shown, no silent redirect.
    let out = run(&home, &other, &["--session", "1"]);
    assert!(!out.status.success());
    let e = stderr(&out);
    assert!(e.contains("different project root"), "{e}");
    assert!(e.contains(&fs::canonicalize(&proj).unwrap().display().to_string()), "{e}");
    assert!(e.contains(&fs::canonicalize(&other).unwrap().display().to_string()), "{e}");

    // No new session was created by the refused resume.
    let out = run(&home, &proj, &["session", "list"]);
    assert!(!stdout(&out).contains(" 2 "), "{}", stdout(&out));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn session_events_never_contain_secrets() {
    let home = fresh_home("events");
    let proj = project_dir("events");
    assert!(run(&home, &proj, &["init"]).status.success());
    fs::write(home.join(".env"), "HARNESS_API_KEY=sk-event-secret-99999\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(
        home.join("config.toml"),
        "[agents.coder]\nbase_url = \"https://x.invalid\"\nmodel = \"m\"\napi_key = \"${HARNESS_API_KEY}\"\n",
    )
    .unwrap();
    assert!(run(&home, &proj, &["session", "new"]).status.success());
    let events = fs::read_to_string(home.join("sessions/1/events.jsonl")).unwrap();
    assert!(!events.contains("sk-event-secret-99999"), "{events}");
    // the scratch file contents in state dir don't hold the secret either
    let meta = fs::read_to_string(home.join("sessions/1/meta.json")).unwrap();
    assert!(!meta.contains("sk-event-secret-99999"));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn unknown_command_and_option_fail_cleanly() {
    let home = fresh_home("bad");
    let proj = project_dir("bad");
    let out = run(&home, &proj, &["frobnicate"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("unknown command"));
    let out = run(&home, &proj, &["--bogus"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("unknown option"));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}
