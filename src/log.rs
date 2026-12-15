//! Structured logging with redaction.
//!
//! Log lines are JSON objects written to stderr (or a log file under
//! `~/.harness/logs/harness.log`), one per line:
//! `{"ts": 1797309384, "level": "info", "event": "config.loaded", ...}`
//!
//! Every rendered line passes through the [`Redactor`] (both the structured
//! values and the raw serialized line), so a secret can never reach a log.
//! `RUST_LOG`-style verbosity: `HARNESS_LOG=error|warn|info|debug|trace`
//! (default `info`).

use crate::json::Json;
use crate::redact::Redactor;
use crate::session::now_unix;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
    Trace = 4,
}

impl Level {
    pub fn key(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }

    pub fn parse(s: &str) -> Option<Level> {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" => Some(Level::Debug),
            "trace" => Some(Level::Trace),
            _ => None,
        }
    }
}

/// Where log lines are written.
#[derive(Debug, Clone)]
pub enum LogSink {
    /// Everything to stderr.
    Stderr,
    /// Everything to a file (append, 0600 created by the caller).
    File(PathBuf),
    /// Human-visible messages (warn+) to stderr; full records to a file.
    Both(PathBuf),
    /// Discard everything (tests).
    Null,
}

/// Logger shared across modules.
#[derive(Debug, Clone)]
pub struct Logger {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    level: Level,
    sink: LogSink,
    redactor: Redactor,
}

impl Logger {
    pub fn new(level: Level, sink: LogSink, redactor: Redactor) -> Logger {
        Logger {
            inner: Arc::new(Inner {
                level,
                sink,
                redactor,
            }),
        }
    }

    /// Logger driven by `HARNESS_LOG` (default info), stderr sink.
    pub fn from_env(redactor: Redactor) -> Logger {
        let level = std::env::var("HARNESS_LOG")
            .ok()
            .and_then(|v| Level::parse(&v))
            .unwrap_or(Level::Info);
        Logger::new(level, LogSink::Stderr, redactor)
    }

    pub fn null() -> Logger {
        Logger::new(Level::Error, LogSink::Null, Redactor::new())
    }

    pub fn level(&self) -> Level {
        self.inner.level
    }

    /// Emit a structured log record.
    pub fn log(&self, level: Level, event: &str, fields: Vec<(&str, Json)>) {
        if level > self.inner.level {
            return;
        }
        let mut obj = Json::Obj(vec![
            ("ts".into(), Json::uint(now_unix() as usize)),
            ("level".into(), Json::str(level.key())),
            ("event".into(), Json::str(event)),
        ]);
        for (k, v) in fields {
            obj.set(k, crate::session::redact_json(&v, &self.inner.redactor));
        }
        let line = self
            .inner
            .redactor
            .redact(&Redactor::redact_bearer(&obj.to_string_compact()));
        self.emit(level, &line);
    }

    fn emit(&self, level: Level, line: &str) {
        match &self.inner.sink {
            LogSink::Null => {}
            LogSink::Stderr => eprintln!("{line}"),
            LogSink::File(path) => append_line(path, line),
            LogSink::Both(path) => {
                append_line(path, line);
                if level <= Level::Warn {
                    eprintln!("{line}");
                }
            }
        }
    }

    pub fn error(&self, event: &str, fields: Vec<(&str, Json)>) {
        self.log(Level::Error, event, fields);
    }
    pub fn warn(&self, event: &str, fields: Vec<(&str, Json)>) {
        self.log(Level::Warn, event, fields);
    }
    pub fn info(&self, event: &str, fields: Vec<(&str, Json)>) {
        self.log(Level::Info, event, fields);
    }
    pub fn debug(&self, event: &str, fields: Vec<(&str, Json)>) {
        self.log(Level::Debug, event, fields);
    }
    pub fn trace(&self, event: &str, fields: Vec<(&str, Json)>) {
        self.log(Level::Trace, event, fields);
    }
}

fn append_line(path: &PathBuf, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_ordering_and_parse() {
        assert!(Level::Error < Level::Warn && Level::Warn < Level::Info);
        assert_eq!(Level::parse("WARN"), Some(Level::Warn));
        assert_eq!(Level::parse("nope"), None);
    }

    #[test]
    fn file_sink_redacts_secrets() {
        let dir = std::env::temp_dir().join(format!("harness-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("harness.log");
        let mut r = Redactor::new();
        r.add("my-secret-token-999");
        let logger = Logger::new(Level::Debug, LogSink::File(path.clone()), r);
        logger.info(
            "model.call",
            vec![
                ("role", Json::str("coder")),
                ("header", Json::str("Bearer my-secret-token-999")),
                ("other", Json::str("Bearer unregistered-token-abc")),
            ],
        );
        logger.debug("dbg", vec![("n", Json::int(1))]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("my-secret-token-999"), "{text}");
        assert!(!text.contains("unregistered-token-abc"), "{text}");
        assert!(text.contains("[REDACTED]"));
        assert_eq!(text.lines().count(), 2);
        // each line is valid JSON
        for line in text.lines() {
            let v = crate::json::parse(line).unwrap();
            assert!(v.get("ts").is_some());
        }
        // level filter respected: a warn logger does not write debug info
        let path2 = dir.join("filtered.log");
        let l2 = Logger::new(Level::Warn, LogSink::File(path2.clone()), Redactor::new());
        l2.info("should.not.appear", vec![]);
        l2.warn("should.appear", vec![]);
        let t2 = std::fs::read_to_string(&path2).unwrap();
        assert!(!t2.contains("should.not.appear"));
        assert!(t2.contains("should.appear"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn null_sink_is_silent() {
        let l = Logger::null();
        l.error("x", vec![("a", Json::str("b"))]);
    }
}
