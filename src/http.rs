//! HTTP transport built on the `curl` binary.
//!
//! The crate is std-only (no external crates — see the build plan), so model
//! calls are executed by spawning `curl` with:
//! - request headers passed through a `0600` temporary config file (`-K`), so
//!   API keys never appear in the process argument list;
//! - the request body on stdin (`--data-binary @-`);
//! - `--dump-header <tmpfile>` to capture the HTTP status line, then reading
//!   the body from stdout as it arrives (`--no-buffer`), which gives us
//!   streaming for SSE (`data: ...`) and NDJSON (one object per line) alike.
//!
//! Cancellation: the streaming callback may return [`LineAction::Stop`]; the
//! child process is killed and the call returns `HttpError::Cancelled`.
//! Timeouts: `--max-time` bounds the total request; `--connect-timeout`
//! bounds connection setup.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One HTTP request.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_secs: u64,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>, timeout_secs: u64) -> Self {
        HttpRequest {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            timeout_secs,
        }
    }

    pub fn post_json(url: impl Into<String>, body: String, timeout_secs: u64) -> Self {
        HttpRequest {
            method: "POST".into(),
            url: url.into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("Accept".into(), "application/json, text/event-stream, application/x-ndjson".into()),
            ],
            body: Some(body),
            timeout_secs,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAction {
    Continue,
    Stop,
}

#[derive(Debug, Clone)]
pub struct StreamResult {
    pub status: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// `--max-time` expired (curl exit code 28).
    Timeout(String),
    /// Connection/DNS/TLS failure (curl 6, 7, 35, 52, 56, …).
    Connect(String),
    /// Cancelled by the streaming callback.
    Cancelled,
    /// curl exited non-zero with an unclassified code.
    Curl { code: i32, stderr: String },
    /// Local I/O problem (temp files, spawning curl).
    Io(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Timeout(d) => write!(f, "request timed out: {d}"),
            HttpError::Connect(d) => write!(f, "could not reach endpoint: {d}"),
            HttpError::Cancelled => write!(f, "request cancelled"),
            HttpError::Curl { code, stderr } => write!(f, "curl failed (exit {code}): {stderr}"),
            HttpError::Io(d) => write!(f, "http transport error: {d}"),
        }
    }
}

impl std::error::Error for HttpError {}

/// curl-backed HTTP client.
#[derive(Debug, Clone)]
pub struct CurlHttp {
    pub curl_path: String,
}

impl Default for CurlHttp {
    fn default() -> Self {
        CurlHttp::new()
    }
}

impl CurlHttp {
    pub fn new() -> Self {
        let curl_path = std::env::var("HARNESS_CURL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "curl".to_string());
        CurlHttp { curl_path }
    }

    /// Perform a request and collect the full response body.
    pub fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let tmp = TempFiles::new()?;
        let mut child = self.spawn(req, &tmp)?;
        let body = {
            let mut out = String::new();
            if let Some(stdout) = child.stdout.take() {
                let mut reader = BufReader::new(stdout);
                reader
                    .read_to_string(&mut out)
                    .map_err(|e| HttpError::Io(format!("read curl stdout: {e}")))?;
            }
            out
        };
        let (code, stderr) = wait_child(child)?;
        if code != 0 {
            return Err(self.map_exit_code(code, stderr, &tmp));
        }
        let status = tmp.status()?;
        Ok(HttpResponse { status, body })
    }

    /// Perform a request, invoking `on_line` for every line of the response
    /// body as it arrives (lines have `\n` / `\r\n` stripped; empty lines are
    /// not delivered).
    pub fn send_streaming(
        &self,
        req: &HttpRequest,
        on_line: &mut dyn FnMut(&str) -> LineAction,
    ) -> Result<StreamResult, HttpError> {
        self.send_streaming_cancel(req, on_line, None)
    }

    /// Like [`CurlHttp::send_streaming`], but also watches a cancellation flag
    /// while waiting for lines: when it turns true the curl process is killed
    /// immediately (dropping the connection cancels generation server-side),
    /// even if the server has gone silent (e.g. a `/grind` deadline during a
    /// long model wait).
    pub fn send_streaming_cancel(
        &self,
        req: &HttpRequest,
        on_line: &mut dyn FnMut(&str) -> LineAction,
        cancel: Option<&crate::cancel::CancelFlag>,
    ) -> Result<StreamResult, HttpError> {
        let tmp = TempFiles::new()?;
        let mut child = self.spawn(req, &tmp)?;
        let mut stop = false;
        let mut cancelled = false;
        if let Some(stdout) = child.stdout.take() {
            // Read lines on a helper thread and forward them over a channel so
            // the main thread can poll the cancellation flag at 50 ms.
            let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut buf = String::new();
                    match reader.read_line(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {
                            if tx.send(Ok(buf)).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                }
            });
            loop {
                if let Some(c) = cancel {
                    if c.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                }
                match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(Ok(buf)) => {
                        let line = buf.trim_end_matches(['\n', '\r']);
                        if !line.is_empty() && on_line(line) == LineAction::Stop {
                            stop = true;
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(HttpError::Io(format!("read curl stdout: {e}")));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        if stop || cancelled {
            let _ = child.kill();
            let _ = child.wait();
            return Err(HttpError::Cancelled);
        }
        let (code, stderr) = wait_child(child)?;
        if code != 0 {
            return Err(self.map_exit_code(code, stderr, &tmp));
        }
        let status = tmp.status()?;
        Ok(StreamResult { status })
    }

    fn spawn(&self, req: &HttpRequest, tmp: &TempFiles) -> Result<std::process::Child, HttpError> {
        validate_url(&req.url)?;
        tmp.write_headers(&req.headers)?;
        let mut cmd = Command::new(&self.curl_path);
        cmd.arg("--silent")
            .arg("--show-error")
            .arg("--no-buffer")
            .arg("--max-time")
            .arg(req.timeout_secs.max(1).to_string())
            .arg("--connect-timeout")
            .arg(req.timeout_secs.clamp(1, 15).to_string())
            .arg("--request")
            .arg(&req.method)
            .arg("--config")
            .arg(&tmp.cfg_path)
            .arg("--dump-header")
            .arg(&tmp.hdr_path)
            .arg("--url")
            .arg(&req.url);
        if req.body.is_some() {
            cmd.arg("--data-binary").arg("@-");
        }
        cmd.stdin(if req.body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| HttpError::Io(format!("spawn {}: {e}", self.curl_path)))?;
        if let Some(body) = &req.body {
            if let Some(mut stdin) = child.stdin.take() {
                let body = body.clone();
                // Write the body from a thread so a large request cannot
                // deadlock against response reading.
                std::thread::spawn(move || {
                    let _ = stdin.write_all(body.as_bytes());
                });
            }
        }
        Ok(child)
    }

    fn map_exit_code(&self, code: i32, stderr: String, tmp: &TempFiles) -> HttpError {
        let _ = tmp;
        let detail = stderr.trim().to_string();
        match code {
            28 => HttpError::Timeout(if detail.is_empty() {
                "curl --max-time expired".into()
            } else {
                detail
            }),
            // DNS/connect/TLS/partial-transfer/HTTP2-stream failures
            6 | 7 | 16 | 18 | 35 | 52 | 55 | 56 | 92 => HttpError::Connect(detail),
            other => HttpError::Curl {
                code: other,
                stderr: detail,
            },
        }
    }
}

fn wait_child(mut child: std::process::Child) -> Result<(i32, String), HttpError> {
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    let status = child
        .wait()
        .map_err(|e| HttpError::Io(format!("wait curl: {e}")))?;
    let code = status.code().unwrap_or(-1);
    Ok((code, stderr))
}

fn validate_url(url: &str) -> Result<(), HttpError> {
    if url.starts_with("http://") || url.starts_with("https://") {
        Ok(())
    } else {
        Err(HttpError::Io(format!(
            "invalid endpoint URL '{url}' (must start with http:// or https://)"
        )))
    }
}

/// Per-request temporary files: curl config (headers, 0600) and header dump.
struct TempFiles {
    cfg_path: PathBuf,
    hdr_path: PathBuf,
}

impl TempFiles {
    fn new() -> Result<TempFiles, HttpError> {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "harness-curl-{}-{}",
            std::process::id(),
            n
        ));
        let cfg_path = base.with_extension("cfg");
        let hdr_path = base.with_extension("hdr");
        Ok(TempFiles { cfg_path, hdr_path })
    }

    fn write_headers(&self, headers: &[(String, String)]) -> Result<(), HttpError> {
        let mut text = String::new();
        for (name, value) in headers {
            if name.contains('\r') || name.contains('\n') || value.contains('\r') || value.contains('\n')
            {
                return Err(HttpError::Io(
                    "refusing to send header containing CR/LF".into(),
                ));
            }
            text.push_str("header = \"");
            text.push_str(&escape_curl_config(&format!("{name}: {value}")));
            text.push_str("\"\n");
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.cfg_path)
            .map_err(|e| HttpError::Io(format!("write curl config: {e}")))?;
        f.write_all(text.as_bytes())
            .map_err(|e| HttpError::Io(format!("write curl config: {e}")))?;
        Ok(())
    }

    /// HTTP status code from the dumped header file.
    fn status(&self) -> Result<u16, HttpError> {
        let text = fs::read_to_string(&self.hdr_path).unwrap_or_default();
        let code = parse_status_from_headers(&text).ok_or_else(|| {
            HttpError::Io("no HTTP status line received from curl".to_string())
        })?;
        Ok(code)
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.cfg_path);
        let _ = fs::remove_file(&self.hdr_path);
    }
}

fn escape_curl_config(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// Extract the status code from a curl header dump (`HTTP/1.1 200 OK` …).
pub fn parse_status_from_headers(text: &str) -> Option<u16> {
    let mut last: Option<u16> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("HTTP/") {
            // "1.1 200 OK" / "2 200"
            let mut parts = rest.split_whitespace();
            let _version = parts.next();
            if let Some(code) = parts.next().and_then(|c| c.parse::<u16>().ok()) {
                last = Some(code);
            }
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parsing() {
        assert_eq!(parse_status_from_headers("HTTP/1.1 200 OK\r\nX: y\r\n\r\n"), Some(200));
        assert_eq!(parse_status_from_headers("HTTP/2 404\r\n"), Some(404));
        assert_eq!(
            parse_status_from_headers("HTTP/1.1 200 OK\r\n\r\nHTTP/1.1 500 Oops\r\n"),
            Some(500)
        );
        assert_eq!(parse_status_from_headers(""), None);
        assert_eq!(parse_status_from_headers("garbage"), None);
    }

    #[test]
    fn config_escaping() {
        assert_eq!(escape_curl_config("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(
            escape_curl_config("Bearer abc"),
            "Bearer abc"
        );
    }

    #[test]
    fn url_validation() {
        assert!(validate_url("http://127.0.0.1:1/x").is_ok());
        assert!(validate_url("https://host/api/chat").is_ok());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("ftp://x").is_err());
        assert!(validate_url("-oops").is_err());
    }

    #[test]
    fn header_injection_rejected() {
        let tmp = TempFiles::new().unwrap();
        let err = tmp
            .write_headers(&[("X".into(), "a\r\nEvil: 1".into())])
            .unwrap_err();
        assert!(matches!(err, HttpError::Io(_)));
        let err = tmp
            .write_headers(&[("X\nEvil".into(), "a".into())])
            .unwrap_err();
        assert!(matches!(err, HttpError::Io(_)));
    }

    #[test]
    fn connect_failure_maps_to_connect() {
        // Port 1 on localhost is almost certainly closed → curl exit 7.
        let http = CurlHttp::new();
        let req = HttpRequest::get("http://127.0.0.1:1/nope", 5);
        let err = http.send(&req).unwrap_err();
        assert!(
            matches!(err, HttpError::Connect(_)),
            "expected Connect, got {err:?}"
        );
    }
}
