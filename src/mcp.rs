//! MCP (Model Context Protocol) servers: configuration and a stdio JSON-RPC
//! client (build plan §2 "Skills, MCPs, and activity view").
//!
//! Configuration lives in `~/.harness/mcp/servers.json`:
//!
//! ```json
//! {
//!   "mcpServers": {
//!     "docs": {
//!       "command": "python3",
//!       "args": ["/path/to/server.py"],
//!       "env": {"TOKEN": "${DOCS_TOKEN}"},
//!       "timeout_seconds": 60,
//!       "tools": {"search": "read_only", "publish": "external"}
//!     }
//!   }
//! }
//! ```
//!
//! (`"servers"` is accepted as an alias for `"mcpServers"`; `${VAR}`
//! references inside `env` values are expanded from the environment and
//! `~/.harness/.env` — never logged.)
//!
//! Transport in V1 is **stdio** (newline-delimited JSON-RPC 2.0). Servers
//! configured with only a `url` are reported as unsupported with a clear
//! message (documented known limitation; no external crates for an HTTP/SSE
//! client).
//!
//! Tool classification: a tool's `annotations.readOnlyHint == true` marks it
//! `read_only`; the server config's `tools` map may classify individual tools
//! as `read_only` | `write` | `external`. Anything undeclared defaults to
//! **ask** in every permission mode (enforced by [`crate::policy`]).

use crate::cancel::CancelFlag;
use crate::error::{HarnessError, Result};
use crate::json::{self, Json};
use crate::paths::{ensure_dir_private, HarnessPaths};
use crate::policy::McpClass;
use crate::toml::{expand_env, EnvLookup};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;

/// One configured MCP tool classification override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolClassOverride {
    pub tool: String,
    pub class: McpClass,
}

/// A configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub url: Option<String>,
    pub timeout_seconds: u64,
    pub tool_classes: Vec<ToolClassOverride>,
}

impl McpServerConfig {
    pub fn is_stdio(&self) -> bool {
        self.command.as_deref().map(|c| !c.trim().is_empty()).unwrap_or(false)
    }

    /// Configured classification override for a tool name, if any.
    pub fn class_for(&self, tool: &str) -> Option<McpClass> {
        self.tool_classes
            .iter()
            .find(|t| t.tool == tool)
            .map(|t| t.class)
    }

    pub fn to_json(&self) -> Json {
        let mut pairs = vec![("name", Json::str(&self.name))];
        if let Some(c) = &self.command {
            pairs.push(("command", Json::str(c)));
        }
        pairs.push((
            "args",
            Json::Arr(self.args.iter().map(Json::str).collect()),
        ));
        if !self.env.is_empty() {
            pairs.push((
                "env",
                Json::Obj(
                    self.env
                        .iter()
                        .map(|(k, _)| (k.clone(), Json::str("[REDACTED]")))
                        .collect(),
                ),
            ));
        }
        if let Some(u) = &self.url {
            pairs.push(("url", Json::str(u)));
        }
        pairs.push(("timeout_seconds", Json::uint(self.timeout_seconds as usize)));
        Json::obj(pairs)
    }
}

/// A tool advertised by an MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub server: String,
    pub name: String,
    pub description: String,
    /// JSON schema for the arguments (as given by the server).
    pub input_schema: Json,
    /// Declared classification: from annotations / server config overrides;
    /// `None` means undeclared → defaults to ask.
    pub class: Option<McpClass>,
}

impl McpTool {
    /// The `mcp:<server>/<tool>` key used in approvals, events and display.
    pub fn full_name(&self) -> String {
        format!("mcp:{}/{}", self.server, self.name)
    }

    /// ToolDef for the model, with the `mcp_<server>_<tool>` wire name.
    pub fn tool_def(&self) -> crate::client::ToolDef {
        let mut desc = self.description.clone();
        if desc.is_empty() {
            desc = format!("MCP tool {} from server {}", self.name, self.server);
        }
        crate::client::ToolDef {
            name: self.wire_name(),
            description: desc,
            parameters: self.input_schema.clone(),
        }
    }

    /// Function name sent to the model (OpenAI-safe: `[A-Za-z0-9_-]`).
    pub fn wire_name(&self) -> String {
        wire_tool_name(&self.server, &self.name)
    }
}

/// MCP call result content item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpContent {
    pub kind: String,
    pub text: String,
}

/// Result of `tools/call`.
#[derive(Debug, Clone, PartialEq)]
pub struct McpCallResult {
    pub content: Vec<McpContent>,
    pub is_error: bool,
    pub structured: Option<Json>,
    pub duration_ms: u64,
}

impl McpCallResult {
    /// Plain text rendering for the model's tool-result message.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for c in &self.content {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&c.text);
        }
        if out.is_empty() {
            if let Some(s) = &self.structured {
                out = s.to_string_compact();
            }
        }
        if self.is_error {
            if out.is_empty() {
                out = "(MCP tool reported an error)".into();
            } else {
                out = format!("ERROR: {out}");
            }
        }
        out
    }
}

/// Sanitize a server/tool name into a model-safe function name:
/// `mcp__<server>__<tool>` with non-alphanumerics collapsed to `_`.
pub fn wire_tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect()
    };
    format!("mcp__{}__{}", clean(server), clean(tool))
}

/// Parse `servers.json` text into server configs (with `${VAR}` expansion in
/// `env` values and `args`).
pub fn parse_servers(text: &str, env: &EnvLookup) -> Result<Vec<McpServerConfig>> {
    let raw = json::parse(text)?;
    let expanded = expand_env(&raw, env, false)?;
    let table = expanded
        .get("mcpServers")
        .or_else(|| expanded.get("servers"))
        .ok_or_else(|| {
            HarnessError::config(
                "mcp/servers.json: expected an object with \"mcpServers\" (or \"servers\")",
            )
        })?;
    let entries = table.as_obj().ok_or_else(|| {
        HarnessError::config("mcp/servers.json: \"mcpServers\" must be an object mapping name → server")
    })?;
    let mut out = Vec::new();
    for (name, v) in entries {
        let mut cfg = McpServerConfig {
            name: name.clone(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: None,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            tool_classes: Vec::new(),
        };
        let Some(fields) = v.as_obj() else {
            return Err(HarnessError::config(format!(
                "mcp/servers.json: server '{name}' must be an object"
            )));
        };
        for (k, val) in fields {
            match k.as_str() {
                "command" => {
                    cfg.command = val
                        .as_str()
                        .map(|s| s.to_string())
                        .filter(|s| !s.trim().is_empty());
                }
                "args" => {
                    let arr = val.as_arr().ok_or_else(|| {
                        HarnessError::config(format!("mcp/servers.json: {name}.args must be an array of strings"))
                    })?;
                    for (i, a) in arr.iter().enumerate() {
                        cfg.args.push(
                            a.as_str()
                                .ok_or_else(|| {
                                    HarnessError::config(format!(
                                        "mcp/servers.json: {name}.args[{i}] must be a string"
                                    ))
                                })?
                                .to_string(),
                        );
                    }
                }
                "env" => {
                    let obj = val.as_obj().ok_or_else(|| {
                        HarnessError::config(format!("mcp/servers.json: {name}.env must be an object"))
                    })?;
                    for (ek, ev) in obj {
                        let s = ev.as_str().ok_or_else(|| {
                            HarnessError::config(format!(
                                "mcp/servers.json: {name}.env.{ek} must be a string"
                            ))
                        })?;
                        cfg.env.push((ek.clone(), s.to_string()));
                    }
                }
                "url" => {
                    cfg.url = val.as_str().map(|s| s.to_string());
                }
                "timeout_seconds" => {
                    cfg.timeout_seconds = val.as_u64().unwrap_or(DEFAULT_TIMEOUT_SECONDS).max(1);
                }
                "tools" => {
                    // Map of tool name → classification.
                    if let Some(obj) = val.as_obj() {
                        for (tk, tv) in obj {
                            let class = tv
                                .as_str()
                                .and_then(McpClass::parse)
                                .ok_or_else(|| {
                                    HarnessError::config(format!(
                                        "mcp/servers.json: {name}.tools.{tk} must be read_only|write|external"
                                    ))
                                })?;
                            cfg.tool_classes.push(ToolClassOverride {
                                tool: tk.clone(),
                                class,
                            });
                        }
                    }
                }
                other => {
                    return Err(HarnessError::config(format!(
                        "mcp/servers.json: {name}: unknown key '{other}'"
                    )));
                }
            }
        }
        if !cfg.is_stdio() && cfg.url.is_none() {
            return Err(HarnessError::config(format!(
                "mcp/servers.json: server '{name}' needs a \"command\" (stdio) or a \"url\""
            )));
        }
        out.push(cfg);
    }
    Ok(out)
}

/// Load server configs from `~/.harness/mcp/servers.json`.
/// A missing file (or one without servers) yields an empty list.
pub fn load_servers(paths: &HarnessPaths, env: &EnvLookup) -> Result<Vec<McpServerConfig>> {
    let path = paths.mcp_servers_file();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(HarnessError::io(format!("read {}", path.display()), e)),
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    parse_servers(&text, env)
}

/// A list of tools discovered from one server.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredTools {
    pub server: String,
    pub tools: Vec<McpTool>,
}

// ---------------------------------------------------------------------------
// stdio JSON-RPC client
// ---------------------------------------------------------------------------

/// A running MCP server over stdio (newline-delimited JSON-RPC 2.0).
pub struct McpClient {
    cfg: McpServerConfig,
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    next_id: u64,
}

impl McpClient {
    /// Start a stdio MCP server. `url`-only servers are refused with a clear
    /// message (V1 limitation).
    pub fn start(cfg: &McpServerConfig) -> Result<McpClient> {
        let Some(command) = cfg.command.as_deref().filter(|c| !c.trim().is_empty()) else {
            return Err(HarnessError::other(format!(
                "MCP server '{}': URL transport is not supported in V1 (configure a stdio \"command\")",
                cfg.name
            )));
        };
        let mut cmd = Command::new(command);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| {
            HarnessError::io(format!("spawn MCP server '{}' ({command})", cfg.name), e)
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| {
            HarnessError::other(format!("MCP server '{}': no stdout pipe", cfg.name))
        })?;
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(McpClient {
            cfg: cfg.clone(),
            child,
            stdin,
            rx,
            next_id: 1,
        })
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.cfg
    }

    fn write_line(&mut self, v: &Json) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| HarnessError::other("MCP server stdin closed"))?;
        let line = v.to_string_compact();
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|e| HarnessError::io(format!("write to MCP server '{}'", self.cfg.name), e))
    }

    fn notify(&mut self, method: &str, params: Json) -> Result<()> {
        let msg = Json::obj(vec![
            ("jsonrpc", Json::str("2.0")),
            ("method", Json::str(method)),
            ("params", params),
        ]);
        self.write_line(&msg)
    }

    /// Send a request and wait for the matching response within `timeout`,
    /// polling the cancellation flag.
    pub fn request(
        &mut self,
        method: &str,
        params: Json,
        timeout: Duration,
        cancel: Option<&CancelFlag>,
    ) -> Result<Json> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = Json::obj(vec![
            ("jsonrpc", Json::str("2.0")),
            ("id", Json::uint(id as usize)),
            ("method", Json::str(method)),
            ("params", params),
        ]);
        self.write_line(&msg)?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(c) = cancel {
                if c.is_cancelled() {
                    return Err(HarnessError::other(format!(
                        "MCP request '{method}' to '{}' cancelled",
                        self.cfg.name
                    )));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(HarnessError::other(format!(
                    "MCP request '{method}' to '{}' timed out after {}s",
                    self.cfg.name,
                    timeout.as_secs()
                )));
            }
            let step = (deadline - now).min(Duration::from_millis(50));
            match self.rx.recv_timeout(step) {
                Ok(line) => {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(v) = json::parse(line) else {
                        continue; // tolerate non-JSON log noise on stdout
                    };
                    // Skip notifications (no id) and responses to other ids.
                    let resp_id = v.get("id").and_then(|x| x.as_u64());
                    if resp_id != Some(id as u64) {
                        continue;
                    }
                    if let Some(err) = v.get("error") {
                        let msg = err
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("unknown JSON-RPC error");
                        let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                        return Err(HarnessError::other(format!(
                            "MCP '{}' error {code} for {method}: {msg}",
                            self.cfg.name
                        )));
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Json::Null));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(HarnessError::other(format!(
                        "MCP server '{}' closed its stdout during {method}",
                        self.cfg.name
                    )));
                }
            }
        }
    }

    /// `initialize` + `notifications/initialized` handshake.
    pub fn initialize(&mut self, timeout: Duration, cancel: Option<&CancelFlag>) -> Result<Json> {
        let params = Json::obj(vec![
            ("protocolVersion", Json::str("2024-11-05")),
            (
                "capabilities",
                Json::obj(vec![("tools", Json::obj(vec![]))]),
            ),
            (
                "clientInfo",
                Json::obj(vec![
                    ("name", Json::str("harness")),
                    ("version", Json::str(env!("CARGO_PKG_VERSION"))),
                ]),
            ),
        ]);
        let result = self.request("initialize", params, timeout, cancel)?;
        self.notify("notifications/initialized", Json::obj(vec![]))?;
        Ok(result)
    }

    /// `tools/list` → tools with resolved classifications.
    pub fn list_tools(&mut self, timeout: Duration, cancel: Option<&CancelFlag>) -> Result<Vec<McpTool>> {
        let result = self.request("tools/list", Json::obj(vec![]), timeout, cancel)?;
        let arr: Vec<Json> = result
            .get("tools")
            .and_then(|t| t.as_arr())
            .map(|a| a.to_vec())
            .unwrap_or_default();
        let mut out = Vec::new();
        for t in &arr {
            let name = t
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            let description = t
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| {
                    Json::obj(vec![
                        ("type", Json::str("object")),
                        ("properties", Json::obj(vec![])),
                    ])
                });
            // Classification precedence: explicit server config override, then
            // the tool's own annotation (`readOnlyHint`), else undeclared (ask).
            let class = self.cfg.class_for(&name).or_else(|| {
                let hint = t
                    .get("annotations")
                    .and_then(|a| a.get("readOnlyHint"))
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                if hint {
                    Some(McpClass::ReadOnly)
                } else {
                    None
                }
            });
            out.push(McpTool {
                server: self.cfg.name.clone(),
                name,
                description,
                input_schema,
                class,
            });
        }
        Ok(out)
    }

    /// `tools/call` with timeout and cancellation.
    pub fn call_tool(
        &mut self,
        tool: &str,
        arguments: Json,
        timeout: Duration,
        cancel: Option<&CancelFlag>,
    ) -> Result<McpCallResult> {
        let started = Instant::now();
        let params = Json::obj(vec![
            ("name", Json::str(tool)),
            ("arguments", arguments),
        ]);
        let result = self.request("tools/call", params, timeout, cancel)?;
        let is_error = result
            .get("isError")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let mut content = Vec::new();
        if let Some(arr) = result.get("content").and_then(|c| c.as_arr()) {
            for item in arr {
                let kind = item
                    .get("type")
                    .and_then(|t| t.as_str())
                    .unwrap_or("text")
                    .to_string();
                let text = if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    t.to_string()
                } else {
                    item.to_string_compact()
                };
                content.push(McpContent { kind, text });
            }
        }
        let structured = result.get("structuredContent").cloned();
        Ok(McpCallResult {
            content,
            is_error,
            structured,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        // Close stdin then kill so the server does not linger.
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Connect to one server, handshake, and list its tools.
pub fn discover_tools(cfg: &McpServerConfig, cancel: Option<&CancelFlag>) -> Result<Vec<McpTool>> {
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1));
    let mut client = McpClient::start(cfg)?;
    client.initialize(timeout, cancel)?;
    client.list_tools(timeout, cancel)
}

/// Connect to every configured server and collect tools.
/// Server failures are returned as `(server_name, error)` alongside the
/// tools from the servers that answered.
pub fn discover_all(
    servers: &[McpServerConfig],
    cancel: Option<&CancelFlag>,
) -> (Vec<McpTool>, Vec<(String, String)>) {
    let mut tools = Vec::new();
    let mut errors = Vec::new();
    for cfg in servers {
        match discover_tools(cfg, cancel) {
            Ok(mut ts) => tools.append(&mut ts),
            Err(e) => errors.push((cfg.name.clone(), e.to_string())),
        }
    }
    (tools, errors)
}

/// Build a lookup map of `wire_name → McpTool` (for routing tool calls).
pub fn tool_map(tools: &[McpTool]) -> HashMap<String, McpTool> {
    tools
        .iter()
        .map(|t| (t.wire_name(), t.clone()))
        .collect()
}

/// Connect to `cfg`, handshake, call one tool, and shut the server down.
/// Convenience wrapper used by the orchestrator for one-off MCP calls.
pub fn call_once(
    cfg: &McpServerConfig,
    tool: &str,
    arguments: Json,
    cancel: Option<&CancelFlag>,
) -> Result<McpCallResult> {
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1));
    let mut client = McpClient::start(cfg)?;
    client.initialize(timeout, cancel)?;
    client.call_tool(tool, arguments, timeout, cancel)
}

/// Write a default (empty) `servers.json` template if missing.
pub fn ensure_servers_template(paths: &HarnessPaths) -> Result<bool> {
    let path = paths.mcp_servers_file();
    if path.exists() {
        return Ok(false);
    }
    ensure_dir_private(&paths.mcp_dir())?;
    write_private(
        &path,
        "{\n  \"mcpServers\": {\n    \"example\": {\n      \"command\": \"python3\",\n      \"args\": [\"/path/to/mcp_server.py\"],\n      \"timeout_seconds\": 60,\n      \"tools\": {\"search\": \"read_only\"}\n    }\n  }\n}\n",
    )?;
    Ok(true)
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).map_err(|e| HarnessError::io(format!("write {}", path.display()), e))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| HarnessError::io(format!("chmod {}", path.display()), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_servers_json_with_env_expansion_and_classes() {
        let env = EnvLookup::from_pairs(&[("DOCS_TOKEN".to_string(), "tok-123".to_string())]);
        let text = r#"{
          "mcpServers": {
            "docs": {
              "command": "python3",
              "args": ["server.py", "--port", "0"],
              "env": {"TOKEN": "${DOCS_TOKEN}"},
              "timeout_seconds": 30,
              "tools": {"search": "read_only", "publish": "external"}
            },
            "remote": {"url": "https://mcp.example.test/sse"}
          }
        }"#;
        let servers = parse_servers(text, &env).unwrap();
        assert_eq!(servers.len(), 2);
        let docs = &servers[0];
        assert_eq!(docs.name, "docs");
        assert!(docs.is_stdio());
        assert_eq!(docs.command.as_deref(), Some("python3"));
        assert_eq!(docs.args, vec!["server.py", "--port", "0"]);
        assert_eq!(docs.env, vec![("TOKEN".to_string(), "tok-123".to_string())]);
        assert_eq!(docs.timeout_seconds, 30);
        assert_eq!(docs.class_for("search"), Some(McpClass::ReadOnly));
        assert_eq!(docs.class_for("publish"), Some(McpClass::External));
        assert_eq!(docs.class_for("other"), None);
        // env values are redacted in the diagnostic JSON.
        assert!(!docs.to_json().to_string_compact().contains("tok-123"));
        let remote = &servers[1];
        assert!(!remote.is_stdio());
        assert_eq!(remote.url.as_deref(), Some("https://mcp.example.test/sse"));
        // url-only server: starting it gives a clear V1 limitation message.
        let err = McpClient::start(remote).err().unwrap();
        assert!(err.to_string().contains("URL transport is not supported in V1"));
    }

    #[test]
    fn parse_servers_rejects_bad_shapes() {
        let env = EnvLookup::from_pairs(&[]);
        assert!(parse_servers("{}", &env).is_err());
        assert!(parse_servers(r#"{"mcpServers": {"x": {"args": []}}}"#, &env).is_err());
        assert!(parse_servers(
            r#"{"mcpServers": {"x": {"command": "c", "tools": {"t": "bogus"}}}}"#,
            &env
        )
        .is_err());
        assert!(parse_servers(r#"{"servers": {"a": {"command": "c"}}}"#, &env).is_ok());
    }

    #[test]
    fn wire_names_are_model_safe() {
        assert_eq!(wire_tool_name("docs", "search"), "mcp__docs__search");
        assert_eq!(wire_tool_name("my.server", "get/page"), "mcp__my_server__get_page");
    }

    #[test]
    fn stdio_client_handshakes_lists_and_calls_tools() {
        // A tiny python MCP server (stdlib only) that implements initialize,
        // tools/list and tools/call.
        let script = std::env::temp_dir().join(format!("harness-mcp-test-{}.py", std::process::id()));
        std::fs::write(
            &script,
            r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        out = {"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"t","version":"0"}}}
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        out = {"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[
            {"name":"search","description":"search docs","inputSchema":{"type":"object","properties":{"q":{"type":"string"}}},"annotations":{"readOnlyHint":True}},
            {"name":"write_note","description":"write a note","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}
        ]}}
    elif method == "tools/call":
        name = msg["params"]["name"]
        if name == "search":
            out = {"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"found: " + str(msg["params"]["arguments"].get("q"))}],"isError":False}}
        else:
            out = {"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"no such tool"}}
    else:
        out = {"jsonrpc":"2.0","id":msg.get("id"),"error":{"code":-32600,"message":"bad"}}
    print(json.dumps(out), flush=True)
"#,
        )
        .unwrap();
        let cfg = McpServerConfig {
            name: "t".into(),
            command: Some("python3".into()),
            args: vec![script.display().to_string()],
            env: vec![],
            url: None,
            timeout_seconds: 10,
            tool_classes: vec![ToolClassOverride {
                tool: "write_note".into(),
                class: McpClass::Write,
            }],
        };
        let mut client = McpClient::start(&cfg).unwrap();
        let init = client.initialize(Duration::from_secs(5), None).unwrap();
        assert_eq!(init.get("protocolVersion").and_then(|v| v.as_str()), Some("2024-11-05"));
        let tools = client.list_tools(Duration::from_secs(5), None).unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "search");
        // readOnlyHint annotation → read_only.
        assert_eq!(tools[0].class, Some(McpClass::ReadOnly));
        // config override → write (undeclared annotation would be None/ask).
        assert_eq!(tools[1].class, Some(McpClass::Write));
        assert_eq!(tools[0].wire_name(), "mcp__t__search");
        assert_eq!(tools[0].full_name(), "mcp:t/search");
        let res = client
            .call_tool(
                "search",
                json::parse(r#"{"q":"hello"}"#).unwrap(),
                Duration::from_secs(5),
                None,
            )
            .unwrap();
        assert!(!res.is_error);
        assert_eq!(res.to_text(), "found: hello");
        // Server-side JSON-RPC error surfaces cleanly.
        let err = client
            .call_tool("write_note", Json::obj(vec![]), Duration::from_secs(5), None)
            .unwrap_err();
        assert!(err.to_string().contains("no such tool"), "{err}");
        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn stdio_client_times_out_and_cancels() {
        let script = std::env::temp_dir().join(format!("harness-mcp-slow-{}.py", std::process::id()));
        std::fs::write(
            &script,
            r#"
import json, sys, time
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"s","version":"0"}}}), flush=True)
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"sleep","inputSchema":{"type":"object"}}]}}), flush=True)
    elif method == "tools/call":
        time.sleep(30)
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"late"}]}}), flush=True)
"#,
        )
        .unwrap();
        let cfg = McpServerConfig {
            name: "slow".into(),
            command: Some("python3".into()),
            args: vec![script.display().to_string()],
            env: vec![],
            url: None,
            timeout_seconds: 10,
            tool_classes: vec![],
        };
        let mut client = McpClient::start(&cfg).unwrap();
        client.initialize(Duration::from_secs(5), None).unwrap();
        // Timeout: request waits 300 ms, server sleeps 30 s.
        let t0 = Instant::now();
        let err = client
            .call_tool("sleep", Json::obj(vec![]), Duration::from_millis(300), None)
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(3));
        // Cancellation: flag set from another thread while waiting.
        let flag = CancelFlag::new();
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            f2.cancel();
        });
        let t0 = Instant::now();
        let err = client
            .call_tool("sleep", Json::obj(vec![]), Duration::from_secs(20), Some(&flag))
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn tool_def_uses_wire_name_and_schema() {
        let t = McpTool {
            server: "docs".into(),
            name: "search".into(),
            description: "Search docs".into(),
            input_schema: json::parse(r#"{"type":"object","properties":{"q":{"type":"string"}}}"#).unwrap(),
            class: Some(McpClass::ReadOnly),
        };
        let d = t.tool_def();
        assert_eq!(d.name, "mcp__docs__search");
        assert_eq!(d.description, "Search docs");
        assert_eq!(d.parameters.get("type").unwrap().as_str(), Some("object"));
        let map = tool_map(&[t]);
        assert!(map.contains_key("mcp__docs__search"));
    }
}
