//! Phase 2 integration tests: the model clients against a local mock server
//! that replays the response shapes recorded from the live endpoint in
//! `probes/results/` (fixtures in `tests/fixtures/mock/`).
//!
//! Requires `python3` (runs `tests/mock_server.py`) and `curl`.

mod common;

use common::*;
use harness::client::{
    ChatError, ChatMessage, ChatRequest, ClientConfig, ModelClient, RetryPolicy, StreamEvent,
    ToolDef, ToolCall,
};
use harness::json::{self};
use harness::types::Protocol;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Chat: streaming over both protocols, fixtures recorded from the live endpoint
// ---------------------------------------------------------------------------

#[test]
fn native_stream_chat_replays_recorded_shape() {
    let mock = Mock::start(&route("/api/chat", "native_stream_chat.txt", "application/x-ndjson"));
    let client = mock.client(Protocol::Native);
    let mut req = simple_request("mistral:7b");
    req.context_limit = Some(32768);

    let mut deltas: Vec<String> = Vec::new();
    let mut done_event = false;
    let resp = client
        .chat_stream(&req, &mut |ev| {
            match ev {
                StreamEvent::Content(s) => deltas.push(s.to_string()),
                StreamEvent::Done(_) => done_event = true,
                _ => {}
            }
            true
        })
        .expect("stream call");
    assert_eq!(resp.content, " Pong! (This is a reference");
    assert_eq!(deltas.concat(), " Pong! (This is a reference");
    assert!(done_event);
    assert_eq!(resp.finish_reason, "length");
    assert!(resp.was_truncated());
    assert_eq!(resp.model, "mistral:7b");
    assert_eq!(resp.usage.prompt_tokens, 13);
    assert_eq!(resp.usage.completion_tokens, 8);
    assert_eq!(resp.timings.prompt_eval_cached_count, 12);
    assert!(!resp.thought);
    assert!(resp.tool_calls.is_empty());

    // The request went to /api/chat with the native options block.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].get("path").unwrap().as_str(), Some("/api/chat"));
    let body = req_json(&reqs[0]);
    assert_eq!(body.get("stream").unwrap().as_bool(), Some(true));
    assert_eq!(body.get("model").unwrap().as_str(), Some("mistral:7b"));
    let opts = body.get("options").unwrap();
    assert_eq!(opts.get("num_ctx").unwrap().as_i64(), Some(32768));
    assert_eq!(opts.get("num_predict").unwrap().as_i64(), Some(64));
    assert_eq!(opts.get("temperature").unwrap().as_f64(), Some(0.2));
    // No Authorization header when no api_key configured.
    assert!(!reqs[0].get("headers").unwrap().get("authorization").is_some());
}

#[test]
fn openai_stream_chat_replays_recorded_shape() {
    let mock = Mock::start(&route(
        "/v1/chat/completions",
        "openai_stream_chat.txt",
        "text/event-stream",
    ));
    let client = mock.client_with(Protocol::OpenAi, Some("sk-test-secret-123"), 10);

    let mut deltas: Vec<String> = Vec::new();
    let resp = client
        .chat_stream(&simple_request("mistral:7b"), &mut |ev| {
            if let StreamEvent::Content(s) = ev {
                deltas.push(s.to_string());
            }
            true
        })
        .expect("stream call");
    assert_eq!(resp.content, " Pong! (This is a reference");
    assert_eq!(deltas.concat(), " Pong! (This is a reference");
    assert_eq!(resp.finish_reason, "length");
    assert!(resp.was_truncated());
    assert_eq!(resp.usage.prompt_tokens, 13);
    assert_eq!(resp.usage.completion_tokens, 8);
    assert_eq!(resp.usage.total_tokens, 21);
    assert!(!resp.thought);

    // Request shape on the OpenAI surface: max_tokens, no options/num_ctx.
    let reqs = mock.requests();
    assert_eq!(reqs[0].get("path").unwrap().as_str(), Some("/v1/chat/completions"));
    let body = req_json(&reqs[0]);
    assert_eq!(body.get("max_tokens").unwrap().as_i64(), Some(64));
    assert!(body.get("options").is_none());
    // The bearer key was sent (and it never appears in the URL).
    let auth = reqs[0]
        .get("headers")
        .unwrap()
        .get("authorization")
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(auth, "Bearer sk-test-secret-123");
}

#[test]
fn thinking_is_stripped_but_counted_native() {
    let mock = Mock::start(&route("/api/chat", "native_stream_think.txt", "application/x-ndjson"));
    let client = mock.client(Protocol::Native);
    let mut req = simple_request("qwen3:30b");
    req.max_output_tokens = None;

    let mut thinking_events = 0usize;
    let mut thinking_chars = 0usize;
    let mut content = String::new();
    let resp = client
        .chat_stream(&req, &mut |ev| {
            match ev {
                StreamEvent::Thinking { chars } => {
                    thinking_events += 1;
                    thinking_chars += chars;
                }
                StreamEvent::Content(s) => content.push_str(s),
                _ => {}
            }
            true
        })
        .expect("stream call");
    assert_eq!(thinking_events, 80);
    assert_eq!(thinking_chars, 333);
    assert!(resp.thought);
    assert_eq!(resp.thought_chars, 333);
    assert_eq!(content, "");
    assert_eq!(resp.content, "");
    // Nothing from the private `thinking` text is surfaced on the response.
    let dbg = format!("{resp:?}");
    assert!(!dbg.contains("Okay"), "private thinking leaked: {dbg}");
    assert!(!dbg.contains("asking"), "private thinking leaked: {dbg}");
}

#[test]
fn thinking_is_stripped_but_counted_openai() {
    let mock = Mock::start(&route(
        "/v1/chat/completions",
        "openai_stream_think.txt",
        "text/event-stream",
    ));
    let client = mock.client(Protocol::OpenAi);
    let mut req = simple_request("qwen3:30b");
    req.max_output_tokens = None;
    let mut thinking_chars = 0usize;
    let resp = client
        .chat_stream(&req, &mut |ev| {
            if let StreamEvent::Thinking { chars } = ev {
                thinking_chars += chars;
            }
            true
        })
        .expect("stream call");
    assert!(thinking_chars > 0);
    assert_eq!(resp.thought_chars, thinking_chars);
    assert!(resp.thought);
    let dbg = format!("{resp:?}");
    assert!(!dbg.contains("Okay"), "private reasoning leaked: {dbg}");
}

// ---------------------------------------------------------------------------
// Tool calls
// ---------------------------------------------------------------------------

fn weather_tool() -> ToolDef {
    ToolDef {
        name: "get_weather".into(),
        description: "Get the weather for a city".into(),
        parameters: json::parse(
            r#"{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}"#,
        )
        .unwrap(),
    }
}

#[test]
fn native_stream_toolcall_normalizes_object_arguments() {
    let mock = Mock::start(&route("/api/chat", "native_stream_toolcall.txt", "application/x-ndjson"));
    let client = mock.client(Protocol::Native);
    let mut req = simple_request("mistral:7b");
    req.tools.push(weather_tool());

    let mut saw_tool_event = false;
    let resp = client
        .chat_stream(&req, &mut |ev| {
            if matches!(ev, StreamEvent::ToolCall(_)) {
                saw_tool_event = true;
            }
            true
        })
        .expect("stream call");
    assert!(saw_tool_event);
    assert_eq!(resp.tool_calls.len(), 1);
    let tc = &resp.tool_calls[0];
    assert_eq!(tc.id, "call_rd1akpg5");
    assert_eq!(tc.name, "get_weather");
    assert_eq!(tc.arguments.get("city").unwrap().as_str(), Some("Melbourne, Australia"));
    // done_reason was "stop" even though a tool call was returned.
    assert_eq!(resp.finish_reason, "stop");

    // Request carried the tools array with the function schema.
    let body = req_json(&mock.requests()[0]);
    let tools = body.get("tools").unwrap().as_arr().unwrap();
    assert_eq!(
        tools[0].get("function").unwrap().get("name").unwrap().as_str(),
        Some("get_weather")
    );
    assert!(tools[0].get("function").unwrap().get("parameters").unwrap().get("properties").is_some());
}

#[test]
fn openai_stream_toolcall_parses_string_arguments() {
    let mock = Mock::start(&route(
        "/v1/chat/completions",
        "openai_stream_toolcall.txt",
        "text/event-stream",
    ));
    let client = mock.client(Protocol::OpenAi);
    let mut req = simple_request("mistral:7b");
    req.tools.push(weather_tool());

    let resp = client.chat_stream(&req, &mut |_| true).expect("stream call");
    assert_eq!(resp.tool_calls.len(), 1);
    let tc = &resp.tool_calls[0];
    assert_eq!(tc.id, "call_7n025qym");
    assert_eq!(tc.name, "get_weather");
    assert_eq!(tc.arguments.get("city").unwrap().as_str(), Some("Melbourne, Australia"));
    assert_eq!(resp.finish_reason, "tool_calls");
}

#[test]
fn tool_call_round_trip_messages_per_protocol() {
    // Second turn: send the tool result back; assert the wire shape per protocol.
    // The body discriminator picks the chat fixture only when a tool message is present.
    let mock = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"body_contains\":[\"\\\"role\\\":\\\"tool\\\"\"],\"content_type\":\"application/x-ndjson\",\"fixture\":{}}},{}",
        fixture("native_stream_chat.txt"),
        route("/api/chat", "native_stream_toolcall.txt", "application/x-ndjson")
    ));
    let client = mock.client(Protocol::Native);
    let call = ToolCall {
        id: "call_rd1akpg5".into(),
        name: "get_weather".into(),
        arguments: json::parse(r#"{"city":"Melbourne, Australia"}"#).unwrap(),
    };
    let mut req = ChatRequest::new(
        "mistral:7b",
        vec![
            ChatMessage::user("What's the weather in Melbourne?"),
            ChatMessage {
                role: "assistant".into(),
                content: String::new(),
                tool_calls: vec![call.clone()],
                tool_call_id: None,
                tool_name: None,
            },
            ChatMessage::tool_result(&call, r#"{"temp_c":21,"sky":"sunny"}"#),
        ],
    );
    req.tools.push(weather_tool());
    let resp = client.chat_stream(&req, &mut |_| true).expect("stream call");
    assert_eq!(resp.content, " Pong! (This is a reference");

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let body = req_json(&reqs[0]);
    let msgs = body.get("messages").unwrap().as_arr().unwrap();
    assert_eq!(msgs.len(), 3);
    // assistant tool call on native: arguments is an object under function
    let asst_call = &msgs[1].get("tool_calls").unwrap().as_arr().unwrap()[0];
    let func = asst_call.get("function").unwrap();
    assert_eq!(func.get("name").unwrap().as_str(), Some("get_weather"));
    assert_eq!(func.get("arguments").unwrap().get("city").unwrap().as_str(), Some("Melbourne, Australia"));
    assert_eq!(func.get("index").unwrap().as_i64(), Some(0));
    // tool result on native: tool_name, not tool_call_id
    let tool_msg = &msgs[2];
    assert_eq!(tool_msg.get("role").unwrap().as_str(), Some("tool"));
    assert_eq!(tool_msg.get("tool_name").unwrap().as_str(), Some("get_weather"));
    assert!(tool_msg.get("tool_call_id").is_none());

    // OpenAI surface: JSON-string arguments and tool_call_id.
    let mock_o = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/v1/chat/completions\",\"body_contains\":[\"\\\"role\\\":\\\"tool\\\"\"],\"content_type\":\"text/event-stream\",\"fixture\":{}}},{}",
        fixture("openai_stream_chat.txt"),
        route("/v1/chat/completions", "openai_stream_toolcall.txt", "text/event-stream")
    ));
    let client_o = mock_o.client(Protocol::OpenAi);
    let resp = client_o.chat_stream(&req, &mut |_| true).expect("stream call");
    assert_eq!(resp.content, " Pong! (This is a reference");
    let reqs = mock_o.requests();
    let body = req_json(&reqs[0]);
    let msgs = body.get("messages").unwrap().as_arr().unwrap();
    let asst_call = &msgs[1].get("tool_calls").unwrap().as_arr().unwrap()[0];
    assert_eq!(asst_call.get("type").unwrap().as_str(), Some("function"));
    let args = asst_call.get("function").unwrap().get("arguments").unwrap().as_str().unwrap();
    assert_eq!(
        json::parse(args).unwrap().get("city").unwrap().as_str(),
        Some("Melbourne, Australia")
    );
    let tool_msg = &msgs[2];
    assert_eq!(tool_msg.get("tool_call_id").unwrap().as_str(), Some("call_rd1akpg5"));
    assert!(tool_msg.get("tool_name").is_none());
}

// ---------------------------------------------------------------------------
// Non-streaming calls
// ---------------------------------------------------------------------------

#[test]
fn nostream_calls_both_protocols() {
    let mock = Mock::start(&format!(
        "{},{}",
        route("/api/chat", "native_nostream_reply.json", "application/json"),
        route("/v1/chat/completions", "openai_nostream_reply.json", "application/json")
    ));
    let native = mock.client(Protocol::Native);
    let resp = native.chat(&simple_request("mistral:7b")).expect("native chat");
    assert_eq!(resp.content, " Pong! (This is a reference");
    assert_eq!(resp.finish_reason, "length");
    assert!(resp.was_truncated());
    assert_eq!(resp.usage.total_tokens, 21);
    assert_eq!(resp.timings.eval_count, 8);
    let body = req_json(&mock.requests()[0]);
    assert_eq!(body.get("stream").unwrap().as_bool(), Some(false));

    let openai = mock.client(Protocol::OpenAi);
    let resp = openai.chat(&simple_request("mistral:7b")).expect("openai chat");
    assert_eq!(resp.content, " Pong! (This is a reference");
    assert_eq!(resp.finish_reason, "length");
    assert_eq!(resp.usage.total_tokens, 21);
    let body = req_json(&mock.requests()[1]);
    assert_eq!(body.get("stream").unwrap().as_bool(), Some(false));
}

#[test]
fn nostream_toolcalls_and_thinking() {
    let once = |path: &str, fx: &str| {
        format!(
            "{{\"method\":\"POST\",\"path\":{},\"content_type\":\"application/json\",\"fixture\":{},\"times\":1}}",
            json_str(path),
            fixture(fx)
        )
    };
    let mock = Mock::start(&format!(
        "{},{},{},{}",
        once("/api/chat", "native_nostream_toolcall.json"),
        once("/api/chat", "native_nostream_think.json"),
        once("/v1/chat/completions", "openai_nostream_toolcall.json"),
        once("/v1/chat/completions", "openai_nostream_think.json")
    ));
    let native = mock.client(Protocol::Native);
    // The first native request hits the toolcall fixture, second the think one.
    let mut req = simple_request("mistral:7b");
    req.tools.push(weather_tool());
    let r = native.chat(&req).expect("native toolcall");
    assert_eq!(r.tool_calls.len(), 1);
    assert_eq!(r.tool_calls[0].name, "get_weather");
    assert_eq!(r.tool_calls[0].arguments.get("city").unwrap().as_str(), Some("Melbourne, Australia"));

    let r = native.chat(&simple_request("qwen3:30b")).expect("native think");
    assert_eq!(r.content, "391");
    assert!(r.thought);
    assert_eq!(r.thought_chars, "Okay, let me think. 17 * 23 = 17 * 20 + 17 * 3 = 340 + 51 = 391.".chars().count());
    assert!(!format!("{r:?}").contains("17 * 23"), "thinking leaked into Debug");

    let openai = mock.client(Protocol::OpenAi);
    let mut req = simple_request("mistral:7b");
    req.tools.push(weather_tool());
    let r = openai.chat(&req).expect("openai toolcall");
    assert_eq!(r.tool_calls.len(), 1);
    assert_eq!(r.finish_reason, "tool_calls");
    assert_eq!(r.tool_calls[0].arguments.get("city").unwrap().as_str(), Some("Melbourne, Australia"));
    let r = openai.chat(&simple_request("qwen3:30b")).expect("openai think");
    assert_eq!(r.content, "391");
    assert!(r.thought);
    assert!(!format!("{r:?}").contains("17 * 23"), "reasoning leaked into Debug");
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

#[test]
fn error_404_model_not_found_is_fatal_non_streaming_and_streaming() {
    let mock = Mock::start(&format!(
        "{},{}",
        r#"{"method":"POST","path":"/api/chat","status":404,"fixture":"err_native_not_found.json"}"#,
        r#"{"method":"POST","path":"/v1/chat/completions","status":404,"fixture":"err_openai_not_found.json"}"#
    ));
    let native = mock.client(Protocol::Native);
    let e = native.chat(&simple_request("nope")).unwrap_err();
    assert!(matches!(&e, ChatError::ModelNotFound(m) if m.contains("definitely-not-a-model")), "{e:?}");
    assert!(!e.is_retryable());
    // Streaming path classifies the error body by HTTP status too.
    let e = native.chat_stream(&simple_request("nope"), &mut |_| true).unwrap_err();
    assert!(matches!(&e, ChatError::ModelNotFound(m) if m.contains("not found")), "{e:?}");

    let openai = mock.client(Protocol::OpenAi);
    let e = openai.chat(&simple_request("nope")).unwrap_err();
    assert!(matches!(&e, ChatError::ModelNotFound(m) if m.contains("definitely-not-a-model")), "{e:?}");
    let e = openai.chat_stream(&simple_request("nope"), &mut |_| true).unwrap_err();
    assert!(matches!(e, ChatError::ModelNotFound(_)), "{e:?}");
    // Four requests were made (no hidden retries).
    assert_eq!(mock.requests().len(), 4);
}

#[test]
fn error_400_tools_unsupported_is_fatal() {
    let mock = Mock::start(&format!(
        "{},{}",
        r#"{"method":"POST","path":"/api/chat","status":400,"fixture":"err_native_tools_unsupported.json"}"#,
        r#"{"method":"POST","path":"/v1/chat/completions","status":400,"fixture":"err_openai_tools_unsupported.json"}"#
    ));
    let native = mock.client(Protocol::Native);
    let mut req = simple_request("neuraldaredevil-8b-abliterated:latest");
    req.tools.push(weather_tool());
    let e = native.chat(&req).unwrap_err();
    assert!(matches!(&e, ChatError::ToolsUnsupported(m) if m.contains("does not support tools")), "{e:?}");
    assert!(!e.is_retryable());
    assert!(e.to_string().contains("tools-capable"));

    let openai = mock.client(Protocol::OpenAi);
    let e = openai.chat(&req).unwrap_err();
    assert!(matches!(&e, ChatError::ToolsUnsupported(m) if m.contains("does not support tools")), "{e:?}");
    // Streaming path as well.
    let e = openai.chat_stream(&req, &mut |_| true).unwrap_err();
    assert!(matches!(e, ChatError::ToolsUnsupported(_)), "{e:?}");
}

#[test]
fn error_500_is_retryable_and_retry_succeeds_when_server_recovers() {
    // First request → 500, second → the recorded chat stream.
    let mock = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"status\":500,\"body\":\"{{\\\"error\\\":\\\"temporary overload\\\"}}\",\"times\":1}},{}",
        route("/api/chat", "native_nostream_reply.json", "application/json")
    ));
    let client = mock.client(Protocol::Native);
    let policy = RetryPolicy { max_retries: 2, base_delay_ms: 0, max_delay_ms: 0 };
    let mut notices: Vec<(u32, u64, String)> = Vec::new();
    let resp = ModelClient::with_retry(
        &policy,
        || client.chat(&simple_request("mistral:7b")),
        || false,
        |attempt, delay, e| notices.push((attempt, delay, e.to_string())),
    )
    .expect("retry should succeed");
    assert_eq!(resp.content, " Pong! (This is a reference");
    assert!(resp.was_truncated());
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 1);
    assert!(notices[0].2.contains("temporary overload") || notices[0].2.contains("500"));
    assert_eq!(mock.requests().len(), 2);

    // Without retries the same setup fails with a retryable Server error.
    let mock2 = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"status\":503,\"body\":\"{{\\\"error\\\":\\\"busy\\\"}}\"}}"
    ));
    let client2 = mock2.client(Protocol::Native);
    let e = client2.chat(&simple_request("mistral:7b")).unwrap_err();
    assert!(matches!(e, ChatError::Server { status: 503, .. }), "{e:?}");
    assert!(e.is_retryable());
}

#[test]
fn error_retry_does_not_retry_fatal_errors() {
    let mock = Mock::start(
        r#"{"method":"POST","path":"/api/chat","status":404,"fixture":"err_native_not_found.json"}"#,
    );
    let client = mock.client(Protocol::Native);
    let policy = RetryPolicy { max_retries: 3, base_delay_ms: 0, max_delay_ms: 0 };
    let mut attempts = 0;
    let r = ModelClient::with_retry(
        &policy,
        || {
            attempts += 1;
            client.chat(&simple_request("missing"))
        },
        || false,
        |_, _, _| {},
    );
    assert!(matches!(r, Err(ChatError::ModelNotFound(_))));
    assert_eq!(attempts, 1);
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn connection_refused_is_network_error() {
    // Nothing listens on port 1 → curl exit 7 → Network (retryable).
    let client = ModelClient::new(ClientConfig {
        base_url: "http://127.0.0.1:1".into(),
        protocol: Protocol::Native,
        api_key: None,
        timeout_secs: 3,
    });
    let e = client.chat(&simple_request("m")).unwrap_err();
    assert!(matches!(e, ChatError::Network(_)), "{e:?}");
    assert!(e.is_retryable());
    let e = client.chat_stream(&simple_request("m"), &mut |_| true).unwrap_err();
    assert!(matches!(e, ChatError::Network(_)), "{e:?}");
}

// ---------------------------------------------------------------------------
// Timeout and cancellation
// ---------------------------------------------------------------------------

#[test]
fn request_timeout_is_reported_as_timeout() {
    // A route that streams one line every 400 ms, endlessly; the client
    // times out after 1 s total.
    let mock = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"content_type\":\"application/x-ndjson\",\"fixture\":{},\"endless\":true,\"chunk_delay_ms\":400}}",
        fixture("native_stream_think.txt")
    ));
    let client = mock.client_with(Protocol::Native, None, 1);
    let started = Instant::now();
    let e = client.chat(&simple_request("qwen3:30b")).unwrap_err();
    assert!(matches!(e, ChatError::Timeout(_)), "{e:?}");
    assert!(e.is_retryable());
    assert!(started.elapsed() < Duration::from_secs(5), "timeout took too long");
}

#[test]
fn cancel_stops_stream_and_kills_curl() {
    // Endless stream with a delay per line; cancel from the callback after
    // the first content-bearing line.
    let mock = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"content_type\":\"application/x-ndjson\",\"fixture\":{},\"endless\":true,\"chunk_delay_ms\":50}}",
        fixture("native_stream_chat.txt")
    ));
    let client = mock.client(Protocol::Native);
    let started = Instant::now();
    let mut lines = 0usize;
    let e = client
        .chat_stream(&simple_request("mistral:7b"), &mut |_| {
            lines += 1;
            lines <= 2 // cancel on the third event
        })
        .unwrap_err();
    assert!(matches!(e, ChatError::Cancelled), "{e:?}");
    assert!(lines >= 2);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancellation did not stop the stream promptly"
    );
    // Cancellation is not retryable.
    assert!(!e.is_retryable());
    // The request did reach the server.
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn cancel_works_for_openai_stream_too() {
    let mock = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/v1/chat/completions\",\"content_type\":\"text/event-stream\",\"fixture\":{},\"endless\":true,\"chunk_delay_ms\":50}}",
        fixture("openai_stream_chat.txt")
    ));
    let client = mock.client(Protocol::OpenAi);
    let started = Instant::now();
    let mut events = 0usize;
    let e = client
        .chat_stream(&simple_request("mistral:7b"), &mut |_| {
            events += 1;
            events <= 2
        })
        .unwrap_err();
    assert!(matches!(e, ChatError::Cancelled), "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn dropped_stream_mid_response_is_network_error() {
    let mock = Mock::start(&format!(
        "{{\"method\":\"POST\",\"path\":\"/api/chat\",\"content_type\":\"application/x-ndjson\",\"fixture\":{},\"fail_after_lines\":3}}",
        fixture("native_stream_think.txt")
    ));
    let client = mock.client(Protocol::Native);
    let e = client.chat_stream(&simple_request("qwen3:30b"), &mut |_| true).unwrap_err();
    // curl exit 18 (partial transfer) → Network, which is retryable.
    assert!(matches!(e, ChatError::Network(_)), "{e:?}");
    assert!(e.is_retryable());
}

// ---------------------------------------------------------------------------
// Discovery endpoints
// ---------------------------------------------------------------------------

#[test]
fn discovery_lists_models_and_shows_capabilities() {
    let mock = Mock::start(&format!(
        "{},{},{},{}",
        r#"{"method":"GET","path":"/api/tags","fixture":"api_tags.json"}"#,
        r#"{"method":"GET","path":"/v1/models","fixture":"v1_models.json"}"#,
        r#"{"method":"POST","path":"/api/show","body_contains":["completion-only-model:1b"],"fixture":"show_completion_only.json"}"#,
        r#"{"method":"POST","path":"/api/show","fixture":"show_mistral.json"}"#
    ));
    let native = mock.client(Protocol::Native);
    let models = native.list_models().expect("api/tags");
    assert_eq!(models.len(), 13);
    assert!(models.iter().any(|m| m.id == "qwen3-coder:30b"));
    assert!(models.iter().any(|m| m.id == "mistral:7b"));

    let openai = mock.client(Protocol::OpenAi);
    let models = openai.list_models().expect("v1/models");
    assert_eq!(models.len(), 13);
    assert!(models.iter().any(|m| m.id == "qwen3:30b"));

    // /api/show capabilities: tools-capable vs completion-only.
    let mi = native.show_model("mistral:7b").expect("show").unwrap();
    assert!(mi.supports_tools());
    assert!(mi.capabilities.contains(&"completion".to_string()));
    let mi = native.show_model("completion-only-model:1b").expect("show").unwrap();
    assert!(!mi.supports_tools());
    // Not available on the OpenAI surface.
    assert!(openai.show_model("mistral:7b").unwrap().is_none());
}

#[test]
fn discovery_http_errors_are_classified() {
    let mock = Mock::start(&format!(
        "{},{}",
        r#"{"method":"GET","path":"/api/tags","status":401,"body":"{\"error\":\"unauthorized\"}"}"#,
        r#"{"method":"GET","path":"/v1/models","status":401,"body":"{\"error\":{\"message\":\"bad key\",\"type\":\"authentication_error\"}}"}"#
    ));
    let e = mock.client(Protocol::Native).list_models().unwrap_err();
    assert!(matches!(e, ChatError::Auth(_)), "{e:?}");
    let e = mock.client(Protocol::OpenAi).list_models().unwrap_err();
    assert!(matches!(&e, ChatError::Auth(m) if m == "bad key"), "{e:?}");
}

// ---------------------------------------------------------------------------
// Auth + secret hygiene
// ---------------------------------------------------------------------------

#[test]
fn api_key_header_is_sent_on_native_and_absent_from_url_and_args() {
    let mock = Mock::start(&route("/api/chat", "native_stream_chat.txt", "application/x-ndjson"));
    let key = "sk-super-secret-value-42";
    let client = mock.client_with(Protocol::Native, Some(key), 10);
    client.chat_stream(&simple_request("mistral:7b"), &mut |_| true).expect("call");
    let reqs = mock.requests();
    let entry = &reqs[0];
    assert_eq!(
        entry.get("headers").unwrap().get("authorization").unwrap().as_str(),
        Some(format!("Bearer {key}").as_str())
    );
    // Key never in the path/query string.
    let path = entry.get("path").unwrap().as_str().unwrap();
    assert!(!path.contains(key));
    // Key also never serialized into the request body.
    let body = entry.get("body").unwrap().as_str().unwrap();
    assert!(!body.contains(key));
}

#[test]
fn empty_api_key_sends_no_authorization_header() {
    let mock = Mock::start(&route("/api/chat", "native_stream_chat.txt", "application/x-ndjson"));
    let client = mock.client_with(Protocol::Native, Some("   "), 10);
    client.chat_stream(&simple_request("mistral:7b"), &mut |_| true).expect("call");
    let reqs = mock.requests();
    assert!(reqs[0].get("headers").unwrap().get("authorization").is_none());
}
