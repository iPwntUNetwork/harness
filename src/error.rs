//! Error types for the harness foundation.

use std::fmt;

/// Top-level error type used across the harness.
#[derive(Debug)]
pub enum HarnessError {
    /// Configuration file or value is invalid.
    Config(String),
    /// I/O failure with context.
    Io { context: String, source: std::io::Error },
    /// A file is missing.
    NotFound(String),
    /// `.env` file exists but is readable by group/others.
    InsecurePermissions { path: String, mode: u32 },
    /// A session or record could not be found.
    Session(String),
    /// Anything else.
    Other(String),
}

impl HarnessError {
    pub fn config(msg: impl Into<String>) -> Self {
        HarnessError::Config(msg.into())
    }
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        HarnessError::Io {
            context: context.into(),
            source,
        }
    }
    pub fn other(msg: impl Into<String>) -> Self {
        HarnessError::Other(msg.into())
    }
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HarnessError::Config(m) => write!(f, "config error: {m}"),
            HarnessError::Io { context, source } => write!(f, "io error ({context}): {source}"),
            HarnessError::NotFound(p) => write!(f, "not found: {p}"),
            HarnessError::InsecurePermissions { path, mode } => write!(
                f,
                "insecure permissions on {path}: mode {mode:o} is readable by group/others; run: chmod 600 {path}"
            ),
            HarnessError::Session(m) => write!(f, "session error: {m}"),
            HarnessError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for HarnessError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            HarnessError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, HarnessError>;
