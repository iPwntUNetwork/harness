//! Protocol-neutral model client types plus the native `/api/chat` and
//! OpenAI-compatible `/v1/chat/completions` adapters.
//!
//! The contract implemented here was verified against the live endpoint in
//! Phase 0 — see `Plans/phase-0-decisions.md` §A and `probes/results/`:
//!
//! | Aspect | native `/api/chat` | openai `/v1/chat/completions` |
//! |---|---|---|
//! | Streaming | NDJSON lines, no sentinel, terminal `done:true` | SSE `data: {...}` chunks, `data: [DONE]` |
//! | Tool-call arguments | JSON **object** in `message.tool_calls[]` | JSON **string** in `message.tool_calls[].function.arguments` |
//! | Tool result message | `{"role":"tool","tool_name":…,"content":…}` | `{"role":"tool","tool_call_id":…,"content":…}` |
//! | Thinking (private) | `message.thinking` | `delta/message.reasoning` |
//! | Context window | `options.num_ctx` honored | ignored (advisory) |
//! | Token limits | `options.num_predict` | `max_tokens` |
//! | Errors | `{"error":"…"}` | `{"error":{"message":"…","type":"…"}}` |
//!
//! Private reasoning (`thinking`/`reasoning`) is never surfaced through the
//! client's public output. The runtime may display only its length.

use crate::http::{CurlHttp, HttpError, HttpRequest, LineAction};
use crate::json::{self, Json};
use crate::types::Protocol;

pub const NATIVE_CHAT_PATH: &str = "/api/chat";
pub const NATIVE_SHOW_PATH: &str = "/api/show";
pub const NATIVE_TAGS_PATH: &str = "/api/tags";
pub const OPENAI_CHAT_PATH: &str = "/v1/chat/completions";
pub const OPENAI_MODELS_PATH: &str = "/v1/models";

// ---------------------------------------------------------------------------
// Public, protocol-neutral types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Arguments as a JSON object (normalized from native object / openai string).
    pub arguments: Json,
}

/// A tool definition passed to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON-schema object for the parameters.
    pub parameters: Json,
}

/// One message in a conversation, protocol-neutral.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// Assistant tool calls (role == "assistant").
    pub tool_calls: Vec<ToolCall>,
    /// Tool result tie-back (role == "tool"): openai `tool_call_id` or
    /// native `tool_name`.
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        ChatMessage::plain("system", content.into())
    }
    pub fn user(content: impl Into<String>) -> Self {
        ChatMessage::plain("user", content.into())
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        ChatMessage::plain("assistant", content.into())
    }
    pub fn plain(role: &str, content: String) -> Self {
        ChatMessage {
            role: role.to_string(),
            content,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }
    pub fn tool_result(call: &ToolCall, content: impl Into<String>) -> Self {
        ChatMessage {
            role: "tool".into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call.id.clone()),
            tool_name: Some(call.name.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Timings {
    pub total_duration_ns: u64,
    pub load_duration_ns: u64,
    pub prompt_eval_count: u64,
    pub prompt_eval_cached_count: u64,
    pub eval_count: u64,
    pub eval_duration_ns: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatResponse {
    pub model: String,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    /// `stop` | `length` | `tool_calls` | other provider value
    pub finish_reason: String,
    /// Whether the provider returned private reasoning (never its text).
    pub thought: bool,
    /// Length in characters of the private reasoning (for UI display: "thought for N chars").
    pub thought_chars: usize,
    pub usage: Usage,
    pub timings: Timings,
}

impl ChatResponse {
    pub fn was_truncated(&self) -> bool {
        self.finish_reason == "length"
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDef>,
    pub temperature: Option<f64>,
    /// Output token limit: native `options.num_predict`, openai `max_tokens`.
    pub max_output_tokens: Option<u64>,
    /// Context window: native `options.num_ctx` only (advisory/ignored on openai).
    pub context_limit: Option<u64>,
    pub seed: Option<i64>,
    pub stop: Vec<String>,
    /// JSON output mode (`format: "json"` native, `response_format` openai).
    pub json_mode: bool,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<ChatMessage>) -> Self {
        ChatRequest {
            model: model.into(),
            messages,
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
            context_limit: None,
            seed: None,
            stop: Vec::new(),
            json_mode: false,
        }
    }
}

/// What the caller observes while a streamed call is in flight.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent<'a> {
    /// Visible answer text delta.
    Content(&'a str),
    /// Private reasoning arrived (no text is exposed; just a signal).
    Thinking { chars: usize },
    /// A complete tool call became available.
    ToolCall(&'a ToolCall),
    /// Terminal event for the call.
    Done(&'a ChatResponse),
}

/// Why a model call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatError {
    /// 404 model not found (fail fast, no retry).
    ModelNotFound(String),
    /// 400 "does not support tools" — the model cannot be used for a tool role
    /// (config error, fail fast, no retry).
    ToolsUnsupported(String),
    /// Other 400 — bad request (fail fast).
    BadRequest(String),
    /// 401/403 authentication rejected.
    Auth(String),
    /// 429 / 5xx / overload — retryable with backoff.
    Server { status: u16, message: String },
    /// Network-level failure (connect, DNS, TLS) — retryable.
    Network(String),
    /// Request exceeded its timeout — retryable.
    Timeout(String),
    /// Cancelled by the caller (e.g. /grind deadline) — not retryable.
    Cancelled,
    /// Unparseable response or unexpected status.
    Protocol(String),
    /// Local transport problem (curl missing, malformed URL, local I/O) — not retryable.
    Client(String),
}

impl ChatError {
    pub fn is_retryable(&self) -> bool {
        match self {
            ChatError::Server { status, .. } => matches!(status, 408 | 409 | 425 | 429 | 500 | 502 | 503 | 504),
            ChatError::Network(_) | ChatError::Timeout(_) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatError::ModelNotFound(m) => write!(f, "model not found: {m}"),
            ChatError::ToolsUnsupported(m) => {
                write!(f, "model does not support tools (configure a tools-capable model): {m}")
            }
            ChatError::BadRequest(m) => write!(f, "bad request: {m}"),
            ChatError::Auth(m) => write!(f, "authentication failed: {m}"),
            ChatError::Server { status, message } => {
                write!(f, "server error (HTTP {status}): {message}")
            }
            ChatError::Network(m) => write!(f, "network error: {m}"),
            ChatError::Timeout(m) => write!(f, "timeout: {m}"),
            ChatError::Cancelled => write!(f, "cancelled"),
            ChatError::Protocol(m) => write!(f, "protocol error: {m}"),
            ChatError::Client(m) => write!(f, "client error: {m}"),
        }
    }
}

impl std::error::Error for ChatError {}

// ---------------------------------------------------------------------------
// Endpoint construction
// ---------------------------------------------------------------------------

/// Join a base URL and an API path, avoiding duplicate slashes and avoiding
/// duplicating the path if the user already included it in the base URL
/// (e.g. `…/v1` + `/v1/chat/completions` → `…/v1/chat/completions`).
pub fn join_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    // If base already ends with the first segment of the path (e.g. "/v1"),
    // drop that segment from the path to avoid ".../v1/v1/...".
    let first = path.split('/').next().unwrap_or("");
    let base_last = base.rsplit('/').next().unwrap_or("");
    if !first.is_empty() && base_last == first {
        let rest = &path[first.len()..];
        format!("{base}{rest}")
    } else {
        format!("{base}/{path}")
    }
}

/// How a call should be issued.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub base_url: String,
    pub protocol: Protocol,
    pub api_key: Option<String>,
    pub timeout_secs: u64,
}

/// Model client (protocol selected per agent).
#[derive(Debug, Clone)]
pub struct ModelClient {
    pub cfg: ClientConfig,
    http: CurlHttp,
}

impl ModelClient {
    pub fn new(cfg: ClientConfig) -> Self {
        ModelClient {
            cfg,
            http: CurlHttp::new(),
        }
    }

    pub fn chat_url(&self) -> String {
        match self.cfg.protocol {
            Protocol::Native => join_url(&self.cfg.base_url, NATIVE_CHAT_PATH),
            Protocol::OpenAi => join_url(&self.cfg.base_url, OPENAI_CHAT_PATH),
        }
    }

    /// Non-streaming chat call.
    pub fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, ChatError> {
        let payload = match self.cfg.protocol {
            Protocol::Native => native_request_body(req, false),
            Protocol::OpenAi => openai_request_body(req, false),
        };
        let http_req = self.build_http(&payload);
        let resp = self.http.send(&http_req).map_err(map_http_error)?;
        if resp.status < 200 || resp.status >= 300 {
            return Err(classify_http_error(resp.status, &resp.body));
        }
        let value = json::parse(&resp.body)
            .map_err(|e| ChatError::Protocol(format!("invalid JSON response: {e}")))?;
        match self.cfg.protocol {
            Protocol::Native => parse_native_response(&value, &req.model),
            Protocol::OpenAi => parse_openai_response(&value, &req.model),
        }
    }

    /// Streaming chat call. `on_event` receives deltas and the final response.
    /// Returning `false` from the callback cancels the request.
    pub fn chat_stream(
        &self,
        req: &ChatRequest,
        on_event: &mut dyn FnMut(&StreamEvent) -> bool,
    ) -> Result<ChatResponse, ChatError> {
        self.chat_stream_events(req, on_event)
    }

    fn build_http(&self, payload: &Json) -> HttpRequest {
        let url = self.chat_url();
        let mut req = HttpRequest::post_json(&url, payload.to_string_compact(), self.cfg.timeout_secs);
        if let Some(key) = &self.cfg.api_key {
            if !key.trim().is_empty() {
                req = req.with_header("Authorization", format!("Bearer {key}"));
            }
        }
        req
    }
}

fn map_http_error(e: HttpError) -> ChatError {
    match e {
        HttpError::Timeout(d) => ChatError::Timeout(d),
        HttpError::Connect(d) => ChatError::Network(d),
        HttpError::Cancelled => ChatError::Cancelled,
        HttpError::Curl { code, stderr } => {
            // curl usage/URL/local-write failures are not worth retrying.
            if matches!(code, 3 | 23 | 26 | 27 | 48 | 53 | 54 | 58 | 59 | 64 | 77 | 90) {
                ChatError::Client(format!("curl exit {code}: {stderr}"))
            } else {
                ChatError::Network(format!("curl exit {code}: {stderr}"))
            }
        }
        HttpError::Io(d) => ChatError::Client(d),
    }
}

/// Classify an HTTP error response body from either surface.
pub fn classify_http_error(status: u16, body: &str) -> ChatError {
    let message = extract_error_message(body);
    match status {
        404 => ChatError::ModelNotFound(message),
        400 if message.to_ascii_lowercase().contains("does not support tools") => {
            ChatError::ToolsUnsupported(message)
        }
        400 => ChatError::BadRequest(message),
        401 | 403 => ChatError::Auth(message),
        408 | 409 | 425 | 429 | 500 | 502 | 503 | 504 => ChatError::Server { status, message },
        _ => ChatError::Protocol(format!("unexpected HTTP {status}: {message}")),
    }
}

/// Pull a human-readable message out of `{"error":"…"}` (native) or
/// `{"error":{"message":"…","type":"…"}}` (openai) or plain text.
pub fn extract_error_message(body: &str) -> String {
    if let Ok(v) = json::parse(body) {
        if let Some(e) = v.get("error") {
            if let Some(s) = e.as_str() {
                return s.to_string();
            }
            if let Some(m) = e.get("message").and_then(|x| x.as_str()) {
                return m.to_string();
            }
        }
        if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
            return m.to_string();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "(empty error body)".to_string()
    } else {
        trimmed.chars().take(300).collect()
    }
}

// ---------------------------------------------------------------------------
// Request serialization
// ---------------------------------------------------------------------------

fn tools_json(tools: &[ToolDef]) -> Json {
    Json::Arr(
        tools
            .iter()
            .map(|t| {
                Json::obj(vec![
                    ("type", Json::str("function")),
                    (
                        "function",
                        Json::obj(vec![
                            ("name", Json::str(&t.name)),
                            ("description", Json::str(&t.description)),
                            ("parameters", t.parameters.clone()),
                        ]),
                    ),
                ])
            })
            .collect(),
    )
}

fn native_request_body(req: &ChatRequest, stream: bool) -> Json {
    let mut messages = Vec::new();
    for m in &req.messages {
        let mut msg = Json::obj(vec![
            ("role", Json::str(&m.role)),
            ("content", Json::str(&m.content)),
        ]);
        if m.role == "assistant" && !m.tool_calls.is_empty() {
            // native: arguments are a JSON object, index inside function.
            let calls = m
                .tool_calls
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    Json::obj(vec![
                        ("id", Json::str(&c.id)),
                        (
                            "function",
                            Json::obj(vec![
                                ("index", Json::uint(i)),
                                ("name", Json::str(&c.name)),
                                ("arguments", c.arguments.clone()),
                            ]),
                        ),
                    ])
                })
                .collect();
            msg.set("tool_calls", Json::Arr(calls));
        }
        if m.role == "tool" {
            if let Some(name) = &m.tool_name {
                msg.set("tool_name", Json::str(name));
            }
        }
        messages.push(msg);
    }
    let mut options = Vec::new();
    if let Some(t) = req.temperature {
        options.push(("temperature", Json::Num(t)));
    }
    if let Some(n) = req.max_output_tokens {
        options.push(("num_predict", Json::uint(n as usize)));
    }
    if let Some(c) = req.context_limit {
        options.push(("num_ctx", Json::uint(c as usize)));
    }
    if let Some(s) = req.seed {
        options.push(("seed", Json::Num(s as f64)));
    }
    if !req.stop.is_empty() {
        options.push((
            "stop",
            Json::Arr(req.stop.iter().map(Json::str).collect()),
        ));
    }
    let mut body = vec![
        ("model", Json::str(&req.model)),
        ("messages", Json::Arr(messages)),
        ("stream", Json::bool(stream)),
    ];
    if !req.tools.is_empty() {
        body.push(("tools", tools_json(&req.tools)));
    }
    if !options.is_empty() {
        body.push(("options", Json::Obj(options.into_iter().map(|(k, v)| (k.to_string(), v)).collect())));
    }
    if req.json_mode {
        body.push(("format", Json::str("json")));
    }
    Json::Obj(body.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn openai_request_body(req: &ChatRequest, stream: bool) -> Json {
    let mut messages = Vec::new();
    for m in &req.messages {
        let mut msg = Json::obj(vec![
            ("role", Json::str(&m.role)),
            ("content", Json::str(&m.content)),
        ]);
        if m.role == "assistant" && !m.tool_calls.is_empty() {
            // openai: arguments are a JSON-encoded string.
            let calls = m
                .tool_calls
                .iter()
                .map(|c| {
                    Json::obj(vec![
                        ("id", Json::str(&c.id)),
                        ("type", Json::str("function")),
                        (
                            "function",
                            Json::obj(vec![
                                ("name", Json::str(&c.name)),
                                ("arguments", Json::str(c.arguments.to_string_compact())),
                            ]),
                        ),
                    ])
                })
                .collect();
            msg.set("tool_calls", Json::Arr(calls));
        }
        if m.role == "tool" {
            if let Some(id) = &m.tool_call_id {
                msg.set("tool_call_id", Json::str(id));
            }
        }
        messages.push(msg);
    }
    let mut body = vec![
        ("model", Json::str(&req.model)),
        ("messages", Json::Arr(messages)),
        ("stream", Json::bool(stream)),
    ];
    if stream {
        // Ask for the final usage-only chunk (verified in Phase 0 probes:
        // the server sends `choices: []` + `usage` when this is set).
        body.push((
            "stream_options",
            Json::obj(vec![("include_usage", Json::bool(true))]),
        ));
    }
    if !req.tools.is_empty() {
        body.push(("tools", tools_json(&req.tools)));
    }
    if let Some(t) = req.temperature {
        body.push(("temperature", Json::Num(t)));
    }
    if let Some(n) = req.max_output_tokens {
        body.push(("max_tokens", Json::uint(n as usize)));
    }
    if let Some(s) = req.seed {
        body.push(("seed", Json::Num(s as f64)));
    }
    if !req.stop.is_empty() {
        body.push(("stop", Json::Arr(req.stop.iter().map(Json::str).collect())));
    }
    if req.json_mode {
        body.push(("response_format", Json::obj(vec![("type", Json::str("json_object"))])));
    }
    Json::Obj(body.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

// ---------------------------------------------------------------------------
// Response parsing — non-streaming
// ---------------------------------------------------------------------------

/// Native non-streaming response:
/// `{model, message:{role,content,thinking?,tool_calls?}, done, done_reason?, total_duration?, …}`
pub fn parse_native_response(v: &Json, requested_model: &str) -> Result<ChatResponse, ChatError> {
    let msg = v
        .get("message")
        .ok_or_else(|| ChatError::Protocol("native response has no 'message'".into()))?;
    let content = msg
        .get("content")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let thinking = msg.get("thinking").and_then(|x| x.as_str()).unwrap_or("");
    let tool_calls = parse_native_tool_calls(msg)?;
    let finish_reason = v
        .get("done_reason")
        .and_then(|x| x.as_str())
        .unwrap_or(if tool_calls.is_empty() { "stop" } else { "tool_calls" })
        .to_string();
    let mut timings = Timings::default();
    timings.total_duration_ns = opt_u64(v, "total_duration");
    timings.load_duration_ns = opt_u64(v, "load_duration");
    timings.prompt_eval_count = opt_u64(v, "prompt_eval_count");
    timings.prompt_eval_cached_count = opt_u64(v, "prompt_eval_cached_count");
    timings.eval_count = opt_u64(v, "eval_count");
    timings.eval_duration_ns = opt_u64(v, "eval_duration");
    let usage = Usage {
        prompt_tokens: timings.prompt_eval_count,
        completion_tokens: timings.eval_count,
        total_tokens: timings.prompt_eval_count + timings.eval_count,
    };
    Ok(ChatResponse {
        model: v
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or(requested_model)
            .to_string(),
        content,
        tool_calls,
        finish_reason,
        thought: !thinking.is_empty(),
        thought_chars: thinking.chars().count(),
        usage,
        timings,
    })
}

fn parse_native_tool_calls(msg: &Json) -> Result<Vec<ToolCall>, ChatError> {
    let mut out = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|x| x.as_arr()) {
        for (i, tc) in arr.iter().enumerate() {
            let id = tc
                .get("id")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{i}"));
            let func = tc
                .get("function")
                .ok_or_else(|| ChatError::Protocol("native tool_call missing function".into()))?;
            let name = func
                .get("name")
                .and_then(|x| x.as_str())
                .ok_or_else(|| ChatError::Protocol("native tool_call missing name".into()))?
                .to_string();
            let arguments = match func.get("arguments") {
                // Native sends an object; accept a string too for robustness.
                Some(Json::Str(s)) => json::parse(s).map_err(|e| {
                    ChatError::Protocol(format!("tool_call arguments not JSON: {e}"))
                })?,
                Some(other) => other.clone(),
                None => Json::Obj(Vec::new()),
            };
            out.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
    }
    Ok(out)
}

/// OpenAI-compatible non-streaming response:
/// `{id, object, model, choices:[{index, message:{role,content,reasoning?,tool_calls?}, finish_reason}], usage}`
pub fn parse_openai_response(v: &Json, requested_model: &str) -> Result<ChatResponse, ChatError> {
    let choices = v
        .get("choices")
        .and_then(|x| x.as_arr())
        .ok_or_else(|| ChatError::Protocol("openai response has no choices".into()))?;
    let choice = choices
        .first()
        .ok_or_else(|| ChatError::Protocol("openai response has no choices".into()))?;
    let msg = choice
        .get("message")
        .ok_or_else(|| ChatError::Protocol("openai choice has no message".into()))?;
    let content = msg
        .get("content")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let reasoning = msg
        .get("reasoning")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|x| x.as_arr()) {
        for (i, tc) in arr.iter().enumerate() {
            let id = tc
                .get("id")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{i}"));
            let func = tc
                .get("function")
                .ok_or_else(|| ChatError::Protocol("openai tool_call missing function".into()))?;
            let name = func
                .get("name")
                .and_then(|x| x.as_str())
                .ok_or_else(|| ChatError::Protocol("openai tool_call missing name".into()))?
                .to_string();
            let arguments = match func.get("arguments") {
                Some(Json::Str(s)) => {
                    if s.trim().is_empty() {
                        Json::Obj(Vec::new())
                    } else {
                        json::parse(s).map_err(|e| {
                            ChatError::Protocol(format!("tool_call arguments not JSON: {e}"))
                        })?
                    }
                }
                Some(other) => other.clone(),
                None => Json::Obj(Vec::new()),
            };
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
    }
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|x| x.as_str())
        .unwrap_or(if tool_calls.is_empty() { "stop" } else { "tool_calls" })
        .to_string();
    let mut usage = Usage::default();
    if let Some(u) = v.get("usage") {
        usage.prompt_tokens = opt_u64(u, "prompt_tokens");
        usage.completion_tokens = opt_u64(u, "completion_tokens");
        usage.total_tokens = opt_u64(u, "total_tokens");
    }
    Ok(ChatResponse {
        model: v
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or(requested_model)
            .to_string(),
        content,
        tool_calls,
        finish_reason,
        thought: !reasoning.is_empty(),
        thought_chars: reasoning.chars().count(),
        usage,
        timings: Timings::default(),
    })
}

fn opt_u64(v: &Json, key: &str) -> u64 {
    v.get(key).and_then(|x| x.as_u64()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Streaming accumulators
// ---------------------------------------------------------------------------

// Concrete accumulators behind an enum; events are owned by the accumulator
// and lent to the caller as `StreamEvent<'_>` via `OwnedEvent::as_event`.

enum Accumulator {
    Native(NativeAccumulator),
    OpenAi(OpenAiAccumulator),
}

impl Accumulator {
    fn feed(&mut self, line: &str) -> Result<Vec<OwnedEvent>, ChatError> {
        match self {
            Accumulator::Native(a) => a.feed_line(line),
            Accumulator::OpenAi(a) => a.feed_line(line),
        }
    }
    fn finish(self) -> Result<ChatResponse, ChatError> {
        match self {
            Accumulator::Native(a) => a.finish(),
            Accumulator::OpenAi(a) => a.finish(),
        }
    }
    fn set_error(&mut self, e: ChatError) {
        match self {
            Accumulator::Native(a) => a.error = Some(e),
            Accumulator::OpenAi(a) => a.error = Some(e),
        }
    }
    fn take_error(&mut self) -> Option<ChatError> {
        match self {
            Accumulator::Native(a) => a.error.take(),
            Accumulator::OpenAi(a) => a.error.take(),
        }
    }
    fn error_body_text(&self) -> String {
        match self {
            Accumulator::Native(a) => a.raw_body.clone(),
            Accumulator::OpenAi(a) => a.raw_body.clone(),
        }
    }
    /// Keep appending raw text (used to capture error bodies after a failed parse).
    fn append_raw(&mut self, line: &str) {
        match self {
            Accumulator::Native(a) => a.push_raw(line),
            Accumulator::OpenAi(a) => a.push_raw(line),
        }
    }
}

/// Owned stream event (lent as `StreamEvent<'_>` to the caller callback).
#[derive(Debug, Clone, PartialEq)]
pub enum OwnedEvent {
    Content(String),
    Thinking { chars: usize },
    ToolCall(ToolCall),
    Done(ChatResponse),
}

impl OwnedEvent {
    fn as_event(&self) -> StreamEvent<'_> {
        match self {
            OwnedEvent::Content(s) => StreamEvent::Content(s.as_str()),
            OwnedEvent::Thinking { chars } => StreamEvent::Thinking { chars: *chars },
            OwnedEvent::ToolCall(tc) => StreamEvent::ToolCall(tc),
            OwnedEvent::Done(r) => StreamEvent::Done(r),
        }
    }
}

impl ModelClient {
    fn accumulator_for(&self, model: &str) -> Accumulator {
        match self.cfg.protocol {
            Protocol::Native => Accumulator::Native(NativeAccumulator::new(model)),
            Protocol::OpenAi => Accumulator::OpenAi(OpenAiAccumulator::new(model)),
        }
    }
}

struct NativeAccumulator {
    model: String,
    content: String,
    thinking_chars: usize,
    tool_calls: Vec<ToolCall>,
    finish_reason: String,
    timings: Timings,
    done: bool,
    raw_body: String,
    error: Option<ChatError>,
}

impl NativeAccumulator {
    fn new(model: &str) -> Self {
        NativeAccumulator {
            model: model.to_string(),
            content: String::new(),
            thinking_chars: 0,
            tool_calls: Vec::new(),
            finish_reason: String::new(),
            timings: Timings::default(),
            done: false,
            raw_body: String::new(),
            error: None,
        }
    }

    fn push_raw(&mut self, line: &str) {
        if self.raw_body.len() < 64 * 1024 {
            self.raw_body.push_str(line);
            self.raw_body.push('\n');
        }
    }

    fn feed_line(&mut self, line: &str) -> Result<Vec<OwnedEvent>, ChatError> {
        self.push_raw(line);
        let v = json::parse(line)
            .map_err(|e| ChatError::Protocol(format!("native stream line is not JSON: {e}")))?;
        if let Some(err) = v.get("error") {
            // Error line on an otherwise-200 stream (rare).
            let msg = err
                .as_str()
                .map(|s| s.to_string())
                .or_else(|| err.get("message").and_then(|x| x.as_str()).map(|s| s.to_string()))
                .unwrap_or_else(|| line.to_string());
            return Err(ChatError::Protocol(msg));
        }
        let mut events = Vec::new();
        if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
            self.model = m.to_string();
        }
        if let Some(msg) = v.get("message") {
            if let Some(th) = msg.get("thinking").and_then(|x| x.as_str()) {
                if !th.is_empty() {
                    let chars = th.chars().count();
                    self.thinking_chars += chars;
                    events.push(OwnedEvent::Thinking { chars });
                }
            }
            if let Some(c) = msg.get("content").and_then(|x| x.as_str()) {
                if !c.is_empty() {
                    self.content.push_str(c);
                    events.push(OwnedEvent::Content(c.to_string()));
                }
            }
            if let Some(arr) = msg.get("tool_calls").and_then(|x| x.as_arr()) {
                for tc in arr {
                    let parsed = parse_native_tool_calls(&Json::obj(vec![(
                        "tool_calls".into(),
                        Json::Arr(vec![tc.clone()]),
                    )]))?;
                    for call in parsed {
                        events.push(OwnedEvent::ToolCall(call.clone()));
                        self.tool_calls.push(call);
                    }
                }
            }
        }
        if v.get("done").and_then(|x| x.as_bool()) == Some(true) {
            self.done = true;
            self.finish_reason = v
                .get("done_reason")
                .and_then(|x| x.as_str())
                .unwrap_or(if self.tool_calls.is_empty() { "stop" } else { "tool_calls" })
                .to_string();
            self.timings.total_duration_ns = opt_u64(&v, "total_duration");
            self.timings.load_duration_ns = opt_u64(&v, "load_duration");
            self.timings.prompt_eval_count = opt_u64(&v, "prompt_eval_count");
            self.timings.prompt_eval_cached_count = opt_u64(&v, "prompt_eval_cached_count");
            self.timings.eval_count = opt_u64(&v, "eval_count");
            self.timings.eval_duration_ns = opt_u64(&v, "eval_duration");
        }
        Ok(events)
    }

    fn finish(self) -> Result<ChatResponse, ChatError> {
        let usage = Usage {
            prompt_tokens: self.timings.prompt_eval_count,
            completion_tokens: self.timings.eval_count,
            total_tokens: self.timings.prompt_eval_count + self.timings.eval_count,
        };
        let finish_reason = if self.finish_reason.is_empty() {
            if self.tool_calls.is_empty() { "stop".into() } else { "tool_calls".into() }
        } else {
            self.finish_reason
        };
        Ok(ChatResponse {
            model: self.model,
            content: self.content,
            tool_calls: self.tool_calls,
            finish_reason,
            thought: self.thinking_chars > 0,
            thought_chars: self.thinking_chars,
            usage,
            timings: self.timings,
        })
    }
}

struct OpenAiAccumulator {
    model: String,
    content: String,
    thinking_chars: usize,
    /// Tool calls arrive as a complete entry in one delta (verified for this
    /// server); keyed by `index` to support split providers too.
    tool_calls_by_index: Vec<(usize, ToolCall)>,
    finish_reason: String,
    usage: Usage,
    saw_done_sentinel: bool,
    raw_body: String,
    error: Option<ChatError>,
}

impl OpenAiAccumulator {
    fn new(model: &str) -> Self {
        OpenAiAccumulator {
            model: model.to_string(),
            content: String::new(),
            thinking_chars: 0,
            tool_calls_by_index: Vec::new(),
            finish_reason: String::new(),
            usage: Usage::default(),
            saw_done_sentinel: false,
            raw_body: String::new(),
            error: None,
        }
    }

    fn push_raw(&mut self, line: &str) {
        if self.raw_body.len() < 64 * 1024 {
            self.raw_body.push_str(line);
            self.raw_body.push('\n');
        }
    }

    fn feed_line(&mut self, line: &str) -> Result<Vec<OwnedEvent>, ChatError> {
        self.push_raw(line);
        // SSE framing: `data: {...}` chunks, blank lines, terminating `data: [DONE]`.
        let data = match line.strip_prefix("data:") {
            Some(rest) => rest.trim(),
            None => {
                // Ignore SSE comments/event lines; if it looks like raw JSON accept it.
                let t = line.trim();
                if t.starts_with('{') {
                    t
                } else {
                    return Ok(Vec::new());
                }
            }
        };
        if data == "[DONE]" {
            self.saw_done_sentinel = true;
            return Ok(Vec::new());
        }
        let v = json::parse(data)
            .map_err(|e| ChatError::Protocol(format!("openai stream chunk is not JSON: {e}")))?;
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|x| x.as_str())
                .or_else(|| err.as_str())
                .unwrap_or(line)
                .to_string();
            return Err(ChatError::Protocol(msg));
        }
        let mut events = Vec::new();
        if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
            self.model = m.to_string();
        }
        if let Some(choices) = v.get("choices").and_then(|x| x.as_arr()) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    if let Some(th) = delta.get("reasoning").and_then(|x| x.as_str()) {
                        if !th.is_empty() {
                            let chars = th.chars().count();
                            self.thinking_chars += chars;
                            events.push(OwnedEvent::Thinking { chars });
                        }
                    }
                    if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                        if !c.is_empty() {
                            self.content.push_str(c);
                            events.push(OwnedEvent::Content(c.to_string()));
                        }
                    }
                    if let Some(arr) = delta.get("tool_calls").and_then(|x| x.as_arr()) {
                        for tc in arr {
                            let idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                            self.merge_tool_call_delta(idx, tc, &mut events)?;
                        }
                    }
                }
                if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
                    self.finish_reason = fr.to_string();
                }
            }
        }
        // Final usage-only chunk has `choices: []` and a `usage` object.
        if let Some(u) = v.get("usage") {
            if !u.is_null() {
                self.usage.prompt_tokens = opt_u64(u, "prompt_tokens");
                self.usage.completion_tokens = opt_u64(u, "completion_tokens");
                self.usage.total_tokens = opt_u64(u, "total_tokens");
            }
        }
        Ok(events)
    }

    fn merge_tool_call_delta(
        &mut self,
        idx: usize,
        tc: &Json,
        events: &mut Vec<OwnedEvent>,
    ) -> Result<(), ChatError> {
        let id = tc.get("id").and_then(|x| x.as_str()).map(|s| s.to_string());
        let func = tc.get("function").cloned().unwrap_or(Json::Null);
        let name = func.get("name").and_then(|x| x.as_str()).map(|s| s.to_string());
        let arg_frag = func.get("arguments").and_then(|x| x.as_str()).map(|s| s.to_string());

        if let Some((_, existing)) = self.tool_calls_by_index.iter_mut().find(|(i, _)| *i == idx) {
            if let Some(id) = id {
                if existing.id.is_empty() {
                    existing.id = id;
                }
            }
            if let Some(name) = name {
                if existing.name.is_empty() {
                    existing.name = name;
                } else if existing.name != name {
                    // Streamed fragments of the same name are rare; append.
                    existing.name.push_str(&name);
                }
            }
            if let Some(frag) = arg_frag {
                append_arguments_fragment(&mut existing.arguments, &frag);
            }
            return Ok(());
        }

        // New tool call at this index. Most providers send it whole; if the
        // arguments are a partial JSON string we keep the raw string and
        // finalize later.
        let raw_args = arg_frag.unwrap_or_default();
        let arguments = if raw_args.trim().is_empty() {
            Json::Obj(Vec::new())
        } else {
            match json::parse(&raw_args) {
                Ok(parsed) => parsed,
                Err(_) => Json::Str(raw_args.clone()),
            }
        };
        let call = ToolCall {
            id: id.unwrap_or_default(),
            name: name.unwrap_or_default(),
            arguments,
        };
        self.tool_calls_by_index.push((idx, call.clone()));
        events.push(OwnedEvent::ToolCall(call));
        Ok(())
    }

    fn finish(mut self) -> Result<ChatResponse, ChatError> {
        let mut tool_calls = Vec::new();
        for (i, mut call) in self.tool_calls_by_index.drain(..) {
            if call.id.is_empty() {
                call.id = format!("call_{i}");
            }
            // Finalize JSON-string arguments that were streamed in fragments.
            if let Json::Str(s) = &call.arguments {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    call.arguments = Json::Obj(Vec::new());
                } else {
                    call.arguments = json::parse(trimmed).map_err(|e| {
                        ChatError::Protocol(format!(
                            "tool_call '{name}' arguments are not valid JSON: {e}",
                            name = call.name
                        ))
                    })?;
                }
            }
            tool_calls.push(call);
        }
        let finish_reason = if self.finish_reason.is_empty() {
            if tool_calls.is_empty() { "stop".into() } else { "tool_calls".into() }
        } else {
            self.finish_reason
        };
        Ok(ChatResponse {
            model: self.model,
            content: self.content,
            tool_calls,
            finish_reason,
            thought: self.thinking_chars > 0,
            thought_chars: self.thinking_chars,
            usage: self.usage,
            timings: Timings::default(),
        })
    }
}

fn append_arguments_fragment(target: &mut Json, frag: &str) {
    match target {
        Json::Str(existing) => existing.push_str(frag),
        other => {
            let prefix = other.to_string_compact();
            *other = Json::Str(format!("{prefix}{frag}"));
        }
    }
}

impl ModelClient {
    /// Stream a chat call; adapts accumulator events to [`StreamEvent`]s.
    pub fn chat_stream_events(
        &self,
        req: &ChatRequest,
        on_event: &mut dyn FnMut(&StreamEvent) -> bool,
    ) -> Result<ChatResponse, ChatError> {
        self.chat_stream_events_cancel(req, on_event, None)
    }

    /// Like [`ModelClient::chat_stream_events`], but also aborts an in-flight
    /// request when `cancel` turns true (used by `/grind` deadlines and
    /// `/cancel`). Clamps the HTTP timeout to the remaining deadline so curl
    /// itself cannot outlive the budget.
    pub fn chat_stream_events_cancel(
        &self,
        req: &ChatRequest,
        on_event: &mut dyn FnMut(&StreamEvent) -> bool,
        cancel: Option<&crate::cancel::CancelFlag>,
    ) -> Result<ChatResponse, ChatError> {
        let payload = match self.cfg.protocol {
            Protocol::Native => native_request_body(req, true),
            Protocol::OpenAi => openai_request_body(req, true),
        };
        let mut http_req = self.build_http(&payload);
        if let Some(flag) = cancel {
            if let Some(rem) = flag.remaining() {
                let secs = (rem.as_secs_f32().ceil() as u64).max(1);
                http_req.timeout_secs = http_req.timeout_secs.min(secs);
            }
        }
        let mut acc = self.accumulator_for(&req.model);
        // Three stop reasons: the caller cancelled; a line failed to parse or
        // carried an error object (status classification happens afterwards);
        // or the stream finished normally.
        let mut caller_cancelled = false;
        let mut errored = false;
        let stream_result = self.http.send_streaming_cancel(&http_req, &mut |line| {
            if caller_cancelled {
                return LineAction::Stop;
            }
            if let Some(flag) = cancel {
                if flag.is_cancelled() {
                    caller_cancelled = true;
                    return LineAction::Stop;
                }
            }
            if errored {
                // Keep draining so curl exits normally and the HTTP status is
                // available for error classification (e.g. a multi-line 404
                // JSON body); the error body text stays intact for extraction.
                acc.append_raw(line);
                return LineAction::Continue;
            }
            match acc.feed(line) {
                Ok(events) => {
                    for ev in &events {
                        if !on_event(&ev.as_event()) {
                            caller_cancelled = true;
                            return LineAction::Stop;
                        }
                    }
                    LineAction::Continue
                }
                Err(e) => {
                    acc.set_error(e);
                    errored = true;
                    LineAction::Continue
                }
            }
        }, cancel);
        if caller_cancelled {
            return Err(ChatError::Cancelled);
        }
        let sr = match stream_result {
            Ok(sr) => sr,
            Err(HttpError::Cancelled) => return Err(ChatError::Cancelled),
            Err(e) => return Err(map_http_error(e)),
        };
        if sr.status < 200 || sr.status >= 300 {
            // Error bodies (native `{"error":"…"}` / openai `{"error":{…}}`)
            // are classified by HTTP status, not as protocol errors.
            return Err(classify_http_error(sr.status, &acc.error_body_text()));
        }
        if let Some(e) = acc.take_error() {
            return Err(e);
        }
        let done = acc.finish()?;
        let _ = on_event(&StreamEvent::Done(&done));
        Ok(done)
    }
}


/// One model advertised by the endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    /// Capabilities reported by `/api/show` (native only): "completion", "tools", "thinking", …
    pub capabilities: Vec<String>,
    pub context_length: Option<u64>,
}

impl ModelInfo {
    pub fn supports_tools(&self) -> bool {
        self.capabilities.iter().any(|c| c == "tools")
    }
}

/// Build a [`ModelClient`] from an agent's configuration. Returns `None` when
/// the agent is not ready (missing `base_url` or `model`).
impl ModelClient {
    pub fn from_agent(agent: &crate::config::AgentConfig) -> Option<ModelClient> {
        let base_url = agent.base_url.clone()?;
        if base_url.trim().is_empty() {
            return None;
        }
        let model_ok = agent
            .model
            .as_deref()
            .map(|m| !m.trim().is_empty())
            .unwrap_or(false);
        if !model_ok {
            return None;
        }
        Some(ModelClient::new(ClientConfig {
            base_url,
            protocol: agent.protocol,
            api_key: agent.api_key.clone(),
            timeout_secs: agent.request_timeout_seconds.max(1),
        }))
    }

    /// Build a [`ChatRequest`] from an agent config: model, default sampling
    /// options (temperature, context limit, output cap) and the given messages.
    pub fn request_for_agent(
        agent: &crate::config::AgentConfig,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDef>,
    ) -> Option<ChatRequest> {
        let model = agent.model.clone()?;
        let mut req = ChatRequest::new(model, messages);
        req.tools = tools;
        req.temperature = Some(agent.temperature);
        req.max_output_tokens = agent.max_output_tokens;
        req.context_limit = agent.context_limit;
        Some(req)
    }
}

impl ModelClient {
    /// GET a JSON document (discovery calls: `/api/tags`, `/api/show`, `/v1/models`).
    fn get_json(&self, path: &str, timeout_secs: u64) -> Result<Json, ChatError> {
        let url = join_url(&self.cfg.base_url, path);
        let mut req = HttpRequest::get(&url, timeout_secs);
        if let Some(key) = &self.cfg.api_key {
            if !key.trim().is_empty() {
                req = req.with_header("Authorization", format!("Bearer {key}"));
            }
        }
        let resp = self.http.send(&req).map_err(map_http_error)?;
        if resp.status < 200 || resp.status >= 300 {
            return Err(classify_http_error(resp.status, &resp.body));
        }
        json::parse(&resp.body)
            .map_err(|e| ChatError::Protocol(format!("invalid JSON from {path}: {e}")))
    }

    /// List models via the agent's protocol:
    /// native → `/api/tags`, openai → `/v1/models`.
    pub fn list_models(&self) -> Result<Vec<ModelInfo>, ChatError> {
        let timeout = self.cfg.timeout_secs.min(60).max(1);
        match self.cfg.protocol {
            Protocol::Native => {
                let v = self.get_json(NATIVE_TAGS_PATH, timeout)?;
                let mut out = Vec::new();
                if let Some(arr) = v.get("models").and_then(|x| x.as_arr()) {
                    for m in arr {
                        let id = m
                            .get("name")
                            .and_then(|x| x.as_str())
                            .or_else(|| m.get("model").and_then(|x| x.as_str()));
                        if let Some(id) = id {
                            out.push(ModelInfo {
                                id: id.to_string(),
                                capabilities: Vec::new(),
                                context_length: None,
                            });
                        }
                    }
                }
                Ok(out)
            }
            Protocol::OpenAi => {
                let v = self.get_json(OPENAI_MODELS_PATH, timeout)?;
                let mut out = Vec::new();
                if let Some(arr) = v.get("data").and_then(|x| x.as_arr()) {
                    for m in arr {
                        if let Some(id) = m.get("id").and_then(|x| x.as_str()) {
                            out.push(ModelInfo {
                                id: id.to_string(),
                                capabilities: Vec::new(),
                                context_length: None,
                            });
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    /// Native `/api/show`: returns capabilities ("completion", "tools", "thinking").
    /// Not available on the OpenAI surface (`None`).
    pub fn show_model(&self, model: &str) -> Result<Option<ModelInfo>, ChatError> {
        if self.cfg.protocol != Protocol::Native {
            return Ok(None);
        }
        let url = join_url(&self.cfg.base_url, NATIVE_SHOW_PATH);
        let mut req = HttpRequest::post_json(
            &url,
            Json::obj(vec![("model", Json::str(model))]).to_string_compact(),
            self.cfg.timeout_secs.min(60).max(1),
        );
        if let Some(key) = &self.cfg.api_key {
            if !key.trim().is_empty() {
                req = req.with_header("Authorization", format!("Bearer {key}"));
            }
        }
        let resp = self.http.send(&req).map_err(map_http_error)?;
        if resp.status < 200 || resp.status >= 300 {
            return Err(classify_http_error(resp.status, &resp.body));
        }
        let v = json::parse(&resp.body)
            .map_err(|e| ChatError::Protocol(format!("invalid JSON from /api/show: {e}")))?;
        let capabilities = v
            .get("capabilities")
            .and_then(|x| x.as_arr())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(Some(ModelInfo {
            id: model.to_string(),
            capabilities,
            context_length: None,
        }))
    }
}

/// Retry policy for model calls: retry retryable errors with exponential
/// backoff (1s, 2s, 4s, … capped), honouring a cancellation check between
/// attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Additional attempts after the first (0 = no retries).
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 2,
            base_delay_ms: 1000,
            max_delay_ms: 15_000,
        }
    }
}

impl RetryPolicy {
    pub fn no_retries() -> Self {
        RetryPolicy {
            max_retries: 0,
            base_delay_ms: 0,
            max_delay_ms: 0,
        }
    }

    /// Delay before attempt number `attempt` (1-based: the delay after the
    /// first failure is `base_delay_ms`).
    pub fn delay_for(&self, attempt: u32) -> u64 {
        if attempt == 0 {
            return 0;
        }
        let shift = (attempt - 1).min(20);
        let factor = 1u64 << shift;
        self.base_delay_ms
            .saturating_mul(factor)
            .min(self.max_delay_ms.max(self.base_delay_ms))
    }
}

impl ModelClient {
    /// Run `op` with retries per [`RetryPolicy`]. `is_cancelled` is checked
    /// before each retry sleep; `on_retry` is informed of each scheduled retry
    /// (attempt number, delay, error) so the UI can show it.
    pub fn with_retry<T, F, C, R>(
        policy: &RetryPolicy,
        mut op: F,
        mut is_cancelled: C,
        mut on_retry: R,
    ) -> Result<T, ChatError>
    where
        F: FnMut() -> Result<T, ChatError>,
        C: FnMut() -> bool,
        R: FnMut(u32, u64, &ChatError),
    {
        let mut attempt: u32 = 0;
        loop {
            match op() {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if !e.is_retryable() || attempt >= policy.max_retries {
                        return Err(e);
                    }
                    if is_cancelled() {
                        return Err(ChatError::Cancelled);
                    }
                    attempt += 1;
                    let delay = policy.delay_for(attempt);
                    on_retry(attempt, delay, &e);
                    if delay > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                }
            }
        }
    }

    /// `chat` with retries (streaming variants are retried by the caller at
    /// the request level after a failure that occurred before any output).
    pub fn chat_with_retry(
        &self,
        req: &ChatRequest,
        policy: &RetryPolicy,
        on_retry: &mut dyn FnMut(u32, u64, &ChatError),
    ) -> Result<ChatResponse, ChatError> {
        Self::with_retry(policy, || self.chat(req), || false, |a, d, e| on_retry(a, d, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Protocol;

    fn client(protocol: Protocol) -> ModelClient {
        ModelClient::new(ClientConfig {
            base_url: "http://127.0.0.1:1".into(),
            protocol,
            api_key: None,
            timeout_secs: 5,
        })
    }

    #[test]
    fn join_url_handles_variants() {
        assert_eq!(
            join_url("https://h.ts.net", "/api/chat"),
            "https://h.ts.net/api/chat"
        );
        assert_eq!(
            join_url("https://h.ts.net/", "/api/chat"),
            "https://h.ts.net/api/chat"
        );
        assert_eq!(
            join_url("https://h.ts.net/v1", "/v1/chat/completions"),
            "https://h.ts.net/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://h.ts.net/v1/", "/v1/chat/completions"),
            "https://h.ts.net/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://h.ts.net/proxy/v1", "/v1/chat/completions"),
            "https://h.ts.net/proxy/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://h.ts.net/api", "/api/chat"),
            "https://h.ts.net/api/chat"
        );
    }

    #[test]
    fn chat_urls_per_protocol() {
        let n = client(Protocol::Native);
        assert_eq!(n.chat_url(), "http://127.0.0.1:1/api/chat");
        let o = client(Protocol::OpenAi);
        assert_eq!(o.chat_url(), "http://127.0.0.1:1/v1/chat/completions");
    }

    #[test]
    fn native_error_shapes() {
        let e = classify_http_error(404, r#"{"error":"model 'x' not found"}"#);
        assert!(matches!(&e, ChatError::ModelNotFound(m) if m.contains("not found")));
        assert!(!e.is_retryable());
        let e = classify_http_error(400, r#"{"error":"x does not support tools"}"#);
        assert!(matches!(&e, ChatError::ToolsUnsupported(m) if m.contains("tools")));
        let e = classify_http_error(500, r#"{"error":"boom"}"#);
        assert!(e.is_retryable());
        let e = classify_http_error(429, "slow down");
        assert!(matches!(e, ChatError::Server { status: 429, .. }) && e.is_retryable());
        let e = classify_http_error(401, r#"{"error":"nope"}"#);
        assert!(matches!(e, ChatError::Auth(_)));
        assert!(!ChatError::Cancelled.is_retryable());
        assert!(!ChatError::Protocol("x".into()).is_retryable());
        assert!(!ChatError::Client("x".into()).is_retryable());
        assert!(format!("{}", ChatError::Client("x".into())).contains("client error"));
        assert!(ChatError::Timeout("x".into()).is_retryable());
        assert!(ChatError::Network("x".into()).is_retryable());
    }

    #[test]
    fn openai_error_shapes() {
        let e = classify_http_error(
            404,
            r#"{"error":{"message":"model 'm' not found","type":"not_found_error","param":null,"code":null}}"#,
        );
        assert!(matches!(&e, ChatError::ModelNotFound(m) if m == "model 'm' not found"));
        let e = classify_http_error(
            400,
            r#"{"error":{"message":"… does not support tools","type":"invalid_request_error"}}"#,
        );
        assert!(matches!(&e, ChatError::ToolsUnsupported(m) if m.contains("tools")));
        assert_eq!(extract_error_message("plain text oops"), "plain text oops");
        assert_eq!(extract_error_message(""), "(empty error body)");
    }

    #[test]
    fn native_request_body_shape() {
        let mut req = ChatRequest::new(
            "qwen3-coder:30b",
            vec![
                ChatMessage::system("sys"),
                ChatMessage::user("hi"),
                ChatMessage {
                    role: "assistant".into(),
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_abc".into(),
                        name: "get_weather".into(),
                        arguments: json::parse(r#"{"city":"Melbourne"}"#).unwrap(),
                    }],
                    tool_call_id: None,
                    tool_name: None,
                },
                ChatMessage::tool_result(
                    &ToolCall {
                        id: "call_abc".into(),
                        name: "get_weather".into(),
                        arguments: Json::Null,
                    },
                    r#"{"temp":21}"#,
                ),
            ],
        );
        req.tools.push(ToolDef {
            name: "get_weather".into(),
            description: "weather".into(),
            parameters: json::parse(r#"{"type":"object","properties":{"city":{"type":"string"}}}"#).unwrap(),
        });
        req.temperature = Some(0.2);
        req.max_output_tokens = Some(512);
        req.context_limit = Some(32768);
        req.seed = Some(7);
        req.stop = vec!["<|im_end|>".into()];
        req.json_mode = true;
        let body = native_request_body(&req, true);
        assert_eq!(body.get("model").unwrap().as_str(), Some("qwen3-coder:30b"));
        assert_eq!(body.get("stream").unwrap().as_bool(), Some(true));
        assert_eq!(body.get("format").unwrap().as_str(), Some("json"));
        let opts = body.get("options").unwrap();
        assert_eq!(opts.get("temperature").unwrap().as_f64(), Some(0.2));
        assert_eq!(opts.get("num_predict").unwrap().as_i64(), Some(512));
        assert_eq!(opts.get("num_ctx").unwrap().as_i64(), Some(32768));
        assert_eq!(opts.get("seed").unwrap().as_i64(), Some(7));
        assert_eq!(
            opts.get("stop").unwrap().as_arr().unwrap()[0].as_str(),
            Some("<|im_end|>")
        );
        let msgs = body.get("messages").unwrap().as_arr().unwrap();
        // assistant tool call: arguments object + index inside function
        let asst = &msgs[2];
        let tc = &asst.get("tool_calls").unwrap().as_arr().unwrap()[0];
        assert!(tc.get("function").unwrap().get("arguments").unwrap().get("city").is_some());
        assert_eq!(
            tc.get("function").unwrap().get("index").unwrap().as_i64(),
            Some(0)
        );
        // tool result: tool_name present, no tool_call_id
        let tool_msg = &msgs[3];
        assert_eq!(tool_msg.get("role").unwrap().as_str(), Some("tool"));
        assert_eq!(
            tool_msg.get("tool_name").unwrap().as_str(),
            Some("get_weather")
        );
        assert!(tool_msg.get("tool_call_id").is_none());
        // tools sent with parameters schema
        let tools = body.get("tools").unwrap().as_arr().unwrap();
        assert_eq!(
            tools[0].get("function").unwrap().get("name").unwrap().as_str(),
            Some("get_weather")
        );
    }

    #[test]
    fn openai_request_body_shape() {
        let mut req = ChatRequest::new(
            "qwen3-coder:30b",
            vec![
                ChatMessage::user("hi"),
                ChatMessage {
                    role: "assistant".into(),
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_abc".into(),
                        name: "get_weather".into(),
                        arguments: json::parse(r#"{"city":"Melbourne"}"#).unwrap(),
                    }],
                    tool_call_id: None,
                    tool_name: None,
                },
                ChatMessage::tool_result(
                    &ToolCall {
                        id: "call_abc".into(),
                        name: "get_weather".into(),
                        arguments: Json::Null,
                    },
                    "{}",
                ),
            ],
        );
        req.max_output_tokens = Some(100);
        req.context_limit = Some(8192); // must NOT be serialized on this surface
        req.json_mode = true;
        let body = openai_request_body(&req, false);
        assert_eq!(body.get("stream").unwrap().as_bool(), Some(false));
        assert_eq!(body.get("max_tokens").unwrap().as_i64(), Some(100));
        assert!(body.get("options").is_none());
        assert!(body.get("num_ctx").is_none());
        assert_eq!(
            body.get("response_format").unwrap().get("type").unwrap().as_str(),
            Some("json_object")
        );
        // Streaming requests ask for the usage chunk; non-streaming does not.
        assert!(body.get("stream_options").is_none());
        let stream_body = openai_request_body(&req, true);
        assert_eq!(
            stream_body.get("stream_options").unwrap().get("include_usage").unwrap().as_bool(),
            Some(true)
        );
        let msgs = body.get("messages").unwrap().as_arr().unwrap();
        let tc = &msgs[1].get("tool_calls").unwrap().as_arr().unwrap()[0];
        // arguments are a JSON string on this surface
        let args = tc.get("function").unwrap().get("arguments").unwrap().as_str().unwrap();
        assert_eq!(args, r#"{"city":"Melbourne"}"#);
        // tool result carries tool_call_id
        let tool_msg = &msgs[2];
        assert_eq!(tool_msg.get("tool_call_id").unwrap().as_str(), Some("call_abc"));
    }

    #[test]
    fn parse_native_response_verified_shape() {
        let v = json::parse(
            r#"{
              "model": "mistral:7b",
              "message": {"role": "assistant", "content": " Pong!"},
              "done": true, "done_reason": "length",
              "total_duration": 221951125, "load_duration": 12824750,
              "prompt_eval_count": 13, "prompt_eval_cached_count": 12,
              "prompt_eval_duration": 37579000, "eval_count": 8, "eval_duration": 162646000
            }"#,
        )
        .unwrap();
        let r = parse_native_response(&v, "fallback").unwrap();
        assert_eq!(r.model, "mistral:7b");
        assert_eq!(r.content, " Pong!");
        assert_eq!(r.finish_reason, "length");
        assert!(r.was_truncated());
        assert!(!r.thought);
        assert_eq!(r.usage.prompt_tokens, 13);
        assert_eq!(r.usage.completion_tokens, 8);
        assert_eq!(r.usage.total_tokens, 21);
        assert_eq!(r.timings.total_duration_ns, 221951125);
        assert_eq!(r.timings.prompt_eval_cached_count, 12);
    }

    #[test]
    fn parse_native_thinking_and_tools() {
        let v = json::parse(
            r#"{
              "model": "qwen3:30b",
              "message": {"role": "assistant", "content": "391", "thinking": "Okay, let's see..."},
              "done": true, "done_reason": "stop"
            }"#,
        )
        .unwrap();
        let r = parse_native_response(&v, "x").unwrap();
        assert_eq!(r.content, "391");
        assert!(r.thought);
        assert_eq!(r.thought_chars, "Okay, let's see...".chars().count());
        // thinking text must not be exposed anywhere on ChatResponse
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("Okay, let's see"), "thinking leaked into Debug: {dbg}");

        let v = json::parse(
            r#"{
              "model": "mistral:7b",
              "message": {"role": "assistant", "content": "", "tool_calls": [
                {"id": "call_x", "function": {"index": 0, "name": "get_weather", "arguments": {"city": "Melbourne"}}}
              ]},
              "done": true, "done_reason": "stop"
            }"#,
        )
        .unwrap();
        let r = parse_native_response(&v, "x").unwrap();
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].id, "call_x");
        assert_eq!(r.tool_calls[0].name, "get_weather");
        assert_eq!(
            r.tool_calls[0].arguments.get("city").unwrap().as_str(),
            Some("Melbourne")
        );
        assert_eq!(r.finish_reason, "stop");
    }

    #[test]
    fn parse_openai_response_verified_shape() {
        let v = json::parse(
            r#"{
              "id": "chatcmpl-929", "object": "chat.completion", "model": "mistral:7b",
              "usage": {"prompt_tokens": 13, "completion_tokens": 8, "total_tokens": 21},
              "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": " Pong!"}}]
            }"#,
        )
        .unwrap();
        let r = parse_openai_response(&v, "x").unwrap();
        assert_eq!(r.content, " Pong!");
        assert_eq!(r.usage.total_tokens, 21);
        assert_eq!(r.finish_reason, "stop");
        assert!(!r.thought);

        // thinking + tool call with string arguments
        let v = json::parse(
            r#"{
              "model": "qwen3:30b",
              "choices": [{"index": 0, "finish_reason": "tool_calls",
                "message": {"role": "assistant", "content": "", "reasoning": "hmm ok",
                  "tool_calls": [{"id": "call_ym88sjww", "index": 0, "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"Melbourne, Australia\"}"}}]}}]
            }"#,
        )
        .unwrap();
        let r = parse_openai_response(&v, "x").unwrap();
        assert!(r.thought);
        assert_eq!(r.thought_chars, 6);
        assert_eq!(r.tool_calls[0].name, "get_weather");
        assert_eq!(
            r.tool_calls[0].arguments.get("city").unwrap().as_str(),
            Some("Melbourne, Australia")
        );
        assert_eq!(r.finish_reason, "tool_calls");
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("hmm ok"), "reasoning leaked into Debug: {dbg}");
    }

    // ---- streaming accumulators -------------------------------------------

    fn collect_native(lines: &[&str]) -> (Vec<OwnedEvent>, ChatResponse) {
        let mut a = Accumulator::Native(NativeAccumulator::new("m"));
        let mut events = Vec::new();
        for l in lines {
            events.extend(a.feed(l).unwrap());
        }
        let done = a.finish().unwrap();
        (events, done)
    }

    fn collect_openai(lines: &[&str]) -> (Vec<OwnedEvent>, ChatResponse) {
        let mut a = Accumulator::OpenAi(OpenAiAccumulator::new("m"));
        let mut events = Vec::new();
        for l in lines {
            events.extend(a.feed(l).unwrap());
        }
        let done = a.finish().unwrap();
        (events, done)
    }

    #[test]
    fn native_stream_accumulates_content_and_stats() {
        let (events, done) = collect_native(&[
            r#"{"model":"mistral:7b","message":{"role":"assistant","content":" P"},"done":false}"#,
            r#"{"model":"mistral:7b","message":{"role":"assistant","content":"ong"},"done":false}"#,
            r#"{"model":"mistral:7b","message":{"role":"assistant","content":""},"done":true,"done_reason":"length","total_duration":221951125,"prompt_eval_count":13,"prompt_eval_cached_count":12,"eval_count":8,"eval_duration":162646000}"#,
        ]);
        let content: String = events
            .iter()
            .filter_map(|e| match e {
                OwnedEvent::Content(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(content, " Pong");
        assert_eq!(done.content, " Pong");
        assert_eq!(done.finish_reason, "length");
        assert_eq!(done.usage.total_tokens, 21);
        assert_eq!(done.timings.prompt_eval_cached_count, 12);
        assert_eq!(done.model, "mistral:7b");
        assert!(!done.thought);
    }

    #[test]
    fn native_stream_thinking_and_tools() {
        let (events, done) = collect_native(&[
            r#"{"model":"qwen3:30b","message":{"role":"assistant","content":"","thinking":"Okay"},"done":false}"#,
            r#"{"model":"qwen3:30b","message":{"role":"assistant","content":"","thinking":", yes"},"done":false}"#,
            r#"{"model":"qwen3:30b","message":{"role":"assistant","content":"391"},"done":false}"#,
            r#"{"model":"qwen3:30b","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop"}"#,
        ]);
        let thought_chars: usize = events
            .iter()
            .filter_map(|e| match e {
                OwnedEvent::Thinking { chars } => Some(*chars),
                _ => None,
            })
            .sum();
        assert_eq!(thought_chars, "Okay, yes".chars().count());
        assert!(done.thought);
        assert_eq!(done.thought_chars, "Okay, yes".chars().count());
        assert_eq!(done.content, "391");

        let (events, done) = collect_native(&[
            r#"{"model":"mistral:7b","message":{"role":"assistant","content":"","tool_calls":[{"id":"call_rd1akpg5","function":{"index":0,"name":"get_weather","arguments":{"city":"Melbourne, Australia"}}}]},"done":false}"#,
            r#"{"model":"mistral:7b","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop"}"#,
        ]);
        assert!(matches!(&events[0], OwnedEvent::ToolCall(tc) if tc.name == "get_weather"));
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(
            done.tool_calls[0].arguments.get("city").unwrap().as_str(),
            Some("Melbourne, Australia")
        );
    }

    #[test]
    fn openai_stream_accumulates_chunks_usage_and_done() {
        let (events, done) = collect_openai(&[
            r#"data: {"id":"chatcmpl-929","object":"chat.completion.chunk","model":"mistral:7b","choices":[{"index":0,"delta":{"role":"assistant","content":" P"},"finish_reason":null}]}"#,
            r#"data: {"id":"chatcmpl-929","object":"chat.completion.chunk","model":"mistral:7b","choices":[{"index":0,"delta":{"content":"ong"},"finish_reason":null}]}"#,
            r#"data: {"id":"chatcmpl-929","object":"chat.completion.chunk","model":"mistral:7b","choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#,
            r#"data: {"id":"chatcmpl-929","object":"chat.completion.chunk","model":"mistral:7b","choices":[],"usage":{"prompt_tokens":13,"prompt_tokens_details":{"cached_tokens":12},"completion_tokens":8,"total_tokens":21}}"#,
            "data: [DONE]",
        ]);
        let content: String = events
            .iter()
            .filter_map(|e| match e {
                OwnedEvent::Content(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(content, " Pong");
        assert_eq!(done.content, " Pong");
        assert_eq!(done.finish_reason, "length");
        assert_eq!(done.usage.prompt_tokens, 13);
        assert_eq!(done.usage.total_tokens, 21);
        assert_eq!(done.model, "mistral:7b");
    }

    #[test]
    fn openai_stream_reasoning_and_tool_calls() {
        let (_events, done) = collect_openai(&[
            r#"data: {"id":"x","model":"qwen3:30b","choices":[{"index":0,"delta":{"role":"assistant","content":"","reasoning":"Okay"},"finish_reason":null}]}"#,
            r#"data: {"id":"x","model":"qwen3:30b","choices":[{"index":0,"delta":{"content":"","reasoning":", let me think."},"finish_reason":null}]}"#,
            r#"data: {"id":"x","model":"qwen3:30b","choices":[{"index":0,"delta":{"content":"391"},"finish_reason":null}]}"#,
            r#"data: {"id":"x","model":"qwen3:30b","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(done.content, "391");
        assert!(done.thought);
        assert_eq!(done.thought_chars, "Okay, let me think.".chars().count());
        assert!(!done.was_truncated());

        let (events, done) = collect_openai(&[
            r#"data: {"id":"c","model":"mistral:7b","choices":[{"index":0,"delta":{"role":"assistant","content":"","tool_calls":[{"id":"call_7n025qym","index":0,"type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Melbourne, Australia\"}"}}]},"finish_reason":null}]}"#,
            r#"data: {"id":"c","model":"mistral:7b","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ]);
        assert!(matches!(&events[0], OwnedEvent::ToolCall(tc) if tc.name == "get_weather"));
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(
            done.tool_calls[0].arguments.get("city").unwrap().as_str(),
            Some("Melbourne, Australia")
        );
        assert_eq!(done.finish_reason, "tool_calls");
    }

    #[test]
    fn openai_stream_fragmented_tool_arguments() {
        let (_, done) = collect_openai(&[
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_weather","arguments":"{\"ci"}}]},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ty\":\"Oslo\"}"}}]},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "call_1");
        assert_eq!(
            done.tool_calls[0].arguments.get("city").unwrap().as_str(),
            Some("Oslo")
        );
    }

    #[test]
    fn stream_invalid_json_is_protocol_error() {
        let mut a = Accumulator::Native(NativeAccumulator::new("m"));
        assert!(matches!(a.feed("not json"), Err(ChatError::Protocol(_))));
        let mut a = Accumulator::OpenAi(OpenAiAccumulator::new("m"));
        assert!(matches!(
            a.feed("data: {broken"),
            Err(ChatError::Protocol(_))
        ));
        // SSE comment lines are ignored
        assert_eq!(a.feed(": keepalive").unwrap(), vec![]);
    }

    #[test]
    fn stream_error_object_inside_200() {
        let mut a = Accumulator::Native(NativeAccumulator::new("m"));
        let r = a.feed(r#"{"error":"model exploded"}"#);
        assert!(matches!(r, Err(ChatError::Protocol(m)) if m.contains("model exploded")));
        let mut a = Accumulator::OpenAi(OpenAiAccumulator::new("m"));
        let r = a.feed(r#"data: {"error":{"message":"rate limited","type":"rate_limit"}}"#);
        assert!(matches!(r, Err(ChatError::Protocol(m)) if m.contains("rate limited")));
    }

    #[test]
    fn tool_result_message_builders() {
        let call = ToolCall {
            id: "call_1".into(),
            name: "get_weather".into(),
            arguments: Json::Null,
        };
        let m = ChatMessage::tool_result(&call, "sunny");
        assert_eq!(m.role, "tool");
        assert_eq!(m.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(m.tool_name.as_deref(), Some("get_weather"));
        assert_eq!(m.content, "sunny");
    }

    #[test]
    fn tools_unsupported_classification() {
        let e = classify_http_error(
            400,
            r#"{"error":"registry.ollama.ai/library/neuraldaredevil-8b-abliterated:latest does not support tools"}"#,
        );
        assert!(matches!(&e, ChatError::ToolsUnsupported(m) if m.contains("does not support tools")));
        assert!(!e.is_retryable());
        let e = classify_http_error(
            400,
            r#"{"error":{"message":"registry.ollama.ai/library/x:latest does not support tools","type":"invalid_request_error"}}"#,
        );
        assert!(matches!(e, ChatError::ToolsUnsupported(_)));
        // An unrelated 400 remains BadRequest.
        let e = classify_http_error(400, r#"{"error":"invalid option"}"#);
        assert!(matches!(e, ChatError::BadRequest(_)));
        assert!(format!("{}", ChatError::ToolsUnsupported("x".into())).contains("tools"));
    }

    #[test]
    fn retry_policy_delays() {
        let p = RetryPolicy { max_retries: 4, base_delay_ms: 1000, max_delay_ms: 5000 };
        assert_eq!(p.delay_for(0), 0);
        assert_eq!(p.delay_for(1), 1000);
        assert_eq!(p.delay_for(2), 2000);
        assert_eq!(p.delay_for(3), 4000);
        assert_eq!(p.delay_for(4), 5000); // capped
        let z = RetryPolicy::no_retries();
        assert_eq!(z.max_retries, 0);
        assert_eq!(z.delay_for(1), 0);
        let d = RetryPolicy::default();
        assert_eq!(d.max_retries, 2);
        assert_eq!(d.delay_for(1), 1000);
    }

    #[test]
    fn with_retry_retries_transient_and_stops_on_fatal() {
        use std::cell::RefCell;
        let policy = RetryPolicy { max_retries: 3, base_delay_ms: 0, max_delay_ms: 0 };
        // Two transient failures then success.
        let attempts = RefCell::new(0u32);
        let r: Result<u32, ChatError> = ModelClient::with_retry(
            &policy,
            || {
                *attempts.borrow_mut() += 1;
                match *attempts.borrow() {
                    1 | 2 => Err(ChatError::Server { status: 503, message: "busy".into() }),
                    n => Ok(n),
                }
            },
            || false,
            |_, _, _| {},
        );
        assert_eq!(r.unwrap(), 3);
        assert_eq!(*attempts.borrow(), 3);

        // Fatal error is not retried.
        let attempts = RefCell::new(0u32);
        let r: Result<u32, ChatError> = ModelClient::with_retry(
            &policy,
            || {
                *attempts.borrow_mut() += 1;
                Err(ChatError::ModelNotFound("nope".into()))
            },
            || false,
            |_, _, _| {},
        );
        assert!(matches!(r, Err(ChatError::ModelNotFound(_))));
        assert_eq!(*attempts.borrow(), 1);

        // Exhausted retries return the last error, and retry callbacks fire.
        let attempts = RefCell::new(0u32);
        let notices = RefCell::new(Vec::new());
        let r: Result<u32, ChatError> = ModelClient::with_retry(
            &policy,
            || {
                *attempts.borrow_mut() += 1;
                Err(ChatError::Network("reset".into()))
            },
            || false,
            |a, d, _| notices.borrow_mut().push((a, d)),
        );
        assert!(matches!(r, Err(ChatError::Network(_))));
        assert_eq!(*attempts.borrow(), 4); // 1 + 3 retries
        assert_eq!(*notices.borrow(), vec![(1, 0), (2, 0), (3, 0)]);

        // Cancellation between attempts stops the loop.
        let attempts = RefCell::new(0u32);
        let r: Result<u32, ChatError> = ModelClient::with_retry(
            &policy,
            || {
                *attempts.borrow_mut() += 1;
                Err(ChatError::Timeout("slow".into()))
            },
            || *attempts.borrow() >= 1,
            |_, _, _| {},
        );
        assert!(matches!(r, Err(ChatError::Cancelled)));
        assert_eq!(*attempts.borrow(), 1);
    }

    #[test]
    fn model_info_tool_support() {
        let m = ModelInfo {
            id: "qwen3:30b".into(),
            capabilities: vec!["completion".into(), "tools".into(), "thinking".into()],
            context_length: None,
        };
        assert!(m.supports_tools());
        let m = ModelInfo { id: "llama2-uncensored".into(), capabilities: vec!["completion".into()], context_length: None };
        assert!(!m.supports_tools());
    }
}
