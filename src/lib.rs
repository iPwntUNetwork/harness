//! Agentic Coding Harness — library.
//!
//! Phase 1 foundation: config, environment expansion, secret redaction,
//! logging, paths, and numbered sessions.  See `Plans/agentic-coding-harness-build-plan.md`.

pub mod client;
pub mod config;
pub mod envfile;
pub mod error;
pub mod http;
pub mod json;
pub mod log;
pub mod paths;
pub mod redact;
pub mod session;
pub mod toml;
pub mod types;

pub use error::{HarnessError, Result};
