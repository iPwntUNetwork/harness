//! Shared test helpers: a fixture mock server (python3 + `tests/mock_server.py`)
//! replaying recorded endpoint response shapes from `tests/fixtures/mock/`.

#![allow(dead_code)]

use harness::client::{ChatMessage, ChatRequest, ClientConfig, ModelClient};
use harness::json::{self, Json};
use harness::types::Protocol;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------
// Mock server harness
// ---------------------------------------------------------------------------

pub struct Mock {
    child: Child,
    log_file: PathBuf,
    pub base_url: String,
    dir: PathBuf,
}

impl Mock {
    pub fn start(routes: &str) -> Mock {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("harness-mock-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let port_file = dir.join("port");
        let log_file = dir.join("requests.jsonl");
        let cfg_file = dir.join("config.json");
        fs::write(
            &cfg_file,
            format!(
                r#"{{"port": 0, "port_file": {}, "routes": [{}]}}"#,
                json_str(&port_file.display().to_string()),
                routes
            ),
        )
        .unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mock_server.py");
        let child = Command::new("python3")
            .arg(&script)
            .arg("--config")
            .arg(&cfg_file)
            .arg("--log")
            .arg(&log_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn python3 mock server");
        // Wait for the port file.
        let deadline = Instant::now() + Duration::from_secs(10);
        let port = loop {
            if let Ok(text) = fs::read_to_string(&port_file) {
                if let Ok(p) = text.trim().parse::<u16>() {
                    break p;
                }
            }
            assert!(Instant::now() < deadline, "mock server did not write port file");
            std::thread::sleep(Duration::from_millis(20));
        };
        Mock {
            child,
            log_file,
            base_url: format!("http://127.0.0.1:{port}"),
            dir,
        }
    }

    pub fn client(&self, protocol: Protocol) -> ModelClient {
        self.client_with(protocol, None, 10)
    }

    pub fn client_with(&self, protocol: Protocol, api_key: Option<&str>, timeout_secs: u64) -> ModelClient {
        ModelClient::new(ClientConfig {
            base_url: self.base_url.clone(),
            protocol,
            api_key: api_key.map(|s| s.to_string()),
            timeout_secs,
        })
    }

    /// Requests recorded by the server, parsed as JSON.
    pub fn requests(&self) -> Vec<Json> {
        let Ok(text) = fs::read_to_string(&self.log_file) else {
            return Vec::new();
        };
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| json::parse(l).expect("mock log line is JSON"))
            .collect()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// JSON string literal encoder for building route configs in tests.
pub fn json_str(s: &str) -> String {
    Json::str(s).to_string_compact()
}

pub fn fixture(name: &str) -> String {
    json_str(name)
}

pub fn req_json(line: &Json) -> Json {
    let body = line.get("body").and_then(|b| b.as_str()).unwrap_or("");
    json::parse(body).expect("request body is JSON")
}

pub fn route(path: &str, fixture_name: &str, content_type: &str) -> String {
    format!(
        r#"{{"method":"POST","path":{},"content_type":{},"fixture":{}}}"#,
        json_str(path),
        json_str(content_type),
        fixture(fixture_name)
    )
}

pub fn simple_request(protocol_model: &str) -> ChatRequest {
    let mut req = ChatRequest::new(
        protocol_model,
        vec![
            ChatMessage::system("You are terse."),
            ChatMessage::user("Say pong"),
        ],
    );
    req.temperature = Some(0.2);
    req.max_output_tokens = Some(64);
    req
}

