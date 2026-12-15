//! `harness` — terminal-first agentic coding harness.
//!
//! Phase 1 CLI surface:
//!   harness [--mode auto|ask|non-destructive] [--session N] [--goal TEXT]
//!   harness init                      create ~/.harness layout (idempotent)
//!   harness config check              validate config.toml and print a summary
//!   harness session new               create a new numbered session for the current directory
//!   harness session list              list saved sessions
//!   harness session show N            show session metadata and recent events
//!   harness version                   print version
//!
//! Later phases add the interactive prompt loop, `/goal`, `/grind`, `/session`,
//! role orchestration, workspace isolation and the model clients.

use harness::client::{
    ChatError, ChatMessage, ModelClient, RetryPolicy, StreamEvent, ToolDef,
};
use harness::config::Config;
use harness::envfile::{load_env_file, PermPolicy};
use harness::error::{HarnessError, Result};
use harness::json::Json;
use harness::log::Logger;
use harness::paths::{self, HarnessPaths};
use harness::redact::Redactor;
use harness::session::{SessionMeta, SessionStore};
use harness::toml::EnvLookup;
use harness::types::{PermissionMode, Role};
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("harness: error: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Runtime {
    paths: HarnessPaths,
    env: EnvLookup,
    redactor: Redactor,
    log: Logger,
}

/// Load `~/.harness`: `.env` (strict perms), environment lookup, redactor.
fn load_runtime() -> Result<Runtime> {
    let paths = HarnessPaths::discover()?;
    // `.env` is optional; strict permissions only when present.
    let env_file = load_env_file(&paths.env_file(), PermPolicy::Strict)?;
    let env = EnvLookup::from_process().with_overrides(&env_file.entries);
    let mut redactor = Redactor::new();
    redactor.add_from_env(&env_file.entries);
    // Also register values of any sensitive process env var (e.g. keys injected by systemd).
    for (k, v) in std::env::vars() {
        if harness::redact::is_sensitive_name(&k) {
            redactor.add(&v);
        }
    }
    let log = Logger::from_env(redactor.clone());
    Ok(Runtime {
        paths,
        env,
        redactor,
        log,
    })
}

/// Register config-provided API keys with the redactor.
fn register_config_secrets(cfg: &Config, redactor: &mut Redactor) {
    for role in Role::ALL {
        let a = cfg.agent(role);
        if let Some(k) = &a.api_key {
            redactor.add(k);
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut rt = load_runtime()?;

    // ---- flags-only invocation: `harness [--mode M] [--session N]` ------
    if args.is_empty() {
        print_help();
        return Ok(());
    }

    match args[0].as_str() {
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        "version" | "--version" | "-V" => {
            println!("harness {VERSION}");
            Ok(())
        }
        "init" => cmd_init(&rt),
        "config" => cmd_config(&mut rt, &args[1..]),
        "session" => cmd_session(&mut rt, &args[1..]),
        "chat" => cmd_chat(&mut rt, &args[1..]),
        first if first.starts_with('-') => cmd_start(&mut rt, &args),
        other => Err(HarnessError::other(format!(
            "unknown command '{other}' (try: harness help)"
        ))),
    }
}

fn print_help() {
    println!(
        "harness {VERSION} — terminal-first agentic coding harness

USAGE:
    harness [--mode auto|ask|non-destructive] [--session N] [--goal TEXT]
    harness init                    Create ~/.harness layout (idempotent)
    harness config check            Validate config.toml and show a summary
    harness session new             Create a numbered session for the current directory
    harness session list            List saved sessions
    harness session show N          Show session metadata and recent events
    harness chat <role> <message>   Send a prompt to an agent's model (streamed)
                                    --system TEXT   prepend a system message
                                    --no-stream     use the non-streaming call
                                    --json          print the result as JSON
                                    --demo-tool     include a sample get_weather tool definition
                                    --max-retries N retry transient failures (default 2)
    harness version                 Print version

ENVIRONMENT:
    HARNESS_HOME   Override ~/.harness (default: $HOME/.harness)
    HARNESS_LOG    error|warn|info|debug|trace (default: info; logs go to stderr)
"
    );
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

fn cmd_init(rt: &Runtime) -> Result<()> {
    let created = paths::init_layout(&rt.paths)?;
    if created.is_empty() {
        println!(
            "already initialised: {} (nothing to do)",
            rt.paths.root.display()
        );
    } else {
        println!("initialised {}", rt.paths.root.display());
        for p in &created {
            println!("  created {}", p.display());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// config check
// ---------------------------------------------------------------------------

fn cmd_config(rt: &mut Runtime, args: &[String]) -> Result<()> {
    match args.first().map(|s| s.as_str()) {
        Some("check") | None => {
            let cfg_path = rt.paths.config_file();
            let cfg = Config::load(&cfg_path, &rt.env)?;
            register_config_secrets(&cfg, &mut rt.redactor);

            println!("config: {}", cfg_path.display());
            println!("protocol (default): {}", cfg.general.protocol);
            println!("default_mode: {}", cfg.general.default_mode);
            println!("request_timeout_seconds: {}", cfg.general.request_timeout_seconds);
            println!("permissions.auto_promote: {}", cfg.permissions.auto_promote);
            println!(
                "permissions.destructive_git_policy: {}",
                cfg.permissions.destructive_git_policy
            );
            println!("limits.max_repair_cycles: {}", cfg.limits.max_repair_cycles);
            println!("limits.max_goal_minutes: {}", cfg.limits.max_goal_minutes);
            println!("limits.max_grind_seconds: {}", cfg.limits.max_grind_seconds);
            println!("checks: {}", cfg.checks.len());
            for role in Role::ALL {
                let a = cfg.agent(role);
                let key_note = if a.api_key.is_some() {
                    "set (redacted)"
                } else {
                    "unset"
                };
                println!(
                    "agent {:<7} enabled={:<5} protocol={:<6} model={:<22} base_url={:<45} context_limit={:<7} api_key={}",
                    role.key(),
                    a.effective_enabled(),
                    a.protocol.key(),
                    a.model.as_deref().unwrap_or("-"),
                    a.base_url.as_deref().unwrap_or("-"),
                    a.context_limit
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into()),
                    key_note
                );
                if !a.effective_enabled() {
                    println!("  (set base_url and model to enable agents.{})", role.key());
                }
            }
            for w in &cfg.warnings {
                println!("warning: {}", rt.redactor.redact(w));
            }
            println!("config OK");
            Ok(())
        }
        Some(other) => Err(HarnessError::other(format!(
            "unknown 'config {other}' (try: harness config check)"
        ))),
    }
}

// ---------------------------------------------------------------------------
// session
// ---------------------------------------------------------------------------

fn session_store(rt: &Runtime) -> SessionStore {
    SessionStore::new(rt.paths.clone(), rt.redactor.clone())
}

fn cmd_session(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let store = session_store(rt);
    match args.first().map(|s| s.as_str()) {
        Some("new") | None => {
            let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
            register_config_secrets(&cfg, &mut rt.redactor);
            let cwd = std::env::current_dir()
                .map_err(|e| HarnessError::io("current_dir", e))?;
            let meta = store.create(&cwd, cfg.general.default_mode)?;
            store.append_event(
                meta.id,
                "session_created",
                Json::obj(vec![
                    ("project_root", Json::str(&meta.project_root)),
                    ("mode", Json::str(meta.mode.key())),
                ]),
            )?;
            println!("session {} created", meta.id);
            println!("  project_root: {}", meta.project_root);
            println!("  mode: {}", meta.mode);
            Ok(())
        }
        Some("list") => {
            let ids = store.list_ids()?;
            if ids.is_empty() {
                println!("no sessions yet (use: harness session new)");
                return Ok(());
            }
            println!("{:>4}  {:<10}  {:<16}  {:<19}  {}", "id", "status", "mode", "updated", "project_root");
            for id in ids {
                let m = store.load_meta(id)?;
                println!(
                    "{:>4}  {:<10}  {:<16}  {:<19}  {}",
                    m.id,
                    m.status,
                    m.mode.key(),
                    format_ts(m.updated_at),
                    m.project_root
                );
            }
            Ok(())
        }
        Some("show") => {
            let id: u32 = args
                .get(1)
                .ok_or_else(|| HarnessError::other("usage: harness session show <n>"))?
                .parse()
                .map_err(|_| HarnessError::other("session id must be a number"))?;
            let m = store.load_meta(id)?;
            print_meta(&m);
            let events = store.read_events(id)?;
            println!("events: {} (last 10 shown)", events.len());
            for ev in events.iter().rev().take(10).rev() {
                let kind = ev.get("kind").and_then(|x| x.as_str()).unwrap_or("?");
                let ts = ev.get("ts").and_then(|x| x.as_u64()).unwrap_or(0);
                let mut rest = ev.clone();
                if let Json::Obj(pairs) = &mut rest {
                    pairs.retain(|(k, _)| k != "kind" && k != "ts");
                }
                let detail = rest.to_string_compact();
                println!("  [{}] {} {}", format_ts(ts), kind, detail);
            }
            Ok(())
        }
        Some(other) => Err(HarnessError::other(format!(
            "unknown 'session {other}' (try: harness session new|list|show <n>)"
        ))),
    }
}

fn print_meta(m: &SessionMeta) {
    println!("session {}", m.id);
    println!("  project_root: {}", m.project_root);
    println!("  mode: {}", m.mode);
    println!("  status: {}", m.status);
    println!("  created: {}", format_ts(m.created_at));
    println!("  updated: {}", format_ts(m.updated_at));
    if !m.models.is_empty() {
        let list: Vec<String> = m.models.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("  models: {}", list.join(", "));
    }
    if !m.overrides.is_empty() {
        println!("  overrides:");
        for o in &m.overrides {
            println!("    {} = {}", o.key, o.value);
        }
    }
    if !m.workspaces.is_empty() {
        println!("  workspaces: {}", m.workspaces.join(", "));
    }
    if let Some(note) = &m.note {
        println!("  note: {note}");
    }
}

/// Minimal UTC formatter: `YYYY-MM-DD HH:MM:SSZ` from unix seconds.
/// (Civil date algorithm; no external crates.)
fn format_ts(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}Z")
}

/// Howard Hinnant's civil_from_days.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

// ---------------------------------------------------------------------------
// `harness [--mode ...] [--session N] [--goal TEXT]` — session entry point
// ---------------------------------------------------------------------------

fn cmd_start(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let mut mode: Option<PermissionMode> = None;
    let mut session_id: Option<u32> = None;
    let mut goal: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| HarnessError::other("--mode needs a value: auto|ask|non-destructive"))?;
                mode = Some(v.parse()?);
                i += 2;
            }
            "--session" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| HarnessError::other("--session needs a session number"))?;
                session_id = Some(
                    v.parse()
                        .map_err(|_| HarnessError::other("session id must be a number"))?,
                );
                i += 2;
            }
            "--goal" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| HarnessError::other("--goal needs a text value"))?;
                goal = Some(v.clone());
                i += 2;
            }
            other => {
                return Err(HarnessError::other(format!(
                    "unknown option '{other}' (try: harness help)"
                )))
            }
        }
    }

    let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
    register_config_secrets(&cfg, &mut rt.redactor);
    let store = SessionStore::new(rt.paths.clone(), rt.redactor.clone());

    let meta = match session_id {
        Some(id) => {
            let mut m = store.load_meta(id)?;
            let cwd = std::env::current_dir()
                .map_err(|e| HarnessError::io("current_dir", e))?;
            let cwd_canon = std::fs::canonicalize(&cwd).unwrap_or(cwd);
            if cwd_canon.display().to_string() != m.project_root {
                // Never silently redirect: show both and stop (interactive confirm lands in Phase 3+).
                return Err(HarnessError::Session(format!(
                    "session {id} belongs to a different project root:\n  recorded: {}\n  current:  {}\nrun the harness from the recorded directory, or create a new session there",
                    m.project_root,
                    cwd_canon.display()
                )));
            }
            // Re-apply session-local mode override, if any.
            if let Some(mode) = mode {
                m.mode = mode;
                store.write_meta(&m)?;
            }
            store.append_event(
                id,
                "session_resumed",
                Json::obj(vec![("mode", Json::str(m.mode.key()))]),
            )?;
            m
        }
        None => {
            let cwd = std::env::current_dir()
                .map_err(|e| HarnessError::io("current_dir", e))?;
            let m = store.create(&cwd, mode.unwrap_or(cfg.general.default_mode))?;
            store.append_event(
                m.id,
                "session_created",
                Json::obj(vec![
                    ("project_root", Json::str(&m.project_root)),
                    ("mode", Json::str(m.mode.key())),
                ]),
            )?;
            if let Some(g) = &goal {
                store.append_event(m.id, "goal_set", Json::obj(vec![("goal", Json::str(g))]))?;
            }
            m
        }
    };

    println!("harness {VERSION} — session {}", meta.id);
    println!("project_root: {}", meta.project_root);
    println!("mode: {}", meta.mode);
    for role in Role::ALL {
        let a = cfg.agent(role);
        println!(
            "agent {:<7}: {} ({})",
            role.key(),
            if a.effective_enabled() { "enabled" } else { "not configured" },
            a.model.as_deref().unwrap_or("-")
        );
    }
    if !meta.overrides.is_empty() {
        println!("session overrides: {}", meta.overrides.len());
    }
    println!("note: the interactive orchestration loop arrives in later phases; this command created/resumed the session record.");

    rt.log.info(
        "cli.start",
        vec![
            ("session", Json::uint(meta.id as usize)),
            ("mode", Json::str(meta.mode.key())),
        ],
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// chat (Phase 2: model client smoke path — no tools yet)
// ---------------------------------------------------------------------------

fn cmd_chat(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let mut role: Option<Role> = None;
    let mut system: Option<String> = None;
    let mut stream = true;
    let mut json_out = false;
    let mut demo_tool = false;
    let mut max_retries: u32 = 2;
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--system" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| HarnessError::other("--system needs a text value"))?;
                system = Some(v.clone());
                i += 2;
            }
            "--no-stream" => {
                stream = false;
                i += 1;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--demo-tool" => {
                demo_tool = true;
                i += 1;
            }
            "--max-retries" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| HarnessError::other("--max-retries needs a number"))?;
                max_retries = v
                    .parse()
                    .map_err(|_| HarnessError::other("--max-retries must be a number"))?;
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(HarnessError::other(format!(
                    "unknown option '{other}' for chat (try: harness help)"
                )));
            }
            word => {
                if role.is_none() {
                    role = Some(word.parse()?);
                } else {
                    parts.push(word.to_string());
                }
                i += 1;
            }
        }
    }
    let role = role.ok_or_else(|| {
        HarnessError::other("usage: harness chat <planner|manager|coder> <message> [--system TEXT] [--no-stream] [--json]")
    })?;
    if parts.is_empty() {
        return Err(HarnessError::other(
            "chat needs a message: harness chat <role> <message>",
        ));
    }
    let prompt = parts.join(" ");

    let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
    register_config_secrets(&cfg, &mut rt.redactor);
    let agent = cfg.agent(role);
    if !agent.effective_enabled() {
        return Err(HarnessError::other(format!(
            "agent '{}' is not configured or disabled (set agents.{}.base_url and model in {})",
            role.key(),
            role.key(),
            rt.paths.config_file().display()
        )));
    }
    let client = ModelClient::from_agent(agent).ok_or_else(|| {
        HarnessError::other(format!("agent '{}' has no usable model configuration", role.key()))
    })?;
    let mut messages = Vec::new();
    if let Some(sys) = system {
        messages.push(ChatMessage::system(sys));
    }
    messages.push(ChatMessage::user(prompt.clone()));
    let mut tools = Vec::new();
    if demo_tool {
        // A single sample tool, used by the Phase 2 live smoke test to verify
        // tool-call parsing on both wire protocols. Tool execution (the
        // permission-gated dispatcher) arrives in Phase 5.
        tools.push(ToolDef {
            name: "get_weather".into(),
            description: "Get the current weather for a city".into(),
            parameters: Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        (
                            "city",
                            Json::obj(vec![
                                ("type", Json::str("string")),
                                ("description", Json::str("City name, e.g. Melbourne")),
                            ]),
                        ),
                    ]),
                ),
                ("required", Json::Arr(vec![Json::str("city")])),
            ]),
        });
    }
    let req = ModelClient::request_for_agent(agent, messages, tools)
        .ok_or_else(|| HarnessError::other("agent has no model"))?;

    let policy = RetryPolicy {
        max_retries,
        ..RetryPolicy::default()
    };

    let started = std::time::Instant::now();
    let mut streamed_text = String::new();
    let mut thinking_noted = false;

    let result: std::result::Result<harness::client::ChatResponse, ChatError> = if stream {
        // Streaming with "retry only before any output" semantics.
        let mut attempt: u32 = 0;
        loop {
            let mut got_output = false;
            let mut on_event = |ev: &StreamEvent| -> bool {
                match ev {
                    StreamEvent::Content(text) => {
                        if !got_output && !json_out {
                            if thinking_noted {
                                // The [thinking…] signal went to stderr; put
                                // the answer on its own stdout line anyway.
                                let _ = std::io::Write::flush(&mut std::io::stdout());
                            }
                            print!("[{}] ", role.key());
                            use std::io::Write as _;
                            let _ = std::io::stdout().flush();
                        }
                        got_output = true;
                        streamed_text.push_str(text);
                        if !json_out {
                            print!("{text}");
                            use std::io::Write as _;
                            let _ = std::io::stdout().flush();
                        }
                        true
                    }
                    StreamEvent::Thinking { chars: _ } => {
                        // Private reasoning text is never shown; one quiet
                        // signal while the model is still thinking.
                        if !thinking_noted && !json_out {
                            thinking_noted = true;
                            eprint!("[thinking…]");
                        }
                        got_output = true;
                        true
                    }
                    StreamEvent::ToolCall(tc) => {
                        got_output = true;
                        if !json_out {
                            println!("\n[tool call] {} {}", tc.name, tc.arguments.to_string_compact());
                        }
                        true
                    }
                    StreamEvent::Done(_) => true,
                }
            };
            match client.chat_stream(&req, &mut on_event) {
                Ok(r) => break Ok(r),
                Err(e) => {
                    if got_output || !e.is_retryable() || attempt >= policy.max_retries {
                        break Err(e);
                    }
                    attempt += 1;
                    let delay = policy.delay_for(attempt);
                    eprintln!(
                        "harness: retry {attempt}/{} after {} ms: {}",
                        policy.max_retries, delay, e
                    );
                    if delay > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                    streamed_text.clear();
                }
            }
        }
    } else {
        ModelClient::with_retry(
            &policy,
            || client.chat(&req),
            || false,
            |attempt, delay, e| {
                eprintln!(
                    "harness: retry {attempt}/{} after {} ms: {}",
                    policy.max_retries, delay, e
                );
            },
        )
    };
    let elapsed = started.elapsed();

    match result {
        Ok(resp) => {
            if json_out {
                let out = Json::obj(vec![
                    ("role", Json::str(role.key())),
                    ("model", Json::str(&resp.model)),
                    ("content", Json::str(&resp.content)),
                    ("finish_reason", Json::str(&resp.finish_reason)),
                    ("truncated", Json::bool(resp.was_truncated())),
                    ("thought", Json::bool(resp.thought)),
                    ("thought_chars", Json::uint(resp.thought_chars)),
                    ("tool_calls", Json::Arr(resp.tool_calls.iter().map(|tc| {
                        Json::obj(vec![
                            ("id", Json::str(&tc.id)),
                            ("name", Json::str(&tc.name)),
                            ("arguments", tc.arguments.clone()),
                        ])
                    }).collect())),
                    ("prompt_tokens", Json::uint(resp.usage.prompt_tokens as usize)),
                    ("completion_tokens", Json::uint(resp.usage.completion_tokens as usize)),
                    ("elapsed_ms", Json::uint(elapsed.as_millis() as usize)),
                ]);
                // Redact any secret that a model might have echoed back.
                println!("{}", rt.redactor.redact(&out.to_string_compact()));
            } else {
                if !stream {
                    println!("[{}] {}", role.key(), resp.content);
                } else {
                    println!();
                }
                println!(
                    "model: {}  finish: {}  tokens: {} in / {} out  elapsed: {:.1}s",
                    resp.model,
                    resp.finish_reason,
                    resp.usage.prompt_tokens,
                    resp.usage.completion_tokens,
                    elapsed.as_secs_f64()
                );
            }
            if resp.thought && !json_out {
                println!(
                    "note: private reasoning omitted ({} chars)",
                    resp.thought_chars
                );
            }
            if resp.was_truncated() {
                eprintln!(
                    "warning: output was truncated (finish_reason=length) — raise max_output_tokens to get the full answer"
                );
            }
            for tc in &resp.tool_calls {
                eprintln!(
                    "tool call requested: {} {} (tool execution lands in Phase 5)",
                    tc.name,
                    tc.arguments.to_string_compact()
                );
            }
            rt.log.info(
                "chat.ok",
                vec![
                    ("role", Json::str(role.key())),
                    ("model", Json::str(&resp.model)),
                    ("finish", Json::str(&resp.finish_reason)),
                    ("elapsed_ms", Json::uint(elapsed.as_millis() as usize)),
                ],
            );
            Ok(())
        }
        Err(e) => {
            let msg = format!("{}: {e}", role.key());
            rt.log.warn("chat.error", vec![("error", Json::str(&rt.redactor.redact(&msg)))]);
            Err(HarnessError::other(rt.redactor.redact(&msg)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::log::{Level, LogSink};

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_000), (2022, 1, 8));
        assert_eq!(format_ts(0), "1970-01-01 00:00:00Z");
        // 2026-12-15T00:00:00Z = 1797292800
        assert_eq!(format_ts(1_797_292_800), "2026-12-15 00:00:00Z");
    }

    #[test]
    fn level_use_keeps_import_honest() {
        assert_eq!(Level::Info.key(), "info");
        let _ = LogSink::Null;
    }
}
