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
use harness::locks;
use harness::log::Logger;
use harness::repl::{Repl, ReplOptions};
use harness::mcp;
use harness::orchestrator::{Orchestrator, RunOptions};
use harness::paths::{self, HarnessPaths};
use harness::redact::Redactor;
use harness::roles::{self, RolePolicy};
use harness::session::{SessionMeta, SessionStore};
use harness::toml::EnvLookup;
use harness::types::{PermissionMode, Role};
use harness::workspace::{self, CreateOutcome, WorkspaceInfo, WorkspaceKind};
use std::io::{BufRead, Write};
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

    // ---- bare invocation -------------------------------------------------
    // On a terminal this opens the session in the full-screen TUI; piped or
    // scripted invocation (`harness | …`, no TTY) keeps printing the help.
    if args.is_empty() {
        if is_tty(0) && is_tty(1) {
            return cmd_start(&mut rt, &[]);
        }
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
        "roles" => cmd_roles(&mut rt, &args[1..]),
        "run" => cmd_run(&mut rt, &args[1..]),
        "mcp" => cmd_mcp(&mut rt, &args[1..]),
        "skills" => cmd_skills(&mut rt, &args[1..]),
        "workspace" => cmd_workspace(&mut rt, &args[1..]),
        "clean" => cmd_clean(&mut rt, &args[1..]),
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
            [--tui | --repl] [--json] [--yes]
    harness init                    Create ~/.harness layout (idempotent)
    harness config check            Validate config.toml and show a summary
    harness session new             Create a numbered session for the current directory
    harness session list            List saved sessions
    harness session show N          Show session metadata and recent events
    harness workspace create --session N --task NAME [--in-place] [--yes]
                                    Create an isolated task workspace (Git worktree +
                                    dirty overlay, or non-Git copy; refuses over cap)
    harness workspace list [--session N]     List task workspaces
    harness workspace show --session N --task NAME   Show a workspace record + baseline
    harness workspace changes --session N --task NAME  List changes vs the baseline
    harness workspace promote --session N --task NAME [--all | --file PATH]... [--yes]
                                    Promote selected task changes into the project
                                    (conflicts are listed and never clobbered)
    harness clean [--session N] [--yes]      Prune task workspaces (asks first)
    harness roles [show <role>] [--project DIR]
                                    Show role capabilities and loaded instructions
    harness mcp list [--discover]    List configured MCP servers (and their tools)
    harness skills [list|show NAME]  List skills under ~/.harness/Skills (SKILL.md)
    harness run <planner|manager|coder> <message...> [--session N] [--task NAME]
                [--yes] [--json]    Run a role through the orchestrator (Phase 6)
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
    NO_COLOR       Disable colours in the TUI

SESSION UI:
    On an interactive terminal `harness` opens the full-screen chat TUI
    (scrollable transcript, input line with history, approval modal).
    --repl keeps the plain line-oriented loop; --json emits JSON events.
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
                "permissions.allow_workspace_writes: {}",
                cfg.permissions.allow_workspace_writes
            );
            println!(
                "permissions.allow_configured_checks: {}",
                cfg.permissions.allow_configured_checks
            );
            println!(
                "permissions.allow_readonly_shell: {}",
                cfg.permissions.allow_readonly_shell
            );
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
    let mut yes = false;
    let mut repl_flag = false;
    let mut tui_flag = false;
    let mut json_flag = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tui" => {
                tui_flag = true;
                i += 1;
            }
            "--repl" => {
                repl_flag = true;
                i += 1;
            }
            "--json" => {
                json_flag = true;
                i += 1;
            }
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
            "--yes" => {
                yes = true;
                i += 1;
            }
            other => {
                return Err(HarnessError::other(format!(
                    "unknown option '{other}' (try: harness help)"
                )))
            }
        }
    }
    if tui_flag && json_flag {
        return Err(HarnessError::other(
            "--tui and --json cannot be combined (use --repl --json for JSON events)",
        ));
    }
    if tui_flag && (!is_tty(0) || !is_tty(1)) {
        return Err(HarnessError::other(
            "--tui needs an interactive terminal on stdin and stdout; use --repl for scripted input",
        ));
    }

    let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
    register_config_secrets(&cfg, &mut rt.redactor);
    let store = SessionStore::new(rt.paths.clone(), rt.redactor.clone());
    let cwd = std::env::current_dir().map_err(|e| HarnessError::io("current_dir", e))?;
    let cwd_canon = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());

    let meta = match session_id {
        Some(id) => {
            let mut m = store.load_meta(id)?;
            if cwd_canon.display().to_string() != m.project_root {
                // `/session <n>` from another directory: show both paths and
                // require explicit `y`; never silently redirect.
                println!("session {id} belongs to a different project root:");
                println!("  recorded: {}", m.project_root);
                println!("  current:  {}", cwd_canon.display());
                let ok = if yes { true } else { confirm("open session from here anyway? [y/N] ")? };
                if !ok {
                    return Err(HarnessError::Session(format!(
                        "session {id} belongs to a different project root:\n  recorded: {}\n  current:  {}\nrun the harness from the recorded directory, or create a new session there",
                        m.project_root,
                        cwd_canon.display()
                    )));
                }
                // Recorded project root is kept; resume context notes this cwd.
                store.append_event(
                    id,
                    "session_opened_from_other_dir",
                    Json::obj(vec![
                        ("cwd", Json::str(&cwd_canon.display().to_string())),
                        ("project_root", Json::str(&m.project_root)),
                    ]),
                )?;
            }
            // Re-apply session-local mode override, if any.
            if let Some(mode) = mode {
                m.mode = mode;
                store.write_meta(&m)?;
            }
            // Project lock: another live session on the same project must be
            // confirmed explicitly; stale locks are taken over silently.
            acquire_project_lock(rt, std::path::Path::new(&m.project_root), id, yes)?;
            m = store.touch_open(id, &cwd)?;
            store.append_event(
                id,
                "session_resumed",
                Json::obj(vec![("mode", Json::str(m.mode.key()))]),
            )?;
            m
        }
        None => {
            let m = store.create(&cwd, mode.unwrap_or(cfg.general.default_mode))?;
            acquire_project_lock(rt, std::path::Path::new(&m.project_root), m.id, yes)?;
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

    let stdin_is_tty = is_tty(0);
    // Full-screen TUI: explicitly with `--tui`, or by default on an
    // interactive terminal (never with `--json`, and `--repl` opts out).
    let want_tui = !json_flag
        && (tui_flag || (!repl_flag && stdin_is_tty && is_tty(1)));
    if want_tui {
        // (stdin/stdout tty-ness is checked before the session is opened.)
        // Keep the TUI frame intact: log records go to a file instead of
        // stderr while the alternate screen is active.
        let log_path = rt.paths.root.join("logs").join("harness.log");
        let tui_log = Logger::new(rt.log.level(), harness::log::LogSink::File(log_path), rt.redactor.clone());
        tui_log.info(
            "cli.start",
            vec![
                ("session", Json::uint(meta.id as usize)),
                ("mode", Json::str(meta.mode.key())),
            ],
        );
        let agent_lines = tui_agent_lines(&cfg);
        let mut state = harness::tui::TuiState::new(
            VERSION,
            meta.id,
            &meta.project_root,
            meta.mode.key(),
            agent_lines,
            goal.clone().or_else(|| meta.note.clone()).as_deref(),
        );
        let mut repl = Repl::new(
            rt.paths.clone(),
            rt.env.clone(),
            rt.redactor.clone(),
            cfg,
            store.clone(),
            meta.id,
            std::path::PathBuf::from(&meta.project_root),
            meta.mode,
            goal.clone().or_else(|| meta.note.clone()),
            ReplOptions {
                auto_yes: yes,
                json: false,
                // The TUI renders its own header/input line; suppress the
                // line-mode banner and `harness[n] >` prompt writes.
                interactive: false,
            },
        );
        let (events_tx, events_rx) = std::sync::mpsc::channel::<harness::tui::TuiEvent>();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        repl.set_tui_sink(events_tx.clone());
        let worker_events = events_tx.clone();
        let worker = std::thread::spawn(move || {
            let mut out = harness::tui::TuiWriter::new(worker_events.clone());
            let result = repl.run_from_channel(cmd_rx, &mut out);
            let _ = worker_events.send(harness::tui::TuiEvent::Exited);
            result
        });
        let result = harness::tui::run_tui(&mut state, events_rx, cmd_tx);
        // If the TUI stopped (e.g. its input closed) the worker may still be
        // winding down; the `/quit` sent by run_tui unblocks it.
        let _ = worker.join();
        let _ = locks::release(&rt.paths, std::path::Path::new(&meta.project_root), meta.id);
        return result.map(|_| ());
    }

    print_session_open_summary(rt, &cfg, &store, &meta);
    rt.log.info(
        "cli.start",
        vec![
            ("session", Json::uint(meta.id as usize)),
            ("mode", Json::str(meta.mode.key())),
        ],
    );
    // Enter the interactive line-oriented session loop when attached to a
    // terminal (or when `--repl` is passed explicitly, e.g. piped tests).
    if stdin_is_tty || repl_flag {
        let mut repl = Repl::new(
            rt.paths.clone(),
            rt.env.clone(),
            rt.redactor.clone(),
            cfg,
            store.clone(),
            meta.id,
            std::path::PathBuf::from(&meta.project_root),
            meta.mode,
            goal.clone().or_else(|| meta.note.clone()),
            ReplOptions {
                auto_yes: yes,
                json: json_flag,
                interactive: stdin_is_tty,
            },
        );
        // Commands arrive on a channel from a stdin reader thread so the main
        // thread can serve `/cancel` and `/status` while work is in flight.
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if cmd_tx.send(line.clone()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let mut out = std::io::stdout();
        let result = repl.run_from_channel(cmd_rx, &mut out);
        let _ = locks::release(&rt.paths, std::path::Path::new(&meta.project_root), meta.id);
        return result.map(|_| ());
    }
    // Non-interactive invocation (no TTY): show status and exit. The CLI
    // process is short-lived: release the lock on exit.
    let _ = locks::release(&rt.paths, std::path::Path::new(&meta.project_root), meta.id);
    Ok(())
}

/// True when the given file descriptor is a terminal (libc `isatty`).
fn is_tty(fd: i32) -> bool {
    extern "C" {
        fn isatty(fd: i32) -> i32;
    }
    unsafe { isatty(fd) == 1 }
}

/// Ask a yes/no question on stdin; only an explicit `y` confirms.
fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| HarnessError::io("read confirmation", e))?;
    let answer = line.trim().to_lowercase();
    Ok(answer == "y")
}

/// Acquire the project lock for `session`, confirming with the user when
/// another live session holds it.
fn acquire_project_lock(rt: &Runtime, project_root: &std::path::Path, session: u32, yes: bool) -> Result<()> {
    match locks::inspect(&rt.paths, project_root, session) {
        locks::LockState::Free | locks::LockState::Stale(_) | locks::LockState::HeldBySelf(_) => {}
        locks::LockState::HeldByOther(info) => {
            eprintln!(
                "warning: another session is open on this project (session {}, pid {}).",
                info.session, info.pid
            );
            let ok = if yes {
                true
            } else {
                confirm(&format!(
                    "continue anyway and take over the project lock? [y/N] "
                ))?
            };
            if !ok {
                return Err(HarnessError::Session(format!(
                    "project is locked by session {} (pid {}); refusing to open a second session (use --yes to confirm)",
                    info.session, info.pid
                )));
            }
            rt.log.warn(
                "lock.takeover",
                vec![
                    ("session", Json::uint(session as usize)),
                    ("held_by_session", Json::uint(info.session as usize)),
                ],
            );
        }
    }
    locks::acquire(&rt.paths, project_root, session)?;
    Ok(())
}

/// Compact agent summary lines for the TUI header block.
fn tui_agent_lines(cfg: &Config) -> Vec<String> {
    Role::ALL
        .iter()
        .map(|role| {
            let a = cfg.agent(*role);
            format!(
                "agent {:<7}: {} ({})",
                role.key(),
                if a.effective_enabled() {
                    "enabled"
                } else {
                    "not configured"
                },
                a.model.as_deref().unwrap_or("-")
            )
        })
        .collect()
}

/// Summary shown when a session is opened (resume context, Phase 3).
fn print_session_open_summary(rt: &Runtime, cfg: &Config, store: &SessionStore, meta: &SessionMeta) {
    println!("harness {VERSION} — session {}", meta.id);
    println!("project_root: {}", meta.project_root);
    println!("mode: {}", meta.mode);
    println!("status: {}", meta.status);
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
    // Resume context: where the session was last opened from, last activity,
    // retained task workspaces, pending (session-local) approvals.
    if let Some(cwd) = &meta.last_cwd {
        println!("last_cwd: {cwd}");
    }
    println!("last activity: {}", format_ts(meta.updated_at));
    if !meta.workspaces.is_empty() {
        println!("task workspaces: {}", meta.workspaces.len());
        for w in &meta.workspaces {
            let abs = rt.paths.root.join(w);
            let kind = workspace::read_workspace_info(&abs)
                .map(|i| i.kind.key().to_string())
                .unwrap_or_else(|_| "missing".into());
            println!("  {w} ({kind})");
        }
    }
    match store.load_approvals(meta.id) {
        Ok(list) if !list.is_empty() => {
            println!("pending approvals (session-local A): {}", list.len());
            for a in list.iter().take(10) {
                println!("  {} {}", a.tool, a.target);
            }
        }
        _ => {}
    }
    println!("type /help in the session for commands (/goal, /grind <duration>, /plan, /session <n>, /status, /cancel).");
}


// ---------------------------------------------------------------------------
// roles (Phase 4: role policies and instruction loading)
// ---------------------------------------------------------------------------

fn cmd_roles(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let mut project: Option<String> = None;
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = Some(
                    args.get(i + 1)
                        .ok_or_else(|| HarnessError::other("--project needs a directory"))?
                        .clone(),
                );
                i += 2;
            }
            w => {
                words.push(w.to_string());
                i += 1;
            }
        }
    }
    let project_root = match project {
        Some(p) => std::fs::canonicalize(&p).unwrap_or_else(|_| std::path::PathBuf::from(p)),
        None => std::env::current_dir().map_err(|e| HarnessError::io("current_dir", e))?,
    };
    let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
    register_config_secrets(&cfg, &mut rt.redactor);

    match words.first().map(|s| s.as_str()) {
        None => {
            for role in Role::ALL {
                let policy = RolePolicy::for_role(role);
                let agent = cfg.agent(role);
                println!("role: {}", role.key());
                println!("  capabilities: {}", policy.summary());
                println!(
                    "  configured allowlist: {}",
                    agent.tool_allowlist.join(", ")
                );
                // The configured allowlist may only narrow the hard set.
                let eff: Vec<&str> = policy
                    .effective_tools(&agent.tool_allowlist)
                    .iter()
                    .map(|t| t.name())
                    .collect();
                println!("  effective tools: {}", eff.join(", "));
                let ins = roles::load_role_instructions(&rt.paths, role, &project_root)?;
                let origins: Vec<String> = ins
                    .origins()
                    .iter()
                    .map(|(kind, origin)| format!("{kind}={origin}"))
                    .collect();
                println!("  instructions: {}", origins.join(" < "));
            }
            Ok(())
        }
        Some("show") => {
            let role: Role = words
                .get(1)
                .ok_or_else(|| HarnessError::other("usage: harness roles show <planner|manager|coder>"))?
                .parse()?;
            let ins = roles::load_role_instructions(&rt.paths, role, &project_root)?;
            println!("{}", ins.system_prompt());
            Ok(())
        }
        Some(other) => Err(HarnessError::other(format!(
            "unknown 'roles {other}' (try: harness roles | harness roles show <role>)"
        ))),
    }
}


// ---------------------------------------------------------------------------
// mcp (Phase 5: MCP server configuration and tool discovery)
// ---------------------------------------------------------------------------

fn cmd_mcp(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("list");
    match sub {
        "list" => {
            let discover = args.iter().any(|a| a == "--discover");
            let servers = mcp::load_servers(&rt.paths, &rt.env)?;
            if servers.is_empty() {
                println!(
                    "no MCP servers configured (add entries to {})",
                    rt.paths.mcp_servers_file().display()
                );
                return Ok(());
            }
            for s in &servers {
                let transport = if s.is_stdio() {
                    format!(
                        "stdio: {} {}",
                        s.command.clone().unwrap_or_default(),
                        s.args.join(" ")
                    )
                } else {
                    format!("url: {} (not supported in V1)", s.url.clone().unwrap_or_default())
                };
                println!(
                    "server: {}  [{}]  timeout={}s",
                    s.name,
                    transport.trim(),
                    s.timeout_seconds
                );
                for t in &s.tool_classes {
                    println!("  class: {} = {}", t.tool, t.class.key());
                }
                if discover {
                    match mcp::discover_tools(s, None) {
                        Ok(tools) => {
                            for t in &tools {
                                println!(
                                    "  tool: {} ({})  class={}",
                                    t.name,
                                    t.wire_name(),
                                    t.class.map(|c| c.key()).unwrap_or("undeclared → ask")
                                );
                            }
                        }
                        Err(e) => println!("  (discovery failed: {})", rt.redactor.redact(&e.to_string())),
                    }
                }
            }
            Ok(())
        }
        other => Err(HarnessError::other(format!(
            "unknown 'mcp {other}' (try: harness mcp list [--discover])"
        ))),
    }
}


// ---------------------------------------------------------------------------
// run (Phase 6: orchestrator — Planner, Manager → Coder, verification)
// ---------------------------------------------------------------------------

/// UI for `harness run`: the shared line/JSON activity view.
type CliUi = harness::ui::LineUi;

fn cmd_run(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let mut role: Option<Role> = None;
    let mut session_id: Option<u32> = None;
    let mut task: Option<String> = None;
    let mut yes = false;
    let mut json_out = false;
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                let v = args.get(i + 1).ok_or_else(|| HarnessError::other("--session needs a number"))?;
                session_id = Some(v.parse().map_err(|_| HarnessError::other("session id must be a number"))?);
                i += 2;
            }
            "--task" => {
                let v = args.get(i + 1).ok_or_else(|| HarnessError::other("--task needs a name"))?;
                task = Some(v.clone());
                i += 2;
            }
            "--yes" => {
                yes = true;
                i += 1;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            other if other.starts_with("--") => {
                return Err(HarnessError::other(format!("unknown option '{other}' for run")));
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
        HarnessError::other("usage: harness run <planner|manager|coder> <message...> [--session N] [--task NAME] [--yes] [--json]")
    })?;
    if parts.is_empty() {
        return Err(HarnessError::other("run needs a message"));
    }
    let message = parts.join(" ");

    let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
    register_config_secrets(&cfg, &mut rt.redactor);
    let store = SessionStore::new(rt.paths.clone(), rt.redactor.clone());

    let meta = match session_id {
        Some(id) => store.load_meta(id)?,
        None => {
            let cwd = std::env::current_dir().map_err(|e| HarnessError::io("current_dir", e))?;
            store.create(&cwd, cfg.general.default_mode)?
        }
    };
    let project_root = std::path::PathBuf::from(&meta.project_root);
    if !project_root.is_dir() {
        return Err(HarnessError::other(format!(
            "session {} project root no longer exists: {}",
            meta.id, meta.project_root
        )));
    }
    // `run` is one non-interactive process: acquire the project lock for the
    // duration so a concurrent session sees it held, and release on exit.
    acquire_project_lock(rt, &project_root, meta.id, yes)?;

    let options = RunOptions {
        auto_yes: yes,
        task: task.unwrap_or_else(|| "task".into()),
        ..RunOptions::default()
    };
    let mut orch = Orchestrator::new(
        rt.paths.clone(),
        &rt.env,
        cfg,
        store.clone(),
        meta.id,
        project_root.clone(),
        meta.mode,
        rt.redactor.clone(),
        options,
    )?;
    orch.load_approvals()?;
    let mut ui = CliUi::new(json_out, yes, rt.redactor.clone());

    let result: Result<()> = (|| {
        match role {
            Role::Planner => {
                let out = orch.run_planner(&message, &mut ui)?;
                if !json_out {
                    println!("\n\n[planner done]");
                    if out.written.is_empty() {
                        println!("no plan files were written under Plans/");
                    } else {
                        println!("plan files written: {}", out.written.join(", "));
                    }
                } else {
                    println!(
                        "{}",
                        Json::obj(vec![
                            ("event", Json::str("planner_done")),
                            (
                                "written",
                                Json::Arr(out.written.iter().map(Json::str).collect())
                            ),
                        ])
                        .to_string_compact()
                    );
                }
            }
            Role::Coder => {
                let out = orch.run_coder_task(&message, &mut ui)?;
                // Collect the evidence, then promote according to the mode.
                let (applied, conflicts) = orch.promote_after_solve(&mut ui)?;
                if !json_out {
                    println!();
                    println!("\n[coder done] status={} task={}", out.status, out.task);
                    if !applied.is_empty() {
                        println!("promoted: {}", applied.join(", "));
                    }
                } else {
                    println!(
                        "{}",
                        Json::obj(vec![
                            ("event", Json::str("run_done")),
                            ("role", Json::str("coder")),
                            ("status", Json::str(&out.status)),
                            ("task", Json::str(&out.task)),
                            ("applied", Json::Arr(applied.iter().map(Json::str).collect())),
                            ("conflicts", Json::Arr(conflicts.iter().map(Json::str).collect())),
                        ])
                        .to_string_compact()
                    );
                }
            }
            Role::Manager => {
                let out = orch.solve(&message, &mut ui)?;
                let (applied, conflicts) = orch.promote_after_solve(&mut ui)?;
                if !json_out {
                    println!();
                    println!(
                        "\n[manager done] status={} delegations={} task={}",
                        out.status, out.delegations, out.task
                    );
                    if !applied.is_empty() {
                        println!("promoted: {}", applied.join(", "));
                    }
                    if !conflicts.is_empty() {
                        println!("conflicts (not overwritten): {}", conflicts.join(", "));
                    }
                } else {
                    println!(
                        "{}",
                        Json::obj(vec![
                            ("event", Json::str("run_done")),
                            ("role", Json::str("manager")),
                            ("status", Json::str(&out.status)),
                            ("task", Json::str(&out.task)),
                            ("delegations", Json::uint(out.delegations)),
                            ("applied", Json::Arr(applied.iter().map(Json::str).collect())),
                            ("conflicts", Json::Arr(conflicts.iter().map(Json::str).collect())),
                        ])
                        .to_string_compact()
                    );
                }
                println!();
                if !json_out {
                    println!("{}", out.message.trim());
                }
            }
        }
        Ok(())
    })();

    // Release the project lock even on failure.
    let _ = locks::release(&rt.paths, &project_root, meta.id);
    result
}


// ---------------------------------------------------------------------------
// skills (Phase 8: markdown instruction packs under ~/.harness/Skills)
// ---------------------------------------------------------------------------

fn cmd_skills(rt: &mut Runtime, args: &[String]) -> Result<()> {
    match args.first().map(|s| s.as_str()) {
        None | Some("list") => {
            let skills = harness::skills::list_skills(&rt.paths)?;
            if skills.is_empty() {
                println!(
                    "no skills installed (create {}/<name>/SKILL.md)",
                    rt.paths.skills_dir().display()
                );
                return Ok(());
            }
            for s in &skills {
                println!(
                    "skill: {}  — {}{}",
                    s.name,
                    if s.description.is_empty() { "(no description)" } else { &s.description },
                    if s.has_scripts { "  [scripts]" } else { "" }
                );
                println!("  {}", s.path);
            }
            Ok(())
        }
        Some("show") => {
            let name = args
                .get(1)
                .ok_or_else(|| HarnessError::other("usage: harness skills show <name>"))?;
            let s = harness::skills::load_skill(&rt.paths, name)?;
            println!("{}", s.content);
            Ok(())
        }
        Some(other) => Err(HarnessError::other(format!(
            "unknown 'skills {other}' (try: harness skills | harness skills show <name>)"
        ))),
    }
}

// ---------------------------------------------------------------------------
// workspace (Phase 3: isolated task workspaces)
// ---------------------------------------------------------------------------

fn parse_ws_args(args: &[String], flags: &[&str]) -> Result<(Vec<String>, Vec<(String, Option<String>)>)> {
    let mut positional: Vec<String> = Vec::new();
    let mut opts: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with("--") {
            if flags.contains(&a.as_str()) {
                opts.push((a.clone(), None));
                i += 1;
            } else if let Some(v) = args.get(i + 1) {
                opts.push((a.clone(), Some(v.clone())));
                i += 2;
            } else {
                return Err(HarnessError::other(format!(
                    "option '{a}' needs a value"
                )));
            }
        } else {
            positional.push(a.clone());
            i += 1;
        }
    }
    Ok((positional, opts))
}

fn opt_value<'a>(opts: &'a [(String, Option<String>)], name: &str) -> Option<&'a str> {
    opts.iter()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.as_deref())
}

fn opt_all(opts: &[(String, Option<String>)], name: &str) -> Vec<String> {
    opts.iter()
        .filter(|(k, _)| k == name)
        .filter_map(|(_, v)| v.clone())
        .collect()
}

fn has_flag(opts: &[(String, Option<String>)], name: &str) -> bool {
    opts.iter().any(|(k, _)| k == name)
}

fn cmd_workspace(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let cfg = Config::load(&rt.paths.config_file(), &rt.env)?;
    register_config_secrets(&cfg, &mut rt.redactor);
    let store = SessionStore::new(rt.paths.clone(), rt.redactor.clone());
    match args.first().map(|s| s.as_str()) {
        Some("create") => {
            let (_, opts) = parse_ws_args(&args[1..], WS_FLAGS)?;
            let session: u32 = opt_value(&opts, "--session")
                .ok_or_else(|| HarnessError::other("workspace create needs --session N"))?
                .parse()
                .map_err(|_| HarnessError::other("--session must be a number"))?;
            let task = opt_value(&opts, "--task")
                .ok_or_else(|| HarnessError::other("workspace create needs --task NAME"))?
                .to_string();
            let meta = store.load_meta(session)?;
            let project_root = std::path::PathBuf::from(&meta.project_root);
            if !project_root.is_dir() {
                return Err(HarnessError::other(format!(
                    "session {session} project root no longer exists: {}",
                    meta.project_root
                )));
            }
            let in_place = has_flag(&opts, "--in-place");
            if in_place {
                if workspace::is_git_project(&project_root) {
                    return Err(HarnessError::other(
                        "in-place mode is only for non-Git projects; Git projects always use an isolated worktree",
                    ));
                }
                let info = workspace::make_in_place(&rt.paths, session, &task, &project_root)?;
                finish_workspace_create(rt, &store, &cfg, &info, session)?;
                return Ok(());
            }
            let outcome = workspace::create_workspace(
                &rt.paths,
                session,
                &task,
                &project_root,
                cfg.limits.non_git_max_bytes,
                cfg.limits.non_git_max_files,
            )?;
            match outcome {
                CreateOutcome::Created(info) => {
                    finish_workspace_create(rt, &store, &cfg, &info, session)?;
                    Ok(())
                }
                CreateOutcome::TooLarge {
                    bytes,
                    files,
                    max_bytes,
                    max_files,
                } => {
                    Err(HarnessError::other(format!(
                        "refusing to auto-copy this non-Git project: {} bytes / {} files exceeds the limit ({} bytes / {} files).\nChoose explicitly:\n  (a) opt into in-place mode for this session: harness workspace create --session {} --task {} --in-place\n  (b) abort (nothing was copied)",
                        bytes, files, max_bytes, max_files, session, task
                    )))
                }
            }
        }
        Some("list") => {
            let (_, opts) = parse_ws_args(&args[1..], WS_FLAGS)?;
            let sessions: Vec<u32> = match opt_value(&opts, "--session") {
                Some(s) => vec![s.parse().map_err(|_| HarnessError::other("--session must be a number"))?],
                None => store.list_ids()?,
            };
            let mut any = false;
            for sid in sessions {
                for task in workspace::list_tasks(&rt.paths, sid) {
                    any = true;
                    let dir = rt.paths.session_workspaces_dir(sid).join(&task);
                    match workspace::read_workspace_info(&dir) {
                        Ok(info) => {
                            println!(
                                "session {}  task {:<20}  kind {:<13}  created {}  root {}",
                                sid,
                                info.task,
                                info.kind.key(),
                                format_ts(info.created_at),
                                info.project_root
                            );
                        }
                        Err(e) => println!("session {sid}  task {task:<20}  (unreadable: {e})"),
                    }
                }
            }
            if !any {
                println!("no task workspaces yet (use: harness workspace create --session N --task NAME)");
            }
            Ok(())
        }
        Some("show") => {
            let info = load_ws_from_args(rt, &store, &args[1..])?;
            let task_dir = std::path::PathBuf::from(&info.task_dir);
            println!("task workspace: {}", info.task);
            println!("  session: {}", info.session);
            println!("  kind: {}", info.kind.key());
            println!("  project_root: {}", info.project_root);
            println!("  work_dir: {}", info.work_dir);
            println!("  task_dir: {}", info.task_dir);
            if let Some(h) = &info.head_commit {
                println!("  head_commit: {h}");
            }
            println!("  created: {}", format_ts(info.created_at));
            let baseline = workspace::read_baseline(&task_dir)?;
            println!("  baseline: {} recorded file(s), head {:?}", baseline.files.len(), baseline.head_commit);
            let changes = workspace::task_changes(&info, &baseline)?;
            println!("  changes vs baseline: {}", changes.len());
            for c in &changes {
                println!("    {}", workspace::describe_change(&info, c));
            }
            Ok(())
        }
        Some("changes") => {
            let info = load_ws_from_args(rt, &store, &args[1..])?;
            let baseline = workspace::read_baseline(std::path::Path::new(&info.task_dir))?;
            let changes = workspace::task_changes(&info, &baseline)?;
            if changes.is_empty() {
                println!("no changes yet in task '{}' (workspace: {})", info.task, info.work_dir);
            }
            for c in &changes {
                println!("{}", workspace::describe_change(&info, c));
            }
            Ok(())
        }
        Some("promote") => cmd_workspace_promote(rt, &store, &args[1..]),
        Some(other) => Err(HarnessError::other(format!(
            "unknown 'workspace {other}' (try: harness workspace create|list|show|changes|promote)"
        ))),
        None => Err(HarnessError::other(
            "usage: harness workspace create|list|show|changes|promote ...",
        )),
    }
}

fn finish_workspace_create(
    rt: &Runtime,
    store: &SessionStore,
    _cfg: &Config,
    info: &WorkspaceInfo,
    session: u32,
) -> Result<()> {
    let task_dir = std::path::Path::new(&info.task_dir);
    store.record_workspace(session, task_dir)?;
    let baseline = workspace::read_baseline(task_dir)?;
    store.set_baseline(session, baseline.to_json())?;
    store.append_event(
        session,
        "workspace_created",
        Json::obj(vec![
            ("task", Json::str(&info.task)),
            ("kind", Json::str(info.kind.key())),
            ("work_dir", Json::str(&info.work_dir)),
            ("task_dir", Json::str(&info.task_dir)),
        ]),
    )?;
    println!("workspace created: {}", info.task);
    println!("  kind: {}", info.kind.key());
    println!("  project_root: {}", info.project_root);
    println!("  work_dir: {}", info.work_dir);
    println!("  task_dir: {}", info.task_dir);
    if info.kind == WorkspaceKind::InPlace {
        println!("  in-place mode: edits happen directly in the project root; promotion is a no-op");
    } else {
        println!("  (the original project was not modified)");
    }
    rt.log.info(
        "workspace.created",
        vec![
            ("session", Json::uint(session as usize)),
            ("task", Json::str(&info.task)),
            ("kind", Json::str(info.kind.key())),
        ],
    );
    Ok(())
}

/// Flags that never take a value (shared by every workspace subcommand's
/// option parser so helper lookups parse the same way as the command itself).
const WS_FLAGS: &[&str] = &["--all", "--yes", "--in-place"];

fn load_ws_from_args(rt: &Runtime, store: &SessionStore, args: &[String]) -> Result<WorkspaceInfo> {
    let (_, opts) = parse_ws_args(args, WS_FLAGS)?;
    let session: u32 = opt_value(&opts, "--session")
        .ok_or_else(|| HarnessError::other("this workspace command needs --session N"))?
        .parse()
        .map_err(|_| HarnessError::other("--session must be a number"))?;
    let task = opt_value(&opts, "--task")
        .ok_or_else(|| HarnessError::other("this workspace command needs --task NAME"))?;
    let _ = store.load_meta(session)?;
    let dir = workspace::task_dir(&rt.paths, session, task);
    if !dir.join(workspace::WORKSPACE_FILE).is_file() {
        return Err(HarnessError::other(format!(
            "no task workspace '{task}' in session {session} ({})",
            dir.display()
        )));
    }
    workspace::read_workspace_info(&dir)
}

fn cmd_workspace_promote(rt: &mut Runtime, store: &SessionStore, args: &[String]) -> Result<()> {
    let (_, opts) = parse_ws_args(args, WS_FLAGS)?;
    let info = load_ws_from_args(rt, store, args)?;
    if info.kind == WorkspaceKind::InPlace {
        println!(
            "in-place mode: task '{}' edits the project directly; there is nothing to promote",
            info.task
        );
        return Ok(());
    }
    let task_dir = std::path::Path::new(&info.task_dir);
    let baseline = workspace::read_baseline(task_dir)?;
    // Reject unsafe --file paths before anything else (never resolve outside
    // the project root, even when there is nothing to promote).
    let explicit_files = opt_all(&opts, "--file");
    for f in &explicit_files {
        if workspace::clean_rel_path(f).is_none() {
            return Err(HarnessError::other(format!("refusing unsafe path: {f}")));
        }
    }
    let plan = workspace::plan_promotion(&info, &baseline)?;
    if plan.changes.is_empty() {
        println!("no task changes to promote (workspace: {})", info.work_dir);
        return Ok(());
    }
    println!("changes made by task '{}' (vs baseline):", info.task);
    for c in &plan.changes {
        let conflict = plan.conflicts.contains(&c.path);
        println!(
            "  {}{}",
            workspace::describe_change(&info, c),
            if conflict { "  [CONFLICT: original changed since baseline]" } else { "" }
        );
    }
    if !plan.conflicts.is_empty() {
        println!(
            "conflicts (never overwritten automatically): {}",
            plan.conflicts.join(", ")
        );
    }

    // `--file` selects specific paths; `--all` (or `--yes` with no explicit
    // file selection) applies everything non-conflicting without prompting.
    let auto_all = has_flag(&opts, "--all")
        || (has_flag(&opts, "--yes") && explicit_files.is_empty());
    let mut selected: Vec<String> = Vec::new();
    if !explicit_files.is_empty() {
        for f in &explicit_files {
            let norm = workspace::clean_rel_path(f).ok_or_else(|| {
                HarnessError::other(format!("refusing unsafe path: {f}"))
            })?;
            if !plan.changes.iter().any(|c| c.path == norm) {
                return Err(HarnessError::other(format!(
                    "'{f}' is not a change made by this task"
                )));
            }
            if plan.conflicts.contains(&norm) {
                println!("skipping conflicted file: {norm}");
                continue;
            }
            selected.push(norm);
        }
    } else if auto_all {
        selected = plan
            .changes
            .iter()
            .map(|c| c.path.clone())
            .filter(|p| !plan.conflicts.contains(p))
            .collect();
    } else {
        // Interactive per-file prompt (Ask first / Non-destructive semantics).
        let mut apply_all_rest = false;
        for c in &plan.changes {
            if plan.conflicts.contains(&c.path) {
                continue;
            }
            if apply_all_rest {
                selected.push(c.path.clone());
                continue;
            }
            let q = format!(
                "apply {} to the project? [y/N/a]=yes/no/all ",
                workspace::describe_change(&info, c)
            );
            print!("{q}");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut line)
                .map_err(|e| HarnessError::io("read confirmation", e))?;
            match line.trim().to_lowercase().as_str() {
                "y" | "yes" => selected.push(c.path.clone()),
                "a" | "all" => {
                    apply_all_rest = true;
                    selected.push(c.path.clone());
                }
                _ => {}
            }
        }
    }
    if selected.is_empty() {
        println!("nothing selected; the project was not modified");
        return Ok(());
    }
    let report = workspace::promote(&info, &baseline, &selected)?;
    // Keep the session-meta baseline copy in sync with the task baseline.
    if let Ok(updated) = workspace::read_baseline(task_dir) {
        let _ = store.set_baseline(info.session, updated.to_json());
    }
    println!("promoted {} file(s) into {}", report.applied.len(), info.project_root);
    for p in &report.applied {
        println!("  applied {p}");
    }
    if !report.skipped_conflicts.is_empty() {
        println!("skipped (conflicts): {}", report.skipped_conflicts.join(", "));
    }
    if !report.backups.is_empty() {
        println!(
            "backups of overwritten originals: {} ({} file(s))",
            report.backup_dir.as_deref().unwrap_or("?"),
            report.backups.len()
        );
    }
    store.append_event(
        info.session,
        "workspace_promoted",
        Json::obj(vec![
            ("task", Json::str(&info.task)),
            ("applied", Json::Arr(report.applied.iter().map(Json::str).collect())),
            (
                "skipped_conflicts",
                Json::Arr(report.skipped_conflicts.iter().map(Json::str).collect()),
            ),
            (
                "backup_dir",
                Json::str(report.backup_dir.clone().unwrap_or_default()),
            ),
        ]),
    )?;
    rt.log.info(
        "workspace.promoted",
        vec![
            ("session", Json::uint(info.session as usize)),
            ("task", Json::str(&info.task)),
            ("applied", Json::uint(report.applied.len())),
        ],
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// clean (prune task workspaces with confirmation)
// ---------------------------------------------------------------------------

fn cmd_clean(rt: &mut Runtime, args: &[String]) -> Result<()> {
    let (_, opts) = parse_ws_args(args, WS_FLAGS)?;
    let store = SessionStore::new(rt.paths.clone(), rt.redactor.clone());
    let sessions: Vec<u32> = match opt_value(&opts, "--session") {
        Some(s) => vec![s.parse().map_err(|_| HarnessError::other("--session must be a number"))?],
        None => store.list_ids()?,
    };
    let mut targets: Vec<(u32, WorkspaceInfo)> = Vec::new();
    for sid in sessions {
        for task in workspace::list_tasks(&rt.paths, sid) {
            let dir = rt.paths.session_workspaces_dir(sid).join(&task);
            if let Ok(info) = workspace::read_workspace_info(&dir) {
                targets.push((sid, info));
            }
        }
    }
    if targets.is_empty() {
        println!("nothing to clean: no task workspaces");
        return Ok(());
    }
    println!("task workspaces that can be removed:");
    for (sid, info) in &targets {
        println!(
            "  session {}  task {:<20}  kind {:<13}  created {}  {}",
            sid,
            info.task,
            info.kind.key(),
            format_ts(info.created_at),
            info.task_dir
        );
    }
    let yes = has_flag(&opts, "--yes");
    if !yes {
        let ok = confirm(&format!(
            "remove {} task workspace(s)? (the user's project files are not touched) [y/N] ",
            targets.len()
        ))?;
        if !ok {
            println!("aborted; nothing was removed");
            return Ok(());
        }
    }
    let mut removed = 0usize;
    for (sid, info) in &targets {
        workspace::remove_workspace(info)?;
        store.forget_workspace(*sid, std::path::Path::new(&info.task_dir))?;
        store.append_event(
            *sid,
            "workspace_removed",
            Json::obj(vec![
                ("task", Json::str(&info.task)),
                ("task_dir", Json::str(&info.task_dir)),
            ]),
        )?;
        removed += 1;
    }
    println!("removed {removed} task workspace(s)");
    rt.log.info("clean.done", vec![("removed", Json::uint(removed))]);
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
    let mut stream_buf = String::new();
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
                            // Streaming-safe redaction: hold back a tail that
                            // could be the prefix of a secret split across
                            // chunks, and scrub before anything reaches stdout.
                            stream_buf.push_str(text);
                            let out = rt.redactor.take_stream(&mut stream_buf, false);
                            if !out.is_empty() {
                                print!("{out}");
                                use std::io::Write as _;
                                let _ = std::io::stdout().flush();
                            }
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
                            println!(
                                "\n[tool call] {} {}",
                                tc.name,
                                rt.redactor.redact(&tc.arguments.to_string_compact())
                            );
                        }
                        true
                    }
                    StreamEvent::Done(_) => true,
                }
            };
            match client.chat_stream(&req, &mut on_event) {
                Ok(r) => {
                    if !json_out {
                        let tail = rt.redactor.take_stream(&mut stream_buf, true);
                        if !tail.is_empty() {
                            print!("{tail}");
                            use std::io::Write as _;
                            let _ = std::io::stdout().flush();
                        }
                    }
                    break Ok(r);
                }
                Err(e) => {
                    if got_output || !e.is_retryable() || attempt >= policy.max_retries {
                        break Err(e);
                    }
                    attempt += 1;
                    let delay = policy.delay_for(attempt);
                    eprintln!(
                        "harness: retry {attempt}/{} after {} ms: {}",
                        policy.max_retries,
                        delay,
                        rt.redactor.redact(&e.to_string())
                    );
                    if delay > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                    streamed_text.clear();
                    stream_buf.clear();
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
                    println!("[{}] {}", role.key(), rt.redactor.redact(&resp.content));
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
                    rt.redactor.redact(&tc.arguments.to_string_compact())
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
