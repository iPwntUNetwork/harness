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
