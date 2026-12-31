// Model answer confidence: measured, unknown, assumed, label rule, skills,
// recordings and registry refusal repeat (#814 slice 2).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use forge::config::ForgeConfig;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::fixtures::{wrap_providers, FixtureMode};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    AnswerConfidence, BoxedProvider, CompletionRequest, CompletionResponse, ConfidenceOrigin,
    LLMProvider, ProviderCapabilities, ProviderError, ToolDefinition,
};
use forge::parser;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::skill_executor::SkillExecutor;
use forge::runtime::skill_loader::SkillLoader;
use forge::runtime::skill_registry::SkillRegistry;
use forge::tracer::Tracer;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Handler = Arc<dyn Fn(Value) -> (u16, String, String) + Send + Sync>;

struct TestServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl TestServer {
    fn bodies(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    handler: Handler,
    requests: Arc<Mutex<Vec<Value>>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.split_once(':').and_then(|(key, value)| {
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
        })
        .unwrap_or(0);
    while buf.len() < header_end + 4 + content_length {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = &buf[header_end + 4..(header_end + 4 + content_length).min(buf.len())];
    let value = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    requests.lock().unwrap().push(value.clone());
    let (status, content_type, body) = handler(value);
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn start_server(
    handler: impl Fn(Value) -> (u16, String, String) + Send + Sync + 'static,
) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let handler: Handler = Arc::new(handler);
    let reqs = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let reqs = Arc::clone(&reqs);
            tokio::spawn(async move {
                handle_connection(stream, handler, reqs).await;
            });
        }
    });
    TestServer {
        base_url: format!("http://{addr}/v1"),
        requests,
    }
}

fn ok_body(content: &str, logprobs: Option<Value>) -> String {
    let mut choice = json!({
        "message": {"role": "assistant", "content": content},
        "finish_reason": "stop"
    });
    if let Some(logprobs) = logprobs {
        choice["logprobs"] = logprobs;
    }
    json!({
        "choices": [choice],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        "model": "test-model"
    })
    .to_string()
}

fn ok_with_tool_call() -> String {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call-1",
                    "function": {"name": "bash_exec", "arguments": "{\"command\":\"echo hi\"}"}
                }]
            }
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        "model": "test-model"
    })
    .to_string()
}

fn logprobs_content(tokens: &[(&str, f64)]) -> Value {
    json!({
        "content": tokens
            .iter()
            .map(|(token, logprob)| json!({"token": token, "logprob": logprob}))
            .collect::<Vec<_>>()
    })
}

fn registry_at(base_url: &str, extra: &str) -> ProviderRegistry {
    let toml = format!(
        r#"[llm]
default = "p"

[providers.p]
type = "openai-compat"
model = "test-model"
base_url = "{base_url}"
timeout_secs = 5
{extra}
"#
    );
    let config = ForgeConfig::from_toml_str(&toml).expect("config parses");
    ProviderRegistry::from_config(config).expect("registry builds")
}

async fn complete(
    registry: &ProviderRegistry,
    request: CompletionRequest,
) -> Result<CompletionResponse, ProviderError> {
    registry.resolve_and_complete(request, None).await
}

async fn run_program(
    registry: ProviderRegistry,
    source: &str,
) -> (Vec<String>, Vec<(String, Value)>) {
    let program = parser::parse(source).expect("program parses");
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, Arc::new(registry), Some(tracer.clone()));
    executor.run().await.expect("program runs");
    (executor.outputs(), tracer.captured_log())
}

fn llm_response(log: &[(String, Value)]) -> Value {
    log.iter()
        .find(|(name, _)| name == "llm_response")
        .map(|(_, data)| data.clone())
        .expect("llm_response trace")
}

fn close(actual: Option<f32>, expected: f32) -> bool {
    actual.is_some_and(|value| (value - expected).abs() < 1e-4)
}

#[tokio::test]
async fn openai_measured_single_several_and_escaped_tokens() {
    let cases = [
        ("Paris", vec![("Paris", -0.10536051565782628_f64)], 0.9),
        (
            "hello world",
            vec![("hello", -0.1_f64), (" world", -0.2_f64)],
            (-0.15_f64).exp() as f32,
        ),
        (
            "line1\n\"q\"",
            vec![("line1\n", -0.1_f64), ("\"q\"", -0.2_f64)],
            (-0.15_f64).exp() as f32,
        ),
    ];
    for (content, tokens, expected) in cases {
        let body = ok_body(content, Some(logprobs_content(&tokens)));
        let server =
            start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
        let registry = registry_at(&server.base_url, "");
        let response = complete(&registry, CompletionRequest::simple("q"))
            .await
            .unwrap();
        assert_eq!(response.content, content);
        assert!(
            close(response.confidence.value, expected),
            "{content:?}: {:?} != {expected}",
            response.confidence
        );
        assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);
        assert_eq!(server.bodies()[0]["logprobs"], json!(true));
    }
}

#[tokio::test]
async fn openai_reasoning_tokens_do_not_count_in_same_or_own_array() {
    let same = json!({
        "choices": [{
            "message": {"role": "assistant", "content": "Paris", "reasoning_content": "Let me think."},
            "logprobs": logprobs_content(&[
                ("Let me think. ", -5.0),
                ("Paris", -0.10536051565782628)
            ])
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        "model": "test-model"
    })
    .to_string();
    let server = start_server(move |_| (200, "application/json".to_string(), same.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, 0.9),
        "{:?}",
        response.confidence
    );
    assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);

    let own = json!({
        "choices": [{
            "message": {"role": "assistant", "content": "Paris"},
            "logprobs": {
                "reasoning_content": [{"token": "think", "logprob": -5.0}],
                "content": [{"token": "Paris", "logprob": -0.2}]
            }
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        "model": "test-model"
    })
    .to_string();
    let server = start_server(move |_| (200, "application/json".to_string(), own.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.2_f64).exp() as f32),
        "{:?}",
        response.confidence
    );

    let ambiguous = ok_body("Paris", Some(logprobs_content(&[("thinkParis", -0.1)])));
    let server =
        start_server(move |_| (200, "application/json".to_string(), ambiguous.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence.value, None);
    assert_eq!(response.confidence.origin.name(), "unknown");

    let special = ok_body(
        "Paris",
        Some(logprobs_content(&[
            ("Paris", -0.1),
            ("<|endoftext|>", -10.0),
        ])),
    );
    let server =
        start_server(move |_| (200, "application/json".to_string(), special.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.1_f64).exp() as f32),
        "{:?}",
        response.confidence
    );
}

#[tokio::test]
async fn openai_missing_empty_malformed_positive_and_infinite_are_unknown() {
    let bodies = vec![
        ok_body("Paris", None),
        ok_body("Paris", Some(Value::Null)),
        ok_body("Paris", Some(json!({"content": []}))),
        ok_body("Paris", Some(json!("logprobs"))),
        ok_body(
            "Paris",
            Some(json!({"content": [{"token": "Paris", "logprob": "x"}]})),
        ),
        ok_body("Paris", Some(logprobs_content(&[("Paris", 0.5)]))),
    ];
    for body in bodies {
        let server =
            start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
        let registry = registry_at(&server.base_url, "");
        let response = match complete(&registry, CompletionRequest::simple("q")).await {
            Ok(response) => response,
            Err(error) => panic!("malformed probabilities must not error: {error}"),
        };
        assert_eq!(response.content, "Paris");
        assert_eq!(response.confidence.value, None);
        assert_eq!(response.confidence.origin.name(), "unknown");
    }
}

#[tokio::test]
async fn openai_nonfinite_logprob_literal_is_unknown_not_an_error() {
    let body = r#"{"choices":[{"message":{"role":"assistant","content":"Paris"},"logprobs":{"content":[{"token":"Paris","logprob":-1e999}]}}],"usage":{"prompt_tokens":3,"completion_tokens":2},"model":"test-model"}"#.to_string();
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect("out-of-range logprob must not fail the response");
    assert_eq!(response.content, "Paris");
    assert_eq!(response.confidence.value, None);
    assert_eq!(response.confidence.origin.name(), "unknown");
}

#[tokio::test]
async fn openai_tools_request_logprobs_but_tool_call_is_unknown() {
    let tool = ToolDefinition {
        name: "bash_exec".to_string(),
        description: "run".to_string(),
        input_schema: json!({"type": "object"}),
    };
    let body = ok_with_tool_call();
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let request = CompletionRequest::simple("use a tool").with_tools(vec![tool.clone()]);
    let response = complete(&registry, request).await.unwrap();
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(server.bodies()[0]["logprobs"], json!(true));
    assert_eq!(response.confidence.value, None);
    assert_eq!(response.confidence.origin.name(), "unknown");

    // A tool-offered answer without a tool call is measured.
    let body = ok_body("answer", Some(logprobs_content(&[("answer", -0.1)])));
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let request = CompletionRequest::simple("answer").with_tools(vec![tool]);
    let response = complete(&registry, request).await.unwrap();
    assert!(response.tool_calls.is_empty());
    assert_eq!(server.bodies()[0]["logprobs"], json!(true));
    assert!(
        close(response.confidence.value, (-0.1_f64).exp() as f32),
        "{:?}",
        response.confidence
    );
    assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);
}

fn body_with_entries(content: &str, entries: Value) -> String {
    json!({
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "logprobs": {"content": entries}
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        "model": "test-model"
    })
    .to_string()
}

#[tokio::test]
async fn openai_token_bytes_join_split_characters_and_fall_back_to_text() {
    // Emoji split across two tokens: the text is a replacement character,
    // only `bytes` joins back to the answer.
    let body = body_with_entries(
        "😀",
        json!([
            {"token": "�", "logprob": -0.1, "bytes": [240, 159]},
            {"token": "�", "logprob": -0.2, "bytes": [152, 128]}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.15_f64).exp() as f32),
        "{:?}",
        response.confidence
    );
    assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);

    // Romanian word with a diacritic split across byte tokens, after a
    // reasoning prefix: the byte offset must find the answer start.
    let body = body_with_entries(
        "Bună",
        json!([
            {"token": "Let me think. ", "logprob": -5.0},
            {"token": "B", "logprob": -0.1},
            {"token": "u", "logprob": -0.1},
            {"token": "n", "logprob": -0.1},
            {"token": "�", "logprob": -0.2, "bytes": [196]},
            {"token": "�", "logprob": -0.3, "bytes": [131]}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.16_f64).exp() as f32),
        "{:?}",
        response.confidence
    );

    // `bytes` missing, null, or malformed falls back to the token text.
    let byte_cases: Vec<Value> = vec![
        json!([{"token": "Paris", "logprob": -0.1}]),
        json!([{"token": "Paris", "logprob": -0.1, "bytes": null}]),
        json!([{"token": "Paris", "logprob": -0.1, "bytes": [999]}]),
        json!([{"token": "Paris", "logprob": -0.1, "bytes": ["P"]}]),
        json!([{"token": "Paris", "logprob": -0.1, "bytes": "Paris"}]),
        json!([{"token": "Paris", "logprob": -0.1, "bytes": [80.5]}]),
    ];
    for entries in byte_cases {
        let body = body_with_entries("Paris", entries);
        let server =
            start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
        let registry = registry_at(&server.base_url, "");
        let response = complete(&registry, CompletionRequest::simple("q"))
            .await
            .unwrap();
        assert!(
            close(response.confidence.value, (-0.1_f64).exp() as f32),
            "bytes fallback must use the text: {:?}",
            response.confidence
        );
    }
}

#[tokio::test]
async fn openai_fffd_tokens_stand_for_split_non_ascii_characters() {
    // Real example: the emoji is split over replacement-character tokens,
    // and the end token uses the full-width bar U+FF5C.
    let body = body_with_entries(
        "Verde 🌿",
        json!([
            {"token": "Ver", "logprob": -0.1},
            {"token": "de", "logprob": -0.1},
            {"token": " \u{FFFD}", "logprob": -0.2, "bytes": [32, 239, 191, 189]},
            {"token": "\u{FFFD}", "logprob": -0.2, "bytes": [239, 191, 189]},
            {"token": "<｜end▁of▁sentence｜>", "logprob": -10.0}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.15_f64).exp() as f32),
        "end token must be left out: {:?}",
        response.confidence
    );
    assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);

    // Six replacement tokens for three emoji.
    let entries: Vec<Value> = (0..6)
        .map(|_| json!({"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]}))
        .collect();
    let body = body_with_entries("🍕🍣🍎", Value::Array(entries));
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.1_f64).exp() as f32),
        "{:?}",
        response.confidence
    );

    // A different text in between replacement tokens is unknown.
    let body = body_with_entries(
        "Verde 🌿",
        json!([
            {"token": "Ver", "logprob": -0.1},
            {"token": "de", "logprob": -0.1},
            {"token": " \u{FFFD}", "logprob": -0.1, "bytes": [32, 239, 191, 189]},
            {"token": "X", "logprob": -0.1},
            {"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence.value, None);
    assert_eq!(response.confidence.origin.name(), "unknown");

    // Reasoning in front is unknown: all tokens must cover the whole answer.
    let body = body_with_entries(
        "🍕",
        json!([
            {"token": "Let me think. ", "logprob": -5.0},
            {"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]},
            {"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence.value, None);
    assert_eq!(response.confidence.origin.name(), "unknown");

    // A replacement run does not stand for ASCII text.
    let body = body_with_entries(
        "Verde x",
        json!([
            {"token": "Verde ", "logprob": -0.1},
            {"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence.value, None);

    // Bytes that spell another character, and one replacement character for
    // several characters, are unknown.
    for (content, token, bytes) in [
        ("cafè", "caf\u{FFFD}", json!([99, 97, 102, 195, 169])),
        ("aééé", "a\u{FFFD}", json!([97, 239, 191, 189])),
    ] {
        let body = body_with_entries(
            content,
            json!([{"token": token, "logprob": -0.1, "bytes": bytes}]),
        );
        let server =
            start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
        let registry = registry_at(&server.base_url, "");
        let response = complete(&registry, CompletionRequest::simple("q"))
            .await
            .unwrap();
        assert_eq!(response.confidence.value, None, "{content}");
    }

    // Long answers stay linear: thousands of tokens around one split char.
    let content = format!("{}🌿{}", "a".repeat(2000), "b".repeat(2000));
    let mut entries: Vec<Value> = (0..2000)
        .map(|_| json!({"token": "a", "logprob": -0.1}))
        .collect();
    entries.push(json!({"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]}));
    entries.push(json!({"token": "\u{FFFD}", "logprob": -0.1, "bytes": [239, 191, 189]}));
    entries.extend((0..2000).map(|_| json!({"token": "b", "logprob": -0.1})));
    let body = body_with_entries(&content, Value::Array(entries));
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(
        close(response.confidence.value, (-0.1_f64).exp() as f32),
        "{:?}",
        response.confidence
    );
}

#[tokio::test]
async fn openai_tokens_contributing_no_bytes_are_left_out_before_aligning() {
    // Empty-text and `bytes: []` tokens must not count in the mean and must
    // not be the start of the answer.
    for entries in [
        json!([
            {"token": "", "logprob": -5.0},
            {"token": "Paris", "logprob": -0.1}
        ]),
        json!([
            {"token": "x", "logprob": -5.0, "bytes": []},
            {"token": "Paris", "logprob": -0.1}
        ]),
        json!([
            {"token": "Paris", "logprob": -0.1},
            {"token": "", "logprob": -5.0}
        ]),
    ] {
        let body = body_with_entries("Paris", entries);
        let server =
            start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
        let registry = registry_at(&server.base_url, "");
        let response = complete(&registry, CompletionRequest::simple("q"))
            .await
            .unwrap();
        assert!(
            close(response.confidence.value, (-0.1_f64).exp() as f32),
            "{:?}",
            response.confidence
        );
        assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);
    }

    // No token contributing bytes is left: unknown.
    let body = body_with_entries(
        "Paris",
        json!([
            {"token": "", "logprob": -0.1},
            {"token": "x", "logprob": -0.1, "bytes": []}
        ]),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence.value, None);
    assert_eq!(response.confidence.origin.name(), "unknown");
}

#[tokio::test]
async fn error_body_is_whole_and_truncated_to_2000_chars() {
    let body = r#"{"error":{"message":"bad request"},"detail":"whole-body-marker"}"#.to_string();
    let server = start_server(move |_| (400, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("refusal stays an error");
    let message = error.to_string();
    assert!(message.contains("HTTP 400"), "{message}");
    assert!(message.contains("bad request"), "{message}");
    assert!(message.contains("whole-body-marker"), "{message}");
    assert_eq!(server.bodies().len(), 1, "no repeat without `logprobs`");

    // Past 2,000 characters is cut, on a character boundary.
    let body = format!("{}TAILMARKER", "a".repeat(2000));
    let server = start_server(move |_| (400, "text/plain".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("long refusal stays an error");
    assert!(error.to_string().contains("HTTP 400"), "{error}");
    assert!(!error.to_string().contains("TAILMARKER"), "{error}");

    // The `logprobs` search works on what is kept: named early, it repeats.
    let body = format!("logprobs {}", "a".repeat(3000));
    let server = start_server(move |request| {
        if request.get("logprobs").is_some() {
            (400, "text/plain".to_string(), body.clone())
        } else {
            (200, "application/json".to_string(), ok_body("answer", None))
        }
    })
    .await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect("kept `logprobs` repeats once");
    assert_eq!(response.content, "answer");
    assert_eq!(server.bodies().len(), 2);
}

#[tokio::test]
async fn api_key_is_redacted_before_truncation_and_in_escaped_form() {
    // Key straddling the 2,000-character cut: redacting after truncating
    // would leave the first characters of the key visible.
    let key = "SECRET-KEY-0123456789";
    let body = format!("{}{}TAIL", "a".repeat(1990), key);
    let server = start_server(move |_| (400, "text/plain".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, &format!(r#"api_key = "{key}""#));
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("refusal stays an error");
    let message = error.to_string();
    assert!(!message.contains("SECRET"), "{message}");
    assert!(message.contains("[redacted]"), "{message}");

    // Key appearing JSON-escaped in the body, with short and `\u` escapes.
    // The second body is cut off, so it is not JSON.
    for spelled in [r#"sk\/\"x"#, r#"sk\u002F\u0022x"#, r#"\u0073k/\"x"#] {
        for tail in [r#" end"}}"#, " end"] {
            let body = format!(r#"{{"error":{{"message":"bad key {spelled}{tail}"#);
            let server =
                start_server(move |_| (400, "application/json".to_string(), body.clone())).await;
            let registry = registry_at(&server.base_url, r#"api_key = "sk/\"x""#);
            let error = complete(&registry, CompletionRequest::simple("q"))
                .await
                .expect_err("refusal stays an error");
            let message = error.to_string();
            assert!(message.contains("bad key [redacted] end"), "{message}");
        }
    }

    // A key that contains the word is not a refusal of the field.
    let body = r#"{"error":{"message":"invalid key sk-logprobs-1"}}"#.to_string();
    let server = start_server(move |_| (400, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, r#"api_key = "sk-logprobs-1""#);
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("refusal stays an error");
    assert!(matches!(error, ProviderError::Rejected { .. }), "{error:?}");
    assert_eq!(server.bodies().len(), 1);
}

#[tokio::test]
async fn non_json_body_stays_an_error_with_logprobs_hint() {
    for body in ["NaN", "-Infinity"] {
        let body = body.to_string();
        let server = start_server(move |_| (200, "text/plain".to_string(), body.clone())).await;
        let registry = registry_at(&server.base_url, "");
        let error = complete(&registry, CompletionRequest::simple("q"))
            .await
            .expect_err("a body that is not JSON stays an error");
        assert!(error.to_string().contains("logprobs = false"), "{error}");
    }
}

#[tokio::test]
async fn config_logprobs_false_omits_field_and_assumed_fills_only_unknown() {
    let no_probs = ok_body("answer", None);
    let server =
        start_server(move |_| (200, "application/json".to_string(), no_probs.clone())).await;
    let registry = registry_at(
        &server.base_url,
        "logprobs = false\nassumed_confidence = 0.6",
    );
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(server.bodies()[0].get("logprobs").is_none());
    assert_eq!(response.confidence.value, Some(0.6));
    assert_eq!(response.confidence.origin, ConfidenceOrigin::Config);

    let measured = ok_body("Paris", Some(logprobs_content(&[("Paris", -0.1)])));
    let server =
        start_server(move |_| (200, "application/json".to_string(), measured.clone())).await;
    let registry = registry_at(&server.base_url, "assumed_confidence = 0.2");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert!(close(response.confidence.value, (-0.1_f64).exp() as f32));
    assert_eq!(response.confidence.origin, ConfidenceOrigin::Measured);
}

#[test]
fn config_rejects_invalid_assumed_confidence_naming_provider() {
    for value in ["-0.1", "1.1", "nan", "inf"] {
        let toml = format!(
            r#"[llm]
default = "p"

[providers.p]
type = "openai-compat"
model = "m"
base_url = "http://127.0.0.1:9/v1"
assumed_confidence = {value}
"#
        );
        let error = ForgeConfig::from_toml_str(&toml)
            .expect_err("invalid assumed_confidence must be a config error")
            .to_string();
        assert!(error.contains("providers.p"), "{value}: {error}");
        assert!(error.contains("assumed_confidence"), "{value}: {error}");
    }
}

#[tokio::test]
async fn refusal_naming_logprobs_repeats_once_in_json_text_and_html() {
    let formats = [
        (
            "application/json",
            r#"{"error":{"message":"unknown field: logprobs"}}"#,
        ),
        ("text/plain", "invalid request: logprobs is not supported"),
        (
            "text/html",
            "<html><body>unsupported parameter: logprobs</body></html>",
        ),
    ];
    for (content_type, error_body) in formats {
        let error_body = error_body.to_string();
        let content_type = content_type.to_string();
        let response_type = content_type.clone();
        let server = start_server(move |request| {
            if request.get("logprobs").is_some() {
                (400, response_type.clone(), error_body.clone())
            } else {
                (200, "application/json".to_string(), ok_body("answer", None))
            }
        })
        .await;
        let registry = registry_at(&server.base_url, "");
        let response = complete(&registry, CompletionRequest::simple("q"))
            .await
            .expect("answer arrives after one repeat");
        assert_eq!(response.content, "answer");
        let bodies = server.bodies();
        assert_eq!(bodies.len(), 2, "{content_type}");
        assert_eq!(bodies[0]["logprobs"], json!(true));
        assert!(bodies[1].get("logprobs").is_none(), "{content_type}");

        // The field stays out for this provider for the rest of the run.
        complete(&registry, CompletionRequest::simple("q2"))
            .await
            .unwrap();
        let bodies = server.bodies();
        assert_eq!(bodies.len(), 3, "{content_type}");
        assert!(bodies[2].get("logprobs").is_none(), "{content_type}");
    }
}

#[tokio::test]
async fn other_refusal_keeps_error_with_logprobs_false_hint() {
    let body = r#"{"error":{"message":"bad request body"}}"#.to_string();
    let server = start_server(move |_| (400, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("other refusal stays an error");
    let message = error.to_string();
    assert!(message.contains("bad request body"), "{message}");
    assert!(message.contains("logprobs = false"), "{message}");
    assert_eq!(server.bodies().len(), 1, "no repeat for another refusal");
}

#[tokio::test]
async fn logprobs_named_after_2000_chars_still_repeats() {
    // The refusal check looks at the whole body, not the shortened error.
    let body = format!("{} logprobs", "a".repeat(2500));
    let server = start_server(move |request| {
        if request.get("logprobs").is_some() {
            (400, "text/plain".to_string(), body.clone())
        } else {
            (200, "application/json".to_string(), ok_body("answer", None))
        }
    })
    .await;
    let registry = registry_at(&server.base_url, "");
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect("mention past 2,000 characters repeats once");
    assert_eq!(response.content, "answer");
    assert_eq!(server.bodies().len(), 2);
}

#[tokio::test]
async fn refusal_naming_logprobs_repeats_only_for_eligible_4xx() {
    for status in [401u16, 403, 404, 500] {
        let server = start_server(move |_| {
            (
                status,
                "application/json".to_string(),
                r#"{"error":{"message":"unknown field: logprobs"}}"#.to_string(),
            )
        })
        .await;
        let registry = registry_at(&server.base_url, "");
        let error = complete(&registry, CompletionRequest::simple("q"))
            .await
            .expect_err("ineligible status stays an error");
        assert!(
            matches!(error, ProviderError::Rejected { .. }),
            "status {status}: {error:?}"
        );
        assert_eq!(server.bodies().len(), 1, "status {status} must not repeat");
    }

    let server = start_server(move |_| {
        (
            429,
            "application/json".to_string(),
            r#"{"error":{"message":"unknown field: logprobs"}}"#.to_string(),
        )
    })
    .await;
    let registry = registry_at(&server.base_url, "");
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("rate limit stays an error");
    assert!(
        matches!(error, ProviderError::RateLimited { .. }),
        "{error:?}"
    );
    assert_eq!(server.bodies().len(), 1, "429 must not repeat");
}

#[tokio::test]
async fn provider_name_containing_logprobs_does_not_repeat() {
    let server = start_server(move |_| {
        (
            400,
            "application/json".to_string(),
            r#"{"error":{"message":"bad request body"}}"#.to_string(),
        )
    })
    .await;
    let toml = format!(
        r#"[llm]
default = "logprobs-provider"

[providers.logprobs-provider]
type = "openai-compat"
model = "m"
base_url = "{base_url}"
timeout_secs = 5
"#,
        base_url = server.base_url
    );
    let config = ForgeConfig::from_toml_str(&toml).expect("config parses");
    let registry = ProviderRegistry::from_config(config).expect("registry builds");
    let error = complete(&registry, CompletionRequest::simple("q"))
        .await
        .expect_err("refusal stays an error");
    assert!(matches!(error, ProviderError::Rejected { .. }), "{error:?}");
    assert_eq!(
        server.bodies().len(),
        1,
        "word in the provider name is not a refusal of the field"
    );
}

#[tokio::test]
async fn request_without_logprobs_never_repeats_and_gets_no_hint() {
    let server = start_server(move |_| {
        (
            400,
            "application/json".to_string(),
            r#"{"error":{"message":"unknown field: logprobs"}}"#.to_string(),
        )
    })
    .await;
    // Left out by the request (after a tool call) and by the provider's config.
    for (config, asked) in [("", false), ("logprobs = false", true)] {
        let before = server.bodies().len();
        let registry = registry_at(&server.base_url, config);
        let mut request = CompletionRequest::simple("q");
        request.logprobs = asked;
        let error = complete(&registry, request)
            .await
            .expect_err("refusal stays an error");
        assert!(matches!(error, ProviderError::Rejected { .. }), "{error:?}");
        assert!(
            !error.to_string().contains("logprobs = false"),
            "no hint when the request did not carry the field: {error}"
        );
        assert_eq!(server.bodies().len(), before + 1);
    }
}

struct ExhaustingRefusingProvider {
    tracker: CostTracker,
    calls: AtomicUsize,
}

#[async_trait]
impl LLMProvider for ExhaustingRefusingProvider {
    fn name(&self) -> &str {
        "p"
    }
    fn capabilities(&self) -> &ProviderCapabilities {
        static CAPS: std::sync::OnceLock<ProviderCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(ProviderCapabilities::default)
    }
    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if request.logprobs {
            let _ = self.tracker.record_usage(0, 0, 2.0);
            Err(ProviderError::LogprobsRefused {
                provider: "p".to_string(),
                reason: "unknown field logprobs".to_string(),
            })
        } else {
            Ok(CompletionResponse {
                content: "answer".to_string(),
                tool_calls: vec![],
                tokens_in: 1,
                tokens_out: 1,
                latency_ms: 0,
                model_used: "m".to_string(),
                provider_name: "p".to_string(),
                cost_usd: 0.0,
                confidence: AnswerConfidence::unknown("test"),
            })
        }
    }
}

#[tokio::test]
async fn budget_used_up_before_repeat_returns_budget_error_without_repeating() {
    let tracker = CostTracker::new(Some(0.5), 100);
    let provider = Arc::new(ExhaustingRefusingProvider {
        tracker: tracker.clone(),
        calls: AtomicUsize::new(0),
    });
    let mut registry = ProviderRegistry::new("p");
    registry.register("p", provider.clone());
    let error = registry
        .resolve_and_complete_admitted(CompletionRequest::simple("q"), None, Some(&tracker))
        .await
        .expect_err("budget stops the repeat");
    assert!(matches!(error, ProviderError::Budget(_)), "{error:?}");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

// More threads than requests: the server's answer blocks one while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 24)]
async fn twenty_parallel_first_requests_do_not_wait_for_the_first_answer() {
    let arrived = Arc::new(AtomicUsize::new(0));
    let body = ok_body("answer", Some(logprobs_content(&[("answer", -0.1)])));
    let server = {
        let arrived = Arc::clone(&arrived);
        start_server(move |_| {
            // No answer goes out before all requests are here.
            arrived.fetch_add(1, Ordering::SeqCst);
            let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while arrived.load(Ordering::SeqCst) < 20 {
                if std::time::Instant::now() > limit {
                    let error = r#"{"error":{"message":"not all requests came"}}"#;
                    return (500, "application/json".to_string(), error.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            (200, "application/json".to_string(), body.clone())
        })
        .await
    };
    let registry = Arc::new(registry_at(&server.base_url, ""));
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let registry = Arc::clone(&registry);
        tasks.push(tokio::spawn(async move {
            complete(&registry, CompletionRequest::simple("q")).await
        }));
    }
    for task in tasks {
        let response = task.await.unwrap().expect("parallel call succeeds");
        assert_eq!(response.content, "answer");
    }
}

#[tokio::test]
async fn twenty_parallel_first_requests_refusing_server_repeats_at_most_once_each() {
    let server = start_server(|request| {
        if request.get("logprobs").is_some() {
            (
                400,
                "application/json".to_string(),
                r#"{"error":{"message":"no logprobs"}}"#.to_string(),
            )
        } else {
            (200, "application/json".to_string(), ok_body("answer", None))
        }
    })
    .await;
    let registry = Arc::new(registry_at(&server.base_url, ""));
    let mut tasks = Vec::new();
    for i in 0..20 {
        let registry = Arc::clone(&registry);
        tasks.push(tokio::spawn(async move {
            complete(&registry, CompletionRequest::simple(format!("q{i}"))).await
        }));
    }
    for task in tasks {
        let response = task.await.unwrap().expect("parallel call succeeds");
        assert_eq!(response.content, "answer");
    }
    let bodies = server.bodies();
    assert!(
        (20..=40).contains(&bodies.len()),
        "each request arrives once or twice: {}",
        bodies.len()
    );
    let with_logprobs = bodies
        .iter()
        .filter(|body| body.get("logprobs").is_some())
        .count();
    assert!(
        (1..=20).contains(&with_logprobs),
        "at most one logprobs request per caller: {with_logprobs}"
    );
    // A later request sends one, without the field.
    let before = bodies.len();
    complete(&registry, CompletionRequest::simple("later"))
        .await
        .unwrap();
    let bodies = server.bodies();
    assert_eq!(bodies.len(), before + 1);
    assert!(bodies.last().unwrap().get("logprobs").is_none());
}

#[tokio::test]
async fn fallback_chain_still_advances_after_primary_refusal_other_than_logprobs() {
    let primary = start_server(|_| {
        (
            400,
            "application/json".to_string(),
            r#"{"error":{"message":"primary down"}}"#.to_string(),
        )
    })
    .await;
    let fallback_body = ok_body(
        "from fallback",
        Some(logprobs_content(&[("from fallback", -0.1)])),
    );
    let secondary =
        start_server(move |_| (200, "application/json".to_string(), fallback_body.clone())).await;
    let config = format!(
        r#"[llm]
default = "primary"

[providers.primary]
type = "openai-compat"
model = "m"
base_url = "{}"
timeout_secs = 5
fallback = "secondary"

[providers.secondary]
type = "openai-compat"
model = "m"
base_url = "{}"
timeout_secs = 5
"#,
        primary.base_url, secondary.base_url
    );
    let config = ForgeConfig::from_toml_str(&config).unwrap();
    let registry = ProviderRegistry::from_config(config).unwrap();
    let response = complete(&registry, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.provider_name, "secondary");
    assert_eq!(response.content, "from fallback");
    assert!(close(response.confidence.value, (-0.1_f64).exp() as f32));
    assert!(secondary.bodies()[0].get("logprobs").is_some());
}

const BRANCH_PROGRAM: &str = r#"use
  llm.reason

task ask
  gives Text
  do
    answer = reason "q"
    when answer.sure -> give "sure"
    when answer.unsure -> give "unsure"
    when answer.unreliable -> give "unreliable"
    else -> give "else"

fn main
  say ask()
"#;

#[tokio::test]
async fn program_branches_measured_unknown_and_assumed() {
    let body = ok_body(
        "answer",
        Some(logprobs_content(&[("answer", -0.10536051565782628)])),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, log) = run_program(registry, BRANCH_PROGRAM).await;
    assert_eq!(outputs, vec!["sure"]);
    let event = llm_response(&log);
    assert_eq!(event["confidence_origin"], "measured");
    assert!(event.get("origin").is_none(), "no duplicate origin field");
    assert!(event["confidence"].as_f64().is_some());

    let body = ok_body(
        "answer",
        Some(logprobs_content(&[("answer", -0.35667494393873245)])),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, _) = run_program(registry, BRANCH_PROGRAM).await;
    assert_eq!(outputs, vec!["unsure"]);

    let body = ok_body(
        "answer",
        Some(logprobs_content(&[("answer", -1.2039728043259361)])),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, _) = run_program(registry, BRANCH_PROGRAM).await;
    assert_eq!(outputs, vec!["unreliable"]);

    let body = ok_body("answer", None);
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, log) = run_program(registry, BRANCH_PROGRAM).await;
    assert_eq!(outputs, vec!["else"]);
    let event = llm_response(&log);
    assert!(event["confidence"].is_null());
    assert_eq!(event["confidence_origin"], "unknown");
    assert!(event["confidence_reason"].as_str().is_some());

    let body = ok_body("answer", None);
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "assumed_confidence = 0.6");
    let (outputs, log) = run_program(registry, BRANCH_PROGRAM).await;
    assert_eq!(outputs, vec!["unsure"]);
    let event = llm_response(&log);
    assert_eq!(event["confidence_origin"], "config");
    assert!(
        (event["confidence"].as_f64().unwrap() - 0.6).abs() < 1e-6,
        "{event}"
    );
}

#[tokio::test]
async fn classify_off_list_label_is_zero_before_trace_and_old_estimate_is_exempt() {
    let source = r#"use
  llm.classify

task pick
  gives Text
  do
    label = classify "text" into ["buy", "support"]
    when label.sure -> give "sure:{label}"
    when label.unreliable -> give "unreliable:{label}"
    else -> give "else:{label}"

fn main
  say pick()
"#;
    let body = ok_body("maybe", Some(logprobs_content(&[("maybe", -0.1)])));
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, log) = run_program(registry, source).await;
    assert_eq!(outputs, vec!["unreliable:maybe"]);
    let event = llm_response(&log);
    assert_eq!(event["confidence"], json!(0.0));
    assert_eq!(event["confidence_origin"], "label");

    // Unknown and assumed confidences get the label origin too, not the
    // provider's origin, although the 0.0 comes from the rule.
    let body = ok_body("maybe", None);
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, log) = run_program(registry, source).await;
    assert_eq!(outputs, vec!["unreliable:maybe"]);
    assert_eq!(llm_response(&log)["confidence_origin"], "label");

    let body = ok_body("maybe", None);
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "assumed_confidence = 0.6");
    let (outputs, log) = run_program(registry, source).await;
    assert_eq!(outputs, vec!["unreliable:maybe"]);
    assert_eq!(llm_response(&log)["confidence_origin"], "label");

    let body = ok_body(" support ", Some(logprobs_content(&[(" support ", -0.1)])));
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let (outputs, _) = run_program(registry, source).await;
    assert_eq!(outputs, vec!["sure:support"]);

    // Old recordings keep the old estimate and are exempt from the label rule.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.fixtures.json");
    let program_text = source.replace("classify \"text\"", "classify \"old\"");
    let key = {
        let mut map: HashMap<String, BoxedProvider> = HashMap::new();
        map.insert("mock".to_string(), Arc::new(MockProvider::new("mock")));
        let mut recording = map;
        wrap_providers(&mut recording, &FixtureMode::Record(path.clone())).unwrap();
        let req = CompletionRequest::simple(
            "Classify the following into exactly one of these categories: buy, support\n\nInput: old\n\nRespond with just the category name.",
        ).with_temperature(0.0);
        let _ = complete_arc(&recording, req).await;
        let fixture: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        fixture["calls"][0]["key"].as_str().unwrap().to_string()
    };
    let old = json!({
        "version": 1,
        "calls": [{
            "key": key,
            "index": 0,
            "provider": "mock",
            "prompt_preview": "Classify...",
            "response": {
                "content": "mock response",
                "tool_calls": [],
                "model_used": "mock-model",
                "provider_name": "mock"
            }
        }]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&old).unwrap()).unwrap();
    let mut replay_map: HashMap<String, BoxedProvider> = HashMap::new();
    replay_map.insert("mock".to_string(), Arc::new(MockProvider::new("mock")));
    wrap_providers(&mut replay_map, &FixtureMode::Replay(path)).unwrap();
    let registry = {
        let mut registry = ProviderRegistry::new("mock");
        registry.register("mock", replay_map.remove("mock").unwrap());
        registry
    };
    let (outputs, log) = run_program(registry, &program_text).await;
    assert_eq!(outputs, vec!["sure:mock response"]);
    let event = llm_response(&log);
    assert_eq!(event["confidence_origin"], "estimate");
    assert!(
        (event["confidence"].as_f64().unwrap() - 0.85).abs() < 1e-6,
        "{event}"
    );
}

async fn complete_arc(
    providers: &HashMap<String, BoxedProvider>,
    request: CompletionRequest,
) -> Result<CompletionResponse, ProviderError> {
    providers["mock"].complete(request).await
}

fn skill_dir(allowed_tools: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join("model-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let tools: String = allowed_tools
        .iter()
        .map(|tool| format!("  - {tool}\n"))
        .collect();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: model-skill\ndescription: test\ntimeout: 30\ndefault-confidence: 0.9\nallowed-tools:\n{tools}---\n\nDo it.\n"
        ),
    )
    .unwrap();
    dir
}

fn skill_executor(registry: ProviderRegistry, dir: &tempfile::TempDir) -> SkillExecutor {
    let mut skills = SkillRegistry::new();
    for skill in SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]) {
        skills.register(skill);
    }
    let mut executor = SkillExecutor::new(Arc::new(registry), Arc::new(Mutex::new(skills)));
    executor.max_turns = 3;
    executor
}

#[tokio::test]
async fn skill_without_tools_uses_measured_capped_and_with_tools_is_unknown_or_assumed() {
    let no_tools = skill_dir(&["Read"]);
    let body = ok_body(
        "service result",
        Some(logprobs_content(&[("service", -0.05), (" result", -0.05)])),
    );
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let executor = skill_executor(registry, &no_tools);
    let result = executor
        .execute("model-skill", "invoke", &HashMap::new())
        .await
        .unwrap();
    // exp(-0.05) is above the skill's 0.85 cap: only the cap makes this pass.
    assert_eq!(result.confidence, Some(0.85));
    assert_eq!(server.bodies()[0]["logprobs"], json!(true));

    let with_tools = skill_dir(&["Bash"]);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_clone = Arc::clone(&turn);
    let server = start_server(move |_| {
        let index = turn_clone.fetch_add(1, Ordering::SeqCst);
        if index == 0 {
            (200, "application/json".to_string(), ok_with_tool_call())
        } else {
            (200, "application/json".to_string(), ok_body("done", None))
        }
    })
    .await;
    let registry = registry_at(&server.base_url, "");
    let executor = skill_executor(registry, &with_tools);
    let result = executor
        .execute("model-skill", "invoke", &HashMap::new())
        .await
        .unwrap();
    assert_eq!(result.confidence, None);
    // Until the first tool call the field is sent; after it, it is not.
    assert_eq!(server.bodies()[0]["logprobs"], json!(true));
    for body in &server.bodies()[1..] {
        assert!(body.get("logprobs").is_none(), "after a tool call: {body}");
    }

    // An answer with tools offered but no tool call is measured (capped).
    let body = ok_body("done", Some(logprobs_content(&[("done", -0.05)])));
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let registry = registry_at(&server.base_url, "");
    let executor = skill_executor(registry, &with_tools);
    let result = executor
        .execute("model-skill", "invoke", &HashMap::new())
        .await
        .unwrap();
    assert_eq!(server.bodies()[0]["logprobs"], json!(true));
    // exp(-0.05) is above the skill's 0.85 cap, so the result is the cap.
    assert_eq!(result.confidence, Some(0.85), "measured value is capped");

    let turn = Arc::new(AtomicUsize::new(0));
    let turn_clone = Arc::clone(&turn);
    let server = start_server(move |_| {
        let index = turn_clone.fetch_add(1, Ordering::SeqCst);
        if index == 0 {
            (200, "application/json".to_string(), ok_with_tool_call())
        } else {
            (200, "application/json".to_string(), ok_body("done", None))
        }
    })
    .await;
    let registry = registry_at(&server.base_url, "assumed_confidence = 0.6");
    let executor = skill_executor(registry, &with_tools);
    let result = executor
        .execute("model-skill", "invoke", &HashMap::new())
        .await
        .unwrap();
    assert_eq!(result.confidence, Some(0.6));
    assert_eq!(server.bodies()[0]["logprobs"], json!(true));
    assert!(server.bodies()[1].get("logprobs").is_none());
}

#[tokio::test]
async fn recordings_store_value_and_origin_and_replay_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.fixtures.json");
    let mut live: HashMap<String, BoxedProvider> = HashMap::new();
    live.insert(
        "mock".to_string(),
        Arc::new(
            MockProvider::new("mock")
                .with_default("answer")
                .with_confidence(0.7),
        ),
    );
    wrap_providers(&mut live, &FixtureMode::Record(path.clone())).unwrap();
    let response = complete_arc(&live, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence, AnswerConfidence::mock(0.7));
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(fixture["calls"][0]["response"]["confidence"], json!(0.7));
    assert_eq!(fixture["calls"][0]["response"]["origin"], json!("mock"));

    let mut replay: HashMap<String, BoxedProvider> = HashMap::new();
    replay.insert(
        "mock".to_string(),
        Arc::new(MockProvider::new("mock").with_default("unused")),
    );
    wrap_providers(&mut replay, &FixtureMode::Replay(path)).unwrap();
    let replayed = complete_arc(&replay, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(replayed.confidence, response.confidence);

    // Unknown survives recording and replay as unknown.
    let path = dir.path().join("unknown.fixtures.json");
    let mut live: HashMap<String, BoxedProvider> = HashMap::new();
    live.insert(
        "mock".to_string(),
        Arc::new(
            MockProvider::new("mock")
                .with_default("answer")
                .with_confidence(None),
        ),
    );
    wrap_providers(&mut live, &FixtureMode::Record(path.clone())).unwrap();
    let response = complete_arc(&live, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(response.confidence.value, None);
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(fixture["calls"][0]["response"]["confidence"].is_null());
    assert_eq!(fixture["calls"][0]["response"]["origin"], json!("unknown"));
    let mut replay: HashMap<String, BoxedProvider> = HashMap::new();
    replay.insert(
        "mock".to_string(),
        Arc::new(MockProvider::new("mock").with_default("unused")),
    );
    wrap_providers(&mut replay, &FixtureMode::Replay(path)).unwrap();
    let replayed = complete_arc(&replay, CompletionRequest::simple("q"))
        .await
        .unwrap();
    assert_eq!(replayed.confidence, response.confidence);
}

#[tokio::test]
async fn stderr_warns_once_per_provider_and_run_but_not_for_mock() {
    let body = ok_body("answer", None);
    let server = start_server(move |_| (200, "application/json".to_string(), body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("forge.config.toml");
    std::fs::write(
        &config,
        format!(
            "[llm]\ndefault = \"p\"\n\n[providers.p]\ntype = \"openai-compat\"\nmodel = \"m\"\nbase_url = \"{}\"\ntimeout_secs = 5\n",
            server.base_url
        ),
    )
    .unwrap();
    let program = dir.path().join("main.forge");
    std::fs::write(
        &program,
        "use\n  llm.reason\n\nfn main\n  a = reason \"one\"\n  b = reason \"two\"\n  say a\n  say b\n",
    )
    .unwrap();
    let forge = env!("CARGO_BIN_EXE_forge");
    let run = tokio::process::Command::new(forge)
        .args(["run", program.to_str().unwrap()])
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .await
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(
        stderr.matches("returned an unknown confidence").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("provider 'p'"), "{stderr}");
    assert!(stderr.contains("else"), "{stderr}");
    assert!(stderr.contains("assumed_confidence"), "{stderr}");
    assert!(stderr.contains("pool"), "{stderr}");

    let run = tokio::process::Command::new(forge)
        .args(["run", "--json", program.to_str().unwrap()])
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .await
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    // The warning goes to stderr, so stdout stays one JSON document.
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("returned an unknown confidence"),
        "{run:?}"
    );
    serde_json::from_slice::<Value>(&run.stdout).expect("stdout is one JSON document");

    let mock_config = dir.path().join("mock.config.toml");
    std::fs::write(
        &mock_config,
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n",
    )
    .unwrap();
    let mock_program = dir.path().join("mock.forge");
    std::fs::write(
        &mock_program,
        "use\n  llm.reason\n\nfn main\n  a = reason \"one\"\n  say a\n",
    )
    .unwrap();
    let run = tokio::process::Command::new(forge)
        .args(["run", mock_program.to_str().unwrap()])
        .env("FORGE_CONFIG", &mock_config)
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .await
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stderr.contains("returned an unknown confidence"),
        "mock has no unknown warning: {stderr}"
    );
}
