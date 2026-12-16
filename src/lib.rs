//! Agentic Coding Harness — library.
//!
//! Phase 1 foundation: config, environment expansion, secret redaction,
//! logging, paths, and numbered sessions.  See `Plans/agentic-coding-harness-build-plan.md`.

pub mod agent;
pub mod cancel;
pub mod checks;
pub mod client;
pub mod config;
pub mod envfile;
pub mod error;
pub mod http;
pub mod json;
pub mod locks;
pub mod log;
pub mod mcp;
pub mod orchestrator;
pub mod paths;
pub mod policy;
pub mod proc;
pub mod redact;
pub mod repl;
pub mod roles;
pub mod session;
pub mod skills;
pub mod sha256;
pub mod toml;
pub mod tools;
pub mod tui;
pub mod ui;
pub mod types;
pub mod workspace;

pub use error::{HarnessError, Result};
