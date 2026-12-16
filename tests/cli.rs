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
    assert!(stdout(&out).contains("harness 0.1.1"));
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

// ---------------------------------------------------------------------------
// Phase 2: `harness chat` against the fixture mock server
// ---------------------------------------------------------------------------

mod common;

#[test]
fn chat_native_stream_via_cli() {
    let mock = common::Mock::start(&common::route(
        "/api/chat",
        "native_stream_chat.txt",
        "application/x-ndjson",
    ));
    let home = fresh_home("chat-native");
    let proj = project_dir("chat-native");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.coder]\nbase_url = \"{}\"\nprotocol = \"native\"\nmodel = \"mistral:7b\"\ntemperature = 0.2\ncontext_limit = 32768\nmax_output_tokens = 64\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "coder", "say", "pong"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("[coder]"), "stdout: {so}");
    assert!(so.contains("Pong! (This is a reference"), "stdout: {so}");
    assert!(so.contains("finish: length"), "stdout: {so}");
    assert!(so.contains("tokens: 13 in / 8 out"), "stdout: {so}");
    // Truncation warning goes to stderr.
    assert!(stderr(&out).contains("truncated"), "stderr: {}", stderr(&out));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let body = common::req_json(&reqs[0]);
    assert_eq!(body.get("stream").unwrap().as_bool(), Some(true));
    assert_eq!(body.get("model").unwrap().as_str(), Some("mistral:7b"));
    let opts = body.get("options").unwrap();
    assert_eq!(opts.get("num_ctx").unwrap().as_i64(), Some(32768));
    assert_eq!(opts.get("temperature").unwrap().as_f64(), Some(0.2));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_openai_json_output_via_cli() {
    let mock = common::Mock::start(&common::route(
        "/v1/chat/completions",
        "openai_stream_chat.txt",
        "text/event-stream",
    ));
    let home = fresh_home("chat-openai");
    let proj = project_dir("chat-openai");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.manager]\nbase_url = \"{}\"\nprotocol = \"openai\"\nmodel = \"mistral:7b\"\nmax_output_tokens = 64\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "manager", "say", "pong", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let parsed = harness::json::parse(stdout(&out).trim()).expect("chat --json prints valid JSON");
    assert_eq!(parsed.get("role").unwrap().as_str(), Some("manager"));
    assert_eq!(parsed.get("model").unwrap().as_str(), Some("mistral:7b"));
    assert_eq!(parsed.get("content").unwrap().as_str(), Some(" Pong! (This is a reference"));
    assert_eq!(parsed.get("finish_reason").unwrap().as_str(), Some("length"));
    assert_eq!(parsed.get("truncated").unwrap().as_bool(), Some(true));
    assert_eq!(parsed.get("prompt_tokens").unwrap().as_u64(), Some(13));
    assert_eq!(parsed.get("completion_tokens").unwrap().as_u64(), Some(8));
    let reqs = mock.requests();
    let body = common::req_json(&reqs[0]);
    assert_eq!(body.get("stream").unwrap().as_bool(), Some(true));
    assert_eq!(body.get("max_tokens").unwrap().as_i64(), Some(64));
    // Streaming on the OpenAI surface asks for the usage chunk so token
    // counts are populated (verified against the live endpoint).
    assert_eq!(
        body.get("stream_options").unwrap().get("include_usage").unwrap().as_bool(),
        Some(true)
    );
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_nostream_via_cli() {
    let mock = common::Mock::start(&common::route(
        "/api/chat",
        "native_nostream_reply.json",
        "application/json",
    ));
    let home = fresh_home("chat-nostream");
    let proj = project_dir("chat-nostream");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.coder]\nbase_url = \"{}\"\nmodel = \"mistral:7b\"\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "coder", "say", "pong", "--no-stream"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("[coder]  Pong! (This is a reference"), "stdout: {so}");
    let reqs = mock.requests();
    let body = common::req_json(&reqs[0]);
    assert_eq!(body.get("stream").unwrap().as_bool(), Some(false));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_404_model_not_found_is_fatal_with_no_retries() {
    let mock = common::Mock::start(
        r#"{"method":"POST","path":"/api/chat","status":404,"fixture":"err_native_not_found.json"}"#,
    );
    let home = fresh_home("chat-404");
    let proj = project_dir("chat-404");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.planner]\nbase_url = \"{}\"\nmodel = \"definitely-not-a-model:1b\"\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "planner", "hi"]);
    assert!(!out.status.success());
    let se = stderr(&out);
    assert!(se.contains("model not found"), "stderr: {se}");
    // Fully qualified 404 message is passed through.
    assert!(se.contains("definitely-not-a-model:1b"), "stderr: {se}");
    // Fail fast: exactly one request despite the default retries.
    assert_eq!(mock.requests().len(), 1);
    let se_proj = project_dir("chat-404b");
    let out = run(&home, &se_proj, &["chat", "planner", "hi"]);
    assert!(!out.status.success());
    assert_eq!(mock.requests().len(), 2);
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
    fs::remove_dir_all(&se_proj).ok();
}

#[test]
fn chat_retries_transient_errors_then_succeeds() {
    let mock = common::Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"status\":503,\"body\":\"{{\\\"error\\\":\\\"busy\\\"}}\",\"times\":2}},{}",
        common::route("/api/chat", "native_nostream_reply.json", "application/json")
    ));
    let home = fresh_home("chat-retry");
    let proj = project_dir("chat-retry");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.coder]\nbase_url = \"{}\"\nmodel = \"mistral:7b\"\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "coder", "say", "pong", "--no-stream"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("Pong! (This is a reference"));
    let se = stderr(&out);
    assert!(se.contains("retry 1/"), "stderr: {se}");
    assert!(se.contains("retry 2/"), "stderr: {se}");
    assert_eq!(mock.requests().len(), 3);
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_thinking_is_not_displayed() {
    let mock = common::Mock::start(&common::route(
        "/api/chat",
        "native_stream_think.txt",
        "application/x-ndjson",
    ));
    let home = fresh_home("chat-think");
    let proj = project_dir("chat-think");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.planner]\nbase_url = \"{}\"\nmodel = \"qwen3:30b\"\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "planner", "hi"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    // A length signal is shown, no reasoning text.
    assert!(combined.contains("private reasoning omitted (333 chars)"), "output: {combined}");
    assert!(!combined.contains("Okay"), "reasoning text leaked: {combined}");
    assert!(!combined.contains("asking"), "reasoning text leaked: {combined}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_requires_configured_agent_and_message() {
    let home = fresh_home("chat-unconfigured");
    let proj = project_dir("chat-unconfigured");
    fs::create_dir_all(&home).unwrap();
    // No config.toml → no agents enabled.
    let out = run(&home, &proj, &["chat", "coder", "hello"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("not configured"), "stderr: {}", stderr(&out));
    // Unknown role.
    let out = run(&home, &proj, &["chat", "wizard", "hello"]);
    assert!(!out.status.success());
    // Missing message.
    let out = run(&home, &proj, &["chat", "coder"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("message"), "stderr: {}", stderr(&out));
    // Unknown flag.
    let out = run(&home, &proj, &["chat", "coder", "x", "--bogus"]);
    assert!(!out.status.success());
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_system_prompt_and_api_key_redaction() {
    let mock = common::Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"body_contains\":[\"SECRET_SYSTEM_MARKER\"],\"content_type\":\"application/x-ndjson\",\"fixture\":{}}}",
        common::fixture("native_stream_chat.txt")
    ));
    let home = fresh_home("chat-sys");
    let proj = project_dir("chat-sys");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".env"), "HARNESS_API_KEY=sk-cli-secret-999\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.coder]\nbase_url = \"{}\"\nmodel = \"mistral:7b\"\napi_key = \"${{HARNESS_API_KEY}}\"\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(
        &home,
        &proj,
        &["chat", "coder", "go", "--system", "SECRET_SYSTEM_MARKER rules"],
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    // The API key is not echoed in either stream.
    let combined = format!("{}{}", stdout(&out), stderr(&out));
    assert!(!combined.contains("sk-cli-secret-999"), "secret leaked: {combined}");
    // The key was sent as a Bearer header and the system message is in the body.
    let reqs = mock.requests();
    let headers = reqs[0].get("headers").unwrap();
    assert_eq!(
        headers.get("authorization").unwrap().as_str(),
        Some("Bearer sk-cli-secret-999")
    );
    let body = common::req_json(&reqs[0]);
    let msgs = body.get("messages").unwrap().as_arr().unwrap();
    assert_eq!(msgs[0].get("role").unwrap().as_str(), Some("system"));
    assert!(msgs[0].get("content").unwrap().as_str().unwrap().contains("SECRET_SYSTEM_MARKER"));
    assert_eq!(msgs[1].get("role").unwrap().as_str(), Some("user"));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn chat_demo_tool_sends_tools_and_prints_tool_call() {
    let mock = common::Mock::start(&common::route(
        "/api/chat",
        "native_stream_toolcall.txt",
        "application/x-ndjson",
    ));
    let home = fresh_home("chat-tool");
    let proj = project_dir("chat-tool");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.coder]\nbase_url = \"{}\"\nmodel = \"mistral:7b\"\n",
            mock.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "coder", "weather in melbourne?", "--demo-tool", "--json"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let parsed = harness::json::parse(stdout(&out).trim()).expect("json output");
    let calls = parsed.get("tool_calls").unwrap().as_arr().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].get("name").unwrap().as_str(), Some("get_weather"));
    assert_eq!(
        calls[0].get("arguments").unwrap().get("city").unwrap().as_str(),
        Some("Melbourne, Australia")
    );
    // The request carried the tool definition.
    let body = common::req_json(&mock.requests()[0]);
    let tools = body.get("tools").unwrap().as_arr().unwrap();
    assert_eq!(
        tools[0].get("function").unwrap().get("name").unwrap().as_str(),
        Some("get_weather")
    );
    // Non-JSON mode prints a readable tool-call line to stderr.
    let mock2 = common::Mock::start(&common::route(
        "/api/chat",
        "native_stream_toolcall.txt",
        "application/x-ndjson",
    ));
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.coder]\nbase_url = \"{}\"\nmodel = \"mistral:7b\"\n",
            mock2.base_url
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["chat", "coder", "weather?", "--demo-tool"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    // Streamed tool call is shown inline; the end-of-call summary goes to stderr.
    let so = stdout(&out);
    assert!(so.contains("[tool call] get_weather"), "stdout: {so}");
    assert!(so.contains("Melbourne, Australia"), "stdout: {so}");
    assert!(stderr(&out).contains("tool call requested: get_weather"), "stderr: {}", stderr(&out));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Phase 3: sessions resume context, task workspaces, promotion, clean, locks
// ---------------------------------------------------------------------------

fn run_stdin(home: &Path, cwd: &Path, args: &[&str], input: &str) -> Output {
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

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {} {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_project(tag: &str) -> PathBuf {
    let dir = project_dir(tag);
    git(&dir, &["init", "-q", "."]);
    git(&dir, &["config", "user.email", "t@example.test"]);
    git(&dir, &["config", "user.name", "test"]);
    fs::write(dir.join("a.txt"), "a1\n").unwrap();
    fs::write(dir.join("b.txt"), "b1\n").unwrap();
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/s.txt"), "s1\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "init"]);
    dir
}

#[test]
fn session_resume_cross_directory_requires_explicit_yes() {
    let home = fresh_home("p3-crossdir");
    let proj = project_dir("p3-crossdir");
    let other = project_dir("p3-crossdir-other");
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());

    // No confirmation (stdin closed): refused, nothing redirected.
    let out = run(&home, &other, &["--session", "1"]);
    assert!(!out.status.success());
    let e = stderr(&out);
    assert!(e.contains("different project root"), "{e}");
    let so = stdout(&out);
    assert!(so.contains("recorded:"), "{so}");
    assert!(so.contains("current:"), "{so}");

    // Explicit `y`: opens, keeps the recorded project root, records last_cwd.
    let out = run_stdin(&home, &other, &["--session", "1"], "y\n");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("project_root:"), "{so}");
    assert!(so.contains(&fs::canonicalize(&proj).unwrap().display().to_string()), "{so}");
    assert!(so.contains("last activity:"), "{so}");
    let meta = fs::read_to_string(home.join("sessions/1/meta.json")).unwrap();
    let meta: harness::json::Json = harness::json::parse(&meta).unwrap();
    assert_eq!(
        meta.get("project_root").unwrap().as_str(),
        Some(fs::canonicalize(&proj).unwrap().display().to_string().as_str())
    );
    assert_eq!(
        meta.get("last_cwd").unwrap().as_str(),
        Some(fs::canonicalize(&other).unwrap().display().to_string().as_str())
    );
    let events = fs::read_to_string(home.join("sessions/1/events.jsonl")).unwrap();
    assert!(events.contains("session_opened_from_other_dir"), "{events}");
    assert!(events.contains("session_resumed"), "{events}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
    fs::remove_dir_all(&other).ok();
}

#[test]
fn workspace_create_on_dirty_git_project_keeps_original_untouched() {
    let home = fresh_home("p3-gitws");
    let proj = git_project("p3-gitws");
    // Dirty state: modified tracked file, deleted tracked file, untracked file.
    fs::write(proj.join("a.txt"), "a2-user-edit\n").unwrap();
    fs::remove_file(proj.join("b.txt")).unwrap();
    fs::write(proj.join("sub/u.txt"), "u1\n").unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());

    let out = run(&home, &proj, &["workspace", "create", "--session", "1", "--task", "t1"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("kind: git-worktree"), "{so}");
    assert!(so.contains("original project was not modified"), "{so}");

    let ws = home.join("workspaces/1/t1/repo");
    // Overlay: dirty tracked modification, deletion, untracked file are all present.
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "a2-user-edit\n");
    assert!(!ws.join("b.txt").exists());
    assert_eq!(fs::read_to_string(ws.join("sub/u.txt")).unwrap(), "u1\n");
    assert_eq!(fs::read_to_string(ws.join("sub/s.txt")).unwrap(), "s1\n");
    // The original project is untouched by workspace creation.
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "a2-user-edit\n");
    assert!(!proj.join("b.txt").exists());
    // A fresh workspace has no task changes (dirty state is the baseline).
    let out = run(&home, &proj, &["workspace", "changes", "--session", "1", "--task", "t1"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("no changes yet"), "{}", stdout(&out));

    // Task edits inside the workspace: modify, add, delete.
    fs::write(ws.join("a.txt"), "a-task\n").unwrap();
    fs::write(ws.join("new.txt"), "brand new\n").unwrap();
    fs::remove_file(ws.join("sub/s.txt")).unwrap();
    fs::write(ws.join("untracked.md"), "task note\n").unwrap();
    let out = run(&home, &proj, &["workspace", "changes", "--session", "1", "--task", "t1"]);
    let so = stdout(&out);
    assert!(so.contains("modified a.txt"), "{so}");
    assert!(so.contains("added    new.txt"), "{so}");
    assert!(so.contains("deleted  sub/s.txt"), "{so}");
    assert!(so.contains("untracked.md"), "{so}");
    // The pre-existing user edit b.txt deletion is NOT reported as a task change.
    assert!(!so.contains("b.txt"), "{so}");
    // Workspace is tracked in the session metadata and list.
    let meta = fs::read_to_string(home.join("sessions/1/meta.json")).unwrap();
    assert!(meta.contains("workspaces/1/t1"), "{meta}");
    let out = run(&home, &proj, &["workspace", "list"]);
    assert!(stdout(&out).contains("t1"), "{}", stdout(&out));

    let out = run(&home, &proj, &["workspace", "show", "--session", "1", "--task", "t1"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("git-worktree"), "{so}");
    assert!(so.contains("baseline:"), "{so}");
    assert!(so.contains("changes vs baseline: 4"), "{so}");

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn workspace_promote_applies_selected_changes_with_backup() {
    let home = fresh_home("p3-promote");
    let proj = git_project("p3-promote");
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());
    assert!(
        run(&home, &proj, &["workspace", "create", "--session", "1", "--task", "t1"])
            .status
            .success()
    );
    let ws = home.join("workspaces/1/t1/repo");
    fs::write(ws.join("a.txt"), "a-task\n").unwrap();
    fs::write(ws.join("new.txt"), "added\n").unwrap();
    fs::remove_file(ws.join("b.txt")).unwrap();

    // Interactive prompt: answer y to a.txt, n to new.txt, n to the deletion.
    let out = run_stdin(
        &home,
        &proj,
        &["workspace", "promote", "--session", "1", "--task", "t1"],
        "y\nn\nn\n",
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("promoted 1 file(s)"), "{so}");
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "a-task\n");
    assert!(!proj.join("new.txt").exists());
    assert!(proj.join("b.txt").exists());
    // Backup of the overwritten original exists.
    assert_eq!(
        fs::read_to_string(home.join("workspaces/1/t1/backup/1/a.txt")).unwrap(),
        "a1\n"
    );

    // Promote the rest with --all; deletion is applied too.
    let out = run(&home, &proj, &["workspace", "promote", "--session", "1", "--task", "t1", "--all"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(fs::read_to_string(proj.join("new.txt")).unwrap(), "added\n");
    assert!(!proj.join("b.txt").exists());

    // Idempotent: the baseline advanced with the promotion, so a second --all
    // sees no remaining task changes and promotes nothing.
    let out = run(&home, &proj, &["workspace", "promote", "--session", "1", "--task", "t1", "--all"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("no task changes to promote"), "{}", stdout(&out));
    // A later task edit to the same file diffs against the promoted baseline
    // (no spurious conflict).
    let out = run(&home, &proj, &["workspace", "changes", "--session", "1", "--task", "t1"]);
    assert!(stdout(&out).contains("no changes yet"), "{}", stdout(&out));

    // --file selects one file; unsafe paths are refused.
    fs::write(ws.join("a.txt"), "a-task-2\n").unwrap();
    let out = run(
        &home,
        &proj,
        &["workspace", "promote", "--session", "1", "--task", "t1", "--file", "a.txt", "--yes"],
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "a-task-2\n");
    let out = run(
        &home,
        &proj,
        &["workspace", "promote", "--session", "1", "--task", "t1", "--file", "../evil", "--yes"],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("unsafe path"), "{}", stderr(&out));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn workspace_promote_never_clobbers_conflicting_user_changes() {
    let home = fresh_home("p3-conflict");
    let proj = git_project("p3-conflict");
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());
    assert!(
        run(&home, &proj, &["workspace", "create", "--session", "1", "--task", "t1"])
            .status
            .success()
    );
    let ws = home.join("workspaces/1/t1/repo");
    fs::write(ws.join("a.txt"), "task-a\n").unwrap();
    fs::write(ws.join("c.txt"), "task-c\n").unwrap();
    // User edits a.txt in the project after the baseline was taken.
    fs::write(proj.join("a.txt"), "user-later\n").unwrap();

    let out = run(&home, &proj, &["workspace", "promote", "--session", "1", "--task", "t1", "--all"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let so = stdout(&out);
    assert!(so.contains("CONFLICT"), "{so}");
    assert!(so.contains("promoted 1 file(s)"), "{so}");
    // Conflict is never overwritten.
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "user-later\n");
    // Non-conflicting file was applied.
    assert_eq!(fs::read_to_string(proj.join("c.txt")).unwrap(), "task-c\n");
    // --file on a conflicted path also refuses to clobber.
    let out = run(
        &home,
        &proj,
        &["workspace", "promote", "--session", "1", "--task", "t1", "--file", "a.txt", "--yes"],
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "user-later\n");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn workspace_non_git_copy_cap_refusal_and_in_place_opt_in() {
    let home = fresh_home("p3-plain");
    let proj = project_dir("p3-plain");
    fs::create_dir_all(proj.join("sub")).unwrap();
    fs::write(proj.join("a.txt"), "plain1\n").unwrap();
    fs::write(proj.join("sub/b.txt"), "plain2\n").unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());

    // Normal non-Git copy works.
    let out = run(&home, &proj, &["workspace", "create", "--session", "1", "--task", "copy1"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("kind: non-git-copy"), "{}", stdout(&out));
    let ws = home.join("workspaces/1/copy1/repo");
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "plain1\n");
    fs::write(ws.join("a.txt"), "task-edit\n").unwrap();
    fs::write(ws.join("added.txt"), "new\n").unwrap();
    fs::remove_file(ws.join("sub/b.txt")).unwrap();
    let out = run(&home, &proj, &["workspace", "changes", "--session", "1", "--task", "copy1"]);
    let so = stdout(&out);
    assert!(so.contains("modified a.txt"), "{so}");
    assert!(so.contains("added    added.txt"), "{so}");
    assert!(so.contains("deleted  sub/b.txt"), "{so}");
    // Original untouched by task edits inside the copy.
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "plain1\n");

    // Lower the cap in config: creation is refused, nothing is copied, and the
    // error offers an explicit in-place opt-in or abort.
    let cfg_path = home.join("config.toml");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    let cfg = cfg.replace(
        "non_git_max_bytes = 2147483648",
        "non_git_max_bytes = 1",
    );
    assert!(cfg.contains("non_git_max_bytes = 1"), "{cfg}");
    fs::write(&cfg_path, cfg).unwrap();
    let out = run(&home, &proj, &["workspace", "create", "--session", "1", "--task", "toobig"]);
    assert!(!out.status.success());
    let e = stderr(&out);
    assert!(e.contains("exceeds the limit"), "{e}");
    assert!(e.contains("--in-place"), "{e}");
    assert!(!home.join("workspaces/1/toobig").exists(), "refused creation must not leave a task dir");

    // Explicit in-place opt-in: record created, promotion is a no-op, and
    // in-place is refused on Git projects.
    let out = run(
        &home,
        &proj,
        &["workspace", "create", "--session", "1", "--task", "inplace", "--in-place"],
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("in-place mode"), "{}", stdout(&out));
    let out = run(&home, &proj, &["workspace", "promote", "--session", "1", "--task", "inplace"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("nothing to promote"), "{}", stdout(&out));

    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn clean_asks_for_confirmation_and_prunes_workspaces_only() {
    let home = fresh_home("p3-clean");
    let proj = git_project("p3-clean");
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());
    for task in ["t1", "t2"] {
        assert!(
            run(&home, &proj, &["workspace", "create", "--session", "1", "--task", task])
                .status
                .success()
        );
    }
    // Answer n: nothing removed.
    let out = run_stdin(&home, &proj, &["clean"], "n\n");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("aborted"), "{}", stdout(&out));
    assert!(home.join("workspaces/1/t1/repo").exists());
    assert!(home.join("workspaces/1/t2/repo").exists());

    // Answer y: both removed; project files untouched and git worktrees pruned.
    let out = run_stdin(&home, &proj, &["clean"], "y\n");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("removed 2 task workspace(s)"), "{}", stdout(&out));
    assert!(!home.join("workspaces/1/t1").exists());
    assert!(!home.join("workspaces/1/t2").exists());
    assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "a1\n");
    let out = Command::new("git")
        .args(["worktree", "list"])
        .current_dir(&proj)
        .output()
        .unwrap();
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(!list.contains("t1") && !list.contains("t2"), "{list}");
    let meta = fs::read_to_string(home.join("sessions/1/meta.json")).unwrap();
    assert!(!meta.contains("workspaces/1/t1"), "{meta}");
    // Empty state message.
    let out = run(&home, &proj, &["clean", "--yes"]);
    assert!(stdout(&out).contains("nothing to clean"), "{}", stdout(&out));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn project_lock_warns_and_requires_confirmation_when_held_by_live_session() {
    let home = fresh_home("p3-lock");
    let proj = project_dir("p3-lock");
    assert!(run(&home, &proj, &["init"]).status.success());
    assert!(run(&home, &proj, &["session", "new"]).status.success());
    let canon = fs::canonicalize(&proj).unwrap().display().to_string();
    // Compute the lock file name the same way as the locks module (sha256 of
    // the canonical project root, first 16 hex chars).
    let digest = harness::sha256::sha256_hex(canon.as_bytes());
    let lock_path = home.join("locks").join(format!("{}.lock", &digest[..16]));
    // A live process that is not us: the test process itself.
    let live_pid = std::process::id();
    fs::write(
        &lock_path,
        format!(
            "{{\"session\": 99, \"pid\": {live_pid}, \"started_at\": 1, \"project_root\": \"{canon}\"}}"
        ),
    )
    .unwrap();

    // No confirmation: warns and refuses to open the second session.
    let out = run(&home, &proj, &["--session", "1"]);
    assert!(!out.status.success());
    let e = stderr(&out);
    assert!(e.contains("another session is open on this project"), "{e}");
    assert!(e.contains("session 99"), "{e}");
    assert!(e.contains("refusing to open a second session"), "{e}");

    // Explicit yes: takes over the lock and opens.
    let out = run_stdin(&home, &proj, &["--session", "1"], "y\n");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("session 1"), "{}", stdout(&out));

    // Stale lock (dead pid): silently taken over, no prompt needed.
    fs::write(
        &lock_path,
        format!(
            "{{\"session\": 98, \"pid\": 4000000, \"started_at\": 1, \"project_root\": \"{canon}\"}}"
        ),
    )
    .unwrap();
    let out = run(&home, &proj, &["--session", "1"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(!stderr(&out).contains("another session is open"), "{}", stderr(&out));
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Phase 4: role policies and instruction loading
// ---------------------------------------------------------------------------

#[test]
fn roles_command_shows_capabilities_and_instruction_precedence() {
    let home = fresh_home("p4-roles");
    let proj = project_dir("p4-roles");
    assert!(run(&home, &proj, &["init"]).status.success());
    fs::write(proj.join("AGENTS.md"), "# Project rules\nAlways run the linter.\n").unwrap();

    let out = run(&home, &proj, &["roles"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("role: planner"), "{s}");
    assert!(s.contains("role: manager"), "{s}");
    assert!(s.contains("role: coder"), "{s}");
    // Planner: read-only tools + write_plan only; no shell.
    assert!(s.contains("write scope: project-plans; shell: none; delegate: no"), "{s}");
    // Manager: no write scope, checks only.
    assert!(s.contains("write scope: none; shell: configured-checks-only; delegate: delegate_coder"), "{s}");
    // Coder: task workspace + shell, cannot delegate.
    assert!(s.contains("write scope: task-workspace; shell: workspace-shell; delegate: no"), "{s}");
    // Project AGENTS.md is loaded between shared and role profiles.
    assert!(s.contains("shared=") && s.contains("project="), "{s}");
    assert!(s.contains(&proj.join("AGENTS.md").display().to_string()), "{s}");

    // `roles show planner` includes the generated hard-boundary block last.
    let out = run(&home, &proj, &["roles", "show", "planner", "--project", &proj.display().to_string()]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("Always run the linter."), "{s}");
    assert!(s.contains("Planner profile"), "{s}");
    assert!(s.contains("Hard boundaries (enforced by the harness runtime for role: planner)"), "{s}");
    assert!(s.contains("may NOT edit project code"), "{s}");
    let i_proj = s.find("Always run the linter.").unwrap();
    let i_role = s.find("Planner profile").unwrap();
    let i_hard = s.find("Hard boundaries").unwrap();
    assert!(i_proj < i_role && i_role < i_hard, "precedence order wrong: {s}");
    // Coder prompt never claims planner capabilities.
    let out = run(&home, &proj, &["roles", "show", "coder"]);
    assert!(stdout(&out).contains("isolated task workspace"));
    assert!(!stdout(&out).contains("Planner profile"));

    // Unknown role fails cleanly.
    let out = run(&home, &proj, &["roles", "show", "wizard"]);
    assert!(!out.status.success());
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn role_capability_limits_cannot_be_widened_by_allowlist() {
    // The config allowlist may only narrow the role's hard tool set.
    use harness::roles::RolePolicy;
    use harness::types::{Role, Tool};
    let planner = RolePolicy::for_role(Role::Planner);
    let wide: Vec<String> = ["read", "write", "edit", "bash", "delegate_coder", "write_plan", "fetch"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let eff: Vec<&str> = planner.effective_tools(&wide).iter().map(|t| t.name()).collect();
    assert_eq!(eff, vec!["read", "write_plan"]);
    assert!(!planner.may_use_tool(Tool::Write));
    assert!(!planner.may_use_tool(Tool::Bash));
    assert!(!planner.may_use_tool(Tool::DelegateCoder));
    // Narrowing works too.
    let narrow = vec!["read".to_string()];
    let eff: Vec<&str> = planner.effective_tools(&narrow).iter().map(|t| t.name()).collect();
    assert_eq!(eff, vec!["read"]);
    // Manager never writes; Coder never delegates.
    let manager = RolePolicy::for_role(Role::Manager);
    assert!(!manager.may_use_tool(Tool::Write) && !manager.may_use_tool(Tool::Edit));
    let coder = RolePolicy::for_role(Role::Coder);
    assert!(!coder.may_use_tool(Tool::DelegateCoder) && !coder.may_use_tool(Tool::WritePlan));
    assert!(!coder.may_delegate_to(Role::Coder));
}

// ---------------------------------------------------------------------------
// Phase 5: permission policy gate + MCP
// ---------------------------------------------------------------------------

#[test]
fn mcp_list_shows_configured_servers_and_classes() {
    use harness::toml::EnvLookup;
    let home = fresh_home("p5-mcp");
    let proj = project_dir("p5-mcp");
    assert!(run(&home, &proj, &["init"]).status.success());
    // No servers yet.
    let out = run(&home, &proj, &["mcp", "list"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("no MCP servers configured"), "{}", stdout(&out));
    // Add a stdio server with declared tool classes.
    fs::write(
        home.join("mcp/servers.json"),
        r#"{
          "mcpServers": {
            "docs": {
              "command": "python3",
              "args": ["server.py"],
              "timeout_seconds": 30,
              "tools": {"search": "read_only", "publish": "external"}
            }
          }
        }"#,
    )
    .unwrap();
    let out = run(&home, &proj, &["mcp", "list"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("server: docs"), "{s}");
    assert!(s.contains("stdio: python3 server.py"), "{s}");
    assert!(s.contains("class: search = read_only"), "{s}");
    assert!(s.contains("class: publish = external"), "{s}");
    // Library-level checks: policy gate classes + target keys (Phase 5).
    use harness::json::Json;
    use harness::policy::{Decision, Policy, PolicyContext, ToolCallRequest};
    use harness::types::{PermissionMode, Role, Tool};
    let ctx = PolicyContext {
        role: Role::Coder,
        mode: PermissionMode::NonDestructive,
        session: 1,
        project_root: proj.clone(),
        workspace_root: Some(proj.join("ws/repo")),
        has_task_workspace: true,
    };
    let p = Policy::new(ctx);
    // Allowed (auto in non-destructive): workspace write, read-only shell, check.
    let w = ToolCallRequest::builtin(
        Tool::Write,
        Json::obj(vec![("path", Json::str("src/a.rs")), ("content", Json::str("x"))]),
    );
    assert!(matches!(p.check(&w), Decision::Allow));
    assert!(matches!(p.check_shell("ls -la"), Decision::Allow));
    // Denied (hard boundaries): forbidden git, destructive system ops, escape.
    assert!(p.check_shell("git reset --hard").is_denied());
    assert!(p.check_shell("rm -rf /").is_denied());
    let escape = ToolCallRequest::builtin(
        Tool::Write,
        Json::obj(vec![("path", Json::str("../outside.txt")), ("content", Json::str("x"))]),
    );
    assert!(p.check(&escape).is_denied());
    // Ask: shell command, network, rm inside workspace.
    assert!(p.check_shell("cargo build").needs_ask());
    assert!(p.check_shell("curl https://example.test").needs_ask());
    assert!(p.check_shell("rm -rf target").needs_ask());
    let _ = EnvLookup::from_pairs(&[]);
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Phase 7: interactive REPL, slash commands, /grind monotonic deadline
// ---------------------------------------------------------------------------

#[test]
fn repl_commands_help_mode_status_sessions_quit() {
    let home = fresh_home("repl-basic");
    let proj = project_dir("repl-basic");
    assert!(run(&home, &proj, &["init"]).status.success());
    let out = run_stdin(
        &home,
        &proj,
        &["--repl"],
        "/help\n/mode ask\n/status\n/sessions\n/bogus\n/quit\n",
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("/grind <duration>"), "{s}");
    assert!(s.contains("/goal <text>"), "{s}");
    assert!(s.contains("mode: ask"), "{s}");
    assert!(s.contains("session: 1"), "{s}");
    assert!(s.contains("deadline: none"), "{s}");
    assert!(s.contains("* 1: status=active"), "{s}");
    assert!(s.contains("unknown command /bogus"), "{s}");
    // The session mode change is session-local and persisted.
    let meta = fs::read_to_string(home.join("sessions/1/meta.json")).unwrap();
    assert!(meta.contains("\"mode\": \"ask\""), "{meta}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn repl_grind_rejects_bad_duration_and_reports_error() {
    let home = fresh_home("repl-grindbad");
    let proj = project_dir("repl-grindbad");
    assert!(run(&home, &proj, &["init"]).status.success());
    let out = run_stdin(
        &home,
        &proj,
        &["--repl"],
        "/grind 5\n/grind 0s\n/grind 25h\n/grind abc\n/quit\n",
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert_eq!(s.matches("error:").count(), 4, "{s}");
    assert!(!s.contains("[grind] deadline in"), "{s}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn repl_grind_deadline_stops_an_endless_model_stream() {
    // Endless NDJSON stream from the mock: without the monotonic deadline the
    // run would never finish.
    let route = format!(
        r#"{{"method":"POST","path":"/api/chat","content_type":"application/x-ndjson","fixture":{},"chunk_delay_ms":80,"endless":true}}"#,
        common::fixture("native_stream_chat.txt")
    );
    let mock = common::Mock::start(&route);
    let home = fresh_home("repl-grind");
    let proj = project_dir("repl-grind");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.manager]\nbase_url = \"{}\"\nprotocol = \"native\"\nmodel = \"mistral:7b\"\nmax_output_tokens = 64\n",
            mock.base_url
        ),
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());
    let t0 = std::time::Instant::now();
    let out = run_stdin(&home, &proj, &["--repl", "--yes"], "/grind 2s\n");
    let elapsed = t0.elapsed();
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let s = stdout(&out);
    // The deadline fired: run stopped, and no second model call was made.
    assert!(s.contains("(stopped: deadline)"), "{s}");
    assert!(s.contains("[stopped] deadline"), "{s}");
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "run did not stop at the deadline ({elapsed:?})"
    );
    // /grind 2s == /grind 2s monotonic; sanity-check the event log recorded it.
    let events = fs::read_to_string(home.join("sessions/1/events.jsonl")).unwrap();
    assert!(events.contains("\"kind\":\"cancelled\"") || events.contains("\"kind\": \"cancelled\""), "{events}");
    assert!(events.contains("deadline"), "{events}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn repl_cancel_during_inflight_run_stops_promptly() {
    use harness::config::Config;
    use harness::paths::{ensure_dir_private, HarnessPaths};
    use harness::redact::Redactor;
    use harness::repl::{Repl, ReplOptions};
    use harness::session::SessionStore;
    use harness::toml::EnvLookup;
    use harness::types::PermissionMode;

    let route = format!(
        r#"{{"method":"POST","path":"/api/chat","content_type":"application/x-ndjson","fixture":{},"chunk_delay_ms":80,"endless":true}}"#,
        common::fixture("native_stream_chat.txt")
    );
    let mock = common::Mock::start(&route);
    let home = fresh_home("repl-cancel");
    let proj = project_dir("repl-cancel");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.manager]\nbase_url = \"{}\"\nprotocol = \"native\"\nmodel = \"mistral:7b\"\nmax_output_tokens = 64\n",
            mock.base_url
        ),
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());

    let paths = HarnessPaths::at(home.clone());
    ensure_dir_private(&paths.sessions_dir()).unwrap();
    let redactor = Redactor::new();
    let store = SessionStore::new(paths.clone(), redactor.clone());
    let meta = store.create(&proj, PermissionMode::NonDestructive).unwrap();
    let env = EnvLookup::from_pairs(&[]);
    let cfg = Config::load(&paths.config_file(), &env).unwrap();
    let mut repl = Repl::new(
        paths.clone(),
        env,
        redactor,
        cfg,
        store,
        meta.id,
        fs::canonicalize(&proj).unwrap(),
        PermissionMode::NonDestructive,
        Some("endless".into()),
        ReplOptions {
            auto_yes: true,
            json: false,
            interactive: false,
        },
    );
    // Script: start a run, then `/cancel` while the stream is still flowing,
    // then `/quit` once the run returns.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let tx2 = tx.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let _ = tx.send("/cancel".to_string());
        std::thread::sleep(std::time::Duration::from_millis(2500));
        let _ = tx.send("/quit".to_string());
    });
    let _ = tx2.send("please do the endless task".to_string());
    let mut out: Vec<u8> = Vec::new();
    let t0 = std::time::Instant::now();
    let end = repl.run_from_channel(rx, &mut out).unwrap();
    let elapsed = t0.elapsed();
    let s = String::from_utf8_lossy(&out);
    assert!(matches!(end, harness::repl::LoopEnd::Quit), "{s}");
    assert!(s.contains("[cancel]"), "{s}");
    assert!(s.contains("(stopped: cancelled)"), "expected stopped note: {s}");
    assert!(elapsed < std::time::Duration::from_secs(10), "cancel took {elapsed:?}");
    // The stream was actually dropped: the mock saw the request, and curl was
    // killed before the endless stream could finish (there is no second call).
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "expected exactly one model request, got {}", reqs.len());
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn repl_ignore_then_sends_text_to_manager_with_mock() {
    // Scripted non-interactive REPL against the mock: a `/goal` command runs
    // the Manager loop; with no tools configured in the fixture response the
    // model replies with plain text and the run completes.
    let route = common::route(
        "/api/chat",
        "native_stream_chat.txt",
        "application/x-ndjson",
    );
    let mock = common::Mock::start(&route);
    let home = fresh_home("repl-goal");
    let proj = project_dir("repl-goal");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.manager]\nbase_url = \"{}\"\nprotocol = \"native\"\nmodel = \"mistral:7b\"\nmax_output_tokens = 64\n",
            mock.base_url
        ),
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());
    let out = run_stdin(&home, &proj, &["--repl", "--yes"], "/goal say pong\n/quit\n");
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let s = stdout(&out);
    assert!(s.contains("goal: say pong"), "{s}");
    assert!(s.contains("[done] status="), "{s}");
    // The Manager request included its role tools (verify_diff/delegate_coder).
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let body = common::req_json(&reqs[0]);
    let names: Vec<String> = body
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
    assert!(names.contains(&"delegate_coder".to_string()), "{names:?}");
    assert!(!names.contains(&"write".to_string()), "{names:?}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Phase 8: skills list/show + release packaging smoke checks
// ---------------------------------------------------------------------------

#[test]
fn skills_list_and_show_command() {
    let home = fresh_home("skills");
    let proj = project_dir("skills");
    assert!(run(&home, &proj, &["init"]).status.success());
    // Empty by default.
    let out = run(&home, &proj, &["skills"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("no skills installed"), "{}", stdout(&out));
    // Install one skill with front matter and one with extra files.
    fs::create_dir_all(home.join("Skills/refactor")).unwrap();
    fs::write(
        home.join("Skills/refactor/SKILL.md"),
        "---\ndescription: Safe refactoring checklist\n---\n# Refactor\n\nSteps.\n",
    )
    .unwrap();
    fs::create_dir_all(home.join("Skills/deploy")).unwrap();
    fs::write(
        home.join("Skills/deploy/SKILL.md"),
        "# Deploy\n\nRun the release checklist.\n",
    )
    .unwrap();
    fs::write(home.join("Skills/deploy/run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    let out = run(&home, &proj, &["skills"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("skill: deploy"), "{s}");
    assert!(s.contains("Run the release checklist."), "{s}");
    assert!(s.contains("[scripts]"), "{s}");
    assert!(s.contains("skill: refactor"), "{s}");
    assert!(s.contains("Safe refactoring checklist"), "{s}");
    // show prints the markdown.
    let out = run(&home, &proj, &["skills", "show", "refactor"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("# Refactor"), "{}", stdout(&out));
    // Unknown skill fails cleanly.
    let out = run(&home, &proj, &["skills", "show", "nope"]);
    assert!(!out.status.success());
    // The skills catalog appears in the assembled role prompt (after the role
    // profile, before the hard-boundaries block).
    let out = run(&home, &proj, &["roles", "show", "coder"]);
    let s = stdout(&out);
    let i_skills = s.find("Available skills").expect("skills block in prompt");
    let i_hard = s.find("Hard boundaries").unwrap();
    assert!(i_skills < i_hard, "{s}");
    assert!(s.contains("`refactor`: Safe refactoring checklist"), "{s}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn release_scripts_are_present_and_wellformed() {
    // The release/install scripts exist, are executable and pass `bash -n`.
    for rel in ["scripts/build-release.sh", "scripts/install.sh"] {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        assert!(p.is_file(), "missing {rel}");
        let meta = fs::metadata(&p).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert!(meta.permissions().mode() & 0o111 != 0, "{rel} is not executable");
        let out = Command::new("bash")
            .args(["-n", &p.display().to_string()])
            .output()
            .expect("bash -n");
        assert!(out.status.success(), "{}: {}", rel, String::from_utf8_lossy(&out.stderr));
    }
    let wf = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml");
    assert!(wf.is_file(), "missing release workflow");
    let doc = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/user-guide.md");
    assert!(doc.is_file(), "missing docs/user-guide.md");
    let text = fs::read_to_string(&doc).unwrap();
    for topic in ["Install", "Configuration and `.env`", "Endpoint profiles", "Roles and instructions", "Permissions", "Sessions", "Skills", "MCP servers", "Task workspaces, promotion, recovery", "Interactive commands", "Known limitations"] {
        assert!(text.contains(topic), "user guide missing section: {topic}");
    }
}

// ---------------------------------------------------------------------------
// Bug-sweep regressions: approval prompts from the interactive REPL
// ---------------------------------------------------------------------------

/// Minimal native NDJSON stream body for a plain text answer.
fn native_stream_text(text: &str) -> String {
    let line1 = format!(
        r#"{{"model":"test:model","message":{{"role":"assistant","content":{}}},"done":false}}"#,
        common::json_str(text)
    );
    let line2 = r#"{"model":"test:model","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":20,"eval_count":5}"#;
    format!("{line1}\n{line2}\n")
}

/// Minimal native NDJSON stream body for one tool call.
fn native_stream_tool_call(name: &str, args: &str) -> String {
    let line1 = format!(
        r#"{{"model":"test:model","message":{{"role":"assistant","content":"","tool_calls":[{{"id":"call_test_1","function":{{"index":0,"name":{},"arguments":{}}}}}]}},"done":false}}"#,
        common::json_str(name),
        args
    );
    let line2 = r#"{"model":"test:model","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":20,"eval_count":5}"#;
    format!("{line1}\n{line2}\n")
}

/// A mock route matching POST /api/chat, optionally filtered by substrings.
fn chat_body_route(needles: &[&str], body: &str, times: Option<u32>) -> String {
    let mut parts = vec![
        r#""method":"POST""#.to_string(),
        r#""path":"/api/chat""#.to_string(),
        r#""content_type":"application/x-ndjson""#.to_string(),
        format!("\"body\":{}", common::json_str(body)),
        format!(
            "\"body_contains\":[{}]",
            needles.iter().map(|n| common::json_str(n)).collect::<Vec<_>>().join(",")
        ),
    ];
    if let Some(t) = times {
        parts.push(format!("\"times\":{t}"));
    }
    format!("{{{}}}", parts.join(","))
}

/// Run the binary with stdin fed from a background thread that can delay and
/// then close stdin (so the REPL sees EOF after the scripted answer). Returns
/// the output plus whether the process finished within `timeout`.
#[test]
fn repl_interactive_approval_prompt_reads_answer_without_deadlock() {
    // Regression: the REPL's stdin reader thread holds stdin's lock, so the
    // main-thread approval prompt used to deadlock (all other tests pass
    // `--yes`). Drive an Ask-class tool (`bash` row 6) in Non-destructive
    // mode WITHOUT `--yes` and answer `y` on stdin.
    let routes = [
        // Manager final judgement after the Coder report.
        chat_body_route(
            &["Coder report"],
            &native_stream_text("All acceptance criteria met. Status: complete."),
            Some(1),
        ),
        // Coder final answer after the tool result.
        chat_body_route(
            &[r#""role":"tool""#],
            &native_stream_text("Ran the command. Status: complete."),
            Some(1),
        ),
        // Coder first turn: propose an Ask-class shell command.
        chat_body_route(
            &["Work inside the task workspace"],
            &native_stream_tool_call(
                "bash",
                r#"{"command":"python3 -c \"print('hi-from-coder')\""}"#,
            ),
            Some(1),
        ),
        // Manager first turn: delegate.
        chat_body_route(
            &["Say hello via the shell"],
            &native_stream_tool_call(
                "delegate_coder",
                r#"{"task":"hello","brief":"Run echo hi via the shell and report","acceptance_criteria":"shell command executed"}"#,
            ),
            Some(1),
        ),
    ];
    let mock = common::Mock::start(&routes.join(","));
    let home = fresh_home("repl-approve");
    let proj = project_dir("repl-approve");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[general]\nprotocol = \"native\"\ndefault_mode = \"non-destructive\"\n\n[permissions]\nauto_promote = true\n\n[agents.manager]\nbase_url = \"{url}\"\nprotocol = \"native\"\nmodel = \"test:model\"\ntemperature = 0.3\ncontext_limit = 16384\n\n[agents.coder]\nbase_url = \"{url}\"\nprotocol = \"native\"\nmodel = \"test:model\"\ntemperature = 0.2\ncontext_limit = 32768\n",
            url = mock.base_url
        ),
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());

    // Drive the REPL: start a Manager run, answer the approval prompt from
    // stdin (`y`), then quit. Without the fix this hangs forever.
    let out = std::process::Command::new(bin())
        .args(["--repl"])
        .current_dir(&proj)
        .env("HARNESS_HOME", &home)
        .env_remove("HARNESS_LOG")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            let script = "Say hello via the shell\ny\n/quit\n";
            stdin.write_all(script.as_bytes()).unwrap();
            drop(stdin);
            // Wait with a hard timeout using a helper thread.
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = tx.send(child.wait_with_output());
            });
            match rx.recv_timeout(std::time::Duration::from_secs(45)) {
                Ok(res) => {
                    let out = res.expect("wait harness");
                    let _ = handle.join();
                    Ok(out)
                }
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "harness REPL did not answer the approval prompt (deadlock)",
                )),
            }
        })
        .expect("REPL should not deadlock on an approval prompt");
    assert!(out.status.success(), "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let s = stdout(&out);
    // The prompt names the tool/class and target.
    assert!(s.contains("approve coder bash"), "expected an approval prompt: {s}");
    assert!(s.contains("(shell)"), "expected the Ask-class row: {s}");
    // The prompt's answer came from the scripted stdin `y` (before the fix the
    // held stdin lock made the prompt either deadlock or auto-deny).
    assert!(s.contains("→ y"), "expected the approval to be answered `y`: {s}");
    // The command actually ran in the workspace (tool result shows the output).
    assert!(s.contains("hi-from-coder"), "expected executed output: {s}");
    // The model call happened after the approval (the tool result was sent).
    let reqs = mock.requests();
    assert!(
        reqs.iter().any(|r| {
            r.get("body")
                .and_then(|b| b.as_str())
                .map(|b| b.contains(r#""role":"tool""#))
                .unwrap_or(false)
        }),
        "expected the executed tool result to be sent back to the model"
    );
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

// ---------------------------------------------------------------------------
// Full-screen TUI (interactive terminal)
// ---------------------------------------------------------------------------

/// Strip ANSI CSI escapes so assertions can look at the plain text that was
/// written to the terminal.
fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Drive the binary inside a pty (python3 `pty`), feeding a scripted list of
/// steps. Returns (exit code, raw pty capture).
fn pty_run(
    home: &Path,
    cwd: &Path,
    args: &[&str],
    script: &str,
    rows: u32,
    cols: u32,
    timeout: u64,
) -> (i32, String) {
    let out_file = std::env::temp_dir().join(format!(
        "harness-pty-{}-{}.bin",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pty_drive.py");
    let mut cmd = Command::new("python3");
    cmd.arg(&driver)
        .arg("--out")
        .arg(&out_file)
        .arg("--rows")
        .arg(rows.to_string())
        .arg("--cols")
        .arg(cols.to_string())
        .arg("--timeout")
        .arg(timeout.to_string())
        .arg("--script")
        .arg(script)
        .arg("--")
        .arg(bin());
    for a in args {
        cmd.arg(a);
    }
    let out = cmd
        .current_dir(cwd)
        .env("HARNESS_HOME", home)
        .env_remove("HARNESS_LOG")
        .env_remove("NO_COLOR")
        .output()
        .expect("run pty driver");
    let code = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<i32>()
        .unwrap_or_else(|_| {
            panic!(
                "pty driver printed no exit code: stdout={:?} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
    let raw = fs::read(&out_file).unwrap_or_default();
    let _ = fs::remove_file(&out_file);
    (code, String::from_utf8_lossy(&raw).into_owned())
}

/// Single mock route: one streamed plain-text native reply.
fn tui_chat_route() -> String {
    common::route(
        "/api/chat",
        "native_stream_chat.txt",
        "application/x-ndjson",
    )
}

fn tui_config(home: &Path, url: &str) {
    fs::create_dir_all(home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[agents.manager]\nbase_url = \"{url}\"\nprotocol = \"native\"\nmodel = \"mistral:7b\"\nmax_output_tokens = 64\n"
        ),
    )
    .unwrap();
}

#[test]
fn tui_bare_harness_opens_fullscreen_chat_and_streams_a_reply() {
    // Bare `harness` on a terminal opens the full-screen chat UI; a typed
    // message runs the Manager and the answer streams into the transcript;
    // `/quit` restores the terminal.
    let mock = common::Mock::start(&tui_chat_route());
    let home = fresh_home("tui-chat");
    let proj = project_dir("tui-chat");
    tui_config(&home, &mock.base_url);
    assert!(run(&home, &proj, &["init"]).status.success());

    let script = r#"[["wait",1.0],["send","hello tui"],["key","enter"],["wait",3.5],["send","/status"],["key","enter"],["wait",0.8],["send","/quit"],["key","enter"],["wait",1.0]]"#;
    let (code, raw) = pty_run(&home, &proj, &[], script, 30, 100, 40);
    assert_eq!(code, 0, "TUI exited non-zero");
    // Alternate screen entered and left again; cursor shown on restore.
    assert!(raw.contains("\x1b[?1049h"), "alt screen not entered");
    assert!(raw.contains("\x1b[?1049l"), "alt screen not restored");
    assert!(raw.contains("\x1b[?25h"), "cursor not restored");
    let flat = strip_ansi(&raw);
    assert!(flat.contains("harness 0.1.1"), "header missing");
    assert!(flat.contains("session 1"), "session header missing");
    assert!(flat.contains("hello tui"), "typed message not shown: {flat}");
    assert!(flat.contains("Pong!"), "streamed reply missing: {flat}");
    assert!(flat.contains("[done] status="), "run end line missing: {flat}");
    assert!(flat.contains("session: 1"), "/status did not reach the REPL: {flat}");
    assert!(flat.contains("deadline: none"), "/status output missing: {flat}");
    assert_eq!(mock.requests().len(), 1, "expected exactly one model call");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn tui_repl_flag_keeps_the_line_interface() {
    // `--repl` opts out of the TUI: piped/scripted line mode is unchanged.
    let home = fresh_home("tui-repl");
    let proj = project_dir("tui-repl");
    assert!(run(&home, &proj, &["init"]).status.success());
    let out = run_stdin(&home, &proj, &["--repl"], "/status\n/quit\n");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("harness 0.1.1 — session 1"), "{s}");
    assert!(s.contains("session: 1"), "{s}");
    assert!(!s.contains("\x1b[?1049h"), "line mode must not enter the alt screen");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn tui_flag_requires_a_terminal() {
    // `--tui` without a tty fails clearly instead of emitting frames into a pipe.
    let home = fresh_home("tui-notty");
    let proj = project_dir("tui-notty");
    assert!(run(&home, &proj, &["init"]).status.success());
    let out = run_stdin(&home, &proj, &["--tui"], "");
    assert!(!out.status.success(), "expected failure without a tty");
    let e = stderr(&out);
    assert!(e.contains("--tui needs an interactive terminal"), "{e}");
    // No stray session was left behind (the run failed before creating one is
    // not required; just ensure the error names the way out).
    assert!(e.contains("--repl"), "{e}");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn tui_ctrl_c_cancels_an_endless_run_and_quits_on_double_press() {
    // Ctrl-C while a stream is running sends /cancel (the run stops promptly);
    // Ctrl-C twice on an idle prompt quits and restores the terminal.
    let route = format!(
        r#"{{"method":"POST","path":"/api/chat","content_type":"application/x-ndjson","fixture":{},"chunk_delay_ms":80,"endless":true}}"#,
        common::fixture("native_stream_chat.txt")
    );
    let mock = common::Mock::start(&route);
    let home = fresh_home("tui-cancel");
    let proj = project_dir("tui-cancel");
    tui_config(&home, &mock.base_url);
    assert!(run(&home, &proj, &["init"]).status.success());

    let script = r#"[["wait",1.0],["send","endless please"],["key","enter"],["wait",1.2],["key","ctrl-c"],["wait",2.5],["key","ctrl-c"],["wait",0.2],["key","ctrl-c"],["wait",1.5]]"#;
    let t0 = std::time::Instant::now();
    let (code, raw) = pty_run(&home, &proj, &["--tui"], script, 30, 100, 40);
    let elapsed = t0.elapsed();
    assert_eq!(code, 0, "TUI did not exit after Ctrl-C twice");
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "cancel/quit took {elapsed:?}"
    );
    let flat = strip_ansi(&raw);
    assert!(flat.contains("[cancel]"), "no cancel notice: {flat}");
    assert!(
        flat.contains("(stopped: cancelled)") || flat.contains("[stopped] cancelled"),
        "run not reported as cancelled: {flat}"
    );
    assert!(raw.contains("\x1b[?1049l"), "alt screen not restored");
    assert_eq!(
        mock.requests().len(),
        1,
        "cancel must drop the stream, not start another call"
    );
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn tui_approval_modal_answers_with_y_and_runs_the_tool() {
    // Ask-class tool in the TUI: the approval is a modal band; pressing `y`
    // allows it once and the command actually runs in the workspace.
    let routes = [
        chat_body_route(
            &["Coder report"],
            &native_stream_text("All acceptance criteria met. Status: complete."),
            Some(1),
        ),
        chat_body_route(
            &[r#""role":"tool""#],
            &native_stream_text("Ran the command. Status: complete."),
            Some(1),
        ),
        chat_body_route(
            &["Work inside the task workspace"],
            &native_stream_tool_call(
                "bash",
                r#"{"command":"python3 -c \"print('hi-from-tui')\""}"#,
            ),
            Some(1),
        ),
        chat_body_route(
            &["Say hello via the shell"],
            &native_stream_tool_call(
                "delegate_coder",
                r#"{"task":"hello","brief":"Run echo hi via the shell and report","acceptance_criteria":"shell command executed"}"#,
            ),
            Some(1),
        ),
    ];
    let mock = common::Mock::start(&routes.join(","));
    let home = fresh_home("tui-approve");
    let proj = project_dir("tui-approve");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[general]\nprotocol = \"native\"\ndefault_mode = \"non-destructive\"\n\n[permissions]\nauto_promote = true\n\n[agents.manager]\nbase_url = \"{url}\"\nprotocol = \"native\"\nmodel = \"test:model\"\ntemperature = 0.3\ncontext_limit = 16384\n\n[agents.coder]\nbase_url = \"{url}\"\nprotocol = \"native\"\nmodel = \"test:model\"\ntemperature = 0.2\ncontext_limit = 32768\n",
            url = mock.base_url
        ),
    )
    .unwrap();
    assert!(run(&home, &proj, &["init"]).status.success());

    // Wait for the modal (several model round trips), press y, let it finish,
    // then quit.
    let script = r#"[["wait",2.0],["send","Say hello via the shell"],["key","enter"],["wait",4.0],["send","y"],["wait",4.0],["send","/quit"],["key","enter"],["wait",1.0]]"#;
    let (code, raw) = pty_run(&home, &proj, &[], script, 30, 100, 45);
    assert_eq!(code, 0, "TUI did not exit cleanly");
    let flat = strip_ansi(&raw);
    assert!(flat.contains("APPROVAL REQUIRED"), "modal not shown: {flat}");
    assert!(flat.contains("bash"), "modal missing tool name: {flat}");
    assert!(flat.contains("(shell)"), "modal missing class: {flat}");
    assert!(flat.contains("hi-from-tui"), "approved command did not run: {flat}");
    // The tool result went back to the model after the approval.
    let reqs = mock.requests();
    assert!(
        reqs.iter().any(|r| {
            r.get("body")
                .and_then(|b| b.as_str())
                .map(|b| b.contains(r#""role":"tool""#))
                .unwrap_or(false)
        }),
        "expected the tool result to be sent back to the model"
    );
    assert!(raw.contains("\x1b[?1049l"), "alt screen not restored");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn tui_mode_switch_updates_the_header_and_scrolling_works() {
    // `/mode ask` updates the TUI header; PgUp scrolls the transcript up and
    // Esc returns to following the tail. `--goal` seeds the transcript.
    let home = fresh_home("tui-mode");
    let proj = project_dir("tui-mode");
    assert!(run(&home, &proj, &["init"]).status.success());

    // Fill the transcript with /status output (> one screen), switch mode,
    // scroll up with PgUp, then back to the tail with Esc and quit.
    let script = r#"[["wait",1.0],["send","/mode ask"],["key","enter"],["wait",0.5],["send","/status"],["key","enter"],["wait",0.5],["send","/help"],["key","enter"],["wait",0.5],["send","/sessions"],["key","enter"],["wait",0.5],["key","pgup"],["wait",0.5],["key","esc"],["wait",0.3],["send","/quit"],["key","enter"],["wait",1.0]]"#;
    let (code, raw) = pty_run(&home, &proj, &["--tui"], script, 14, 90, 30);
    assert_eq!(code, 0, "TUI did not exit cleanly");
    let flat = strip_ansi(&raw);
    assert!(flat.contains("mode ask"), "header did not switch mode: {flat}");
    assert!(flat.contains("scrolled up"), "PgUp did not show the scroll indicator: {flat}");
    assert!(flat.contains("deadline: none"), "/status output missing: {flat}");
    assert!(raw.contains("\x1b[?1049l"), "alt screen not restored");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}

#[test]
fn tui_no_color_omits_sgr_color_but_keeps_the_interface() {
    let home = fresh_home("tui-nocolor");
    let proj = project_dir("tui-nocolor");
    assert!(run(&home, &proj, &["init"]).status.success());
    let out_file = std::env::temp_dir().join(format!("harness-pty-nc-{}.bin", std::process::id()));
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pty_drive.py");
    let script = r#"[["wait",1.0],["send","/status"],["key","enter"],["wait",0.5],["send","/quit"],["key","enter"],["wait",1.0]]"#;
    let out = Command::new("python3")
        .arg(&driver)
        .arg("--out")
        .arg(&out_file)
        .arg("--rows")
        .arg("20")
        .arg("--cols")
        .arg("80")
        .arg("--timeout")
        .arg("25")
        .arg("--script")
        .arg(script)
        .arg("--")
        .arg(bin())
        .arg("--tui")
        .current_dir(&proj)
        .env("HARNESS_HOME", &home)
        .env_remove("HARNESS_LOG")
        .env("NO_COLOR", "1")
        .output()
        .expect("run pty driver");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim() == "0",
        "driver: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read_to_string(&out_file).unwrap_or_default();
    let _ = fs::remove_file(&out_file);
    assert!(raw.contains("\x1b[?1049h"), "alt screen not entered");
    // No colour SGR codes (reverse video \x1b[7m is still used for bands).
    for code in ["\x1b[1;36m", "\x1b[1;34m", "\x1b[1;32m", "\x1b[36m", "\x1b[33m"] {
        assert!(!raw.contains(code), "NO_COLOR output contains {code:?}");
    }
    assert!(strip_ansi(&raw).contains("session: 1"), "interface text missing");
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&proj).ok();
}
