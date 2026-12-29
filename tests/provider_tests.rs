use forge::config::ForgeConfig;
use forge::llm::cost_tracker::{BudgetError, CostTracker};
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{CapabilityHint, CompletionRequest, CompletionResponse, LLMProvider};

// ── Mock provider tests ─────────────────────────────────────────────────────

fn mock() -> MockProvider {
    MockProvider::new("test")
        .with_response("classify", "support")
        .with_response("summarize", "brief summary of the document")
        .with_default("I don't know")
}

#[tokio::test]
async fn mock_pattern_matching() {
    let m = mock();
    let resp = m
        .complete(CompletionRequest::simple("please classify this text"))
        .await
        .unwrap();
    assert_eq!(resp.content, "support");
    assert_eq!(resp.provider_name, "test");
    assert_eq!(resp.cost_usd, 0.0);
}

#[tokio::test]
async fn mock_default_response() {
    let m = mock();
    let resp = m
        .complete(CompletionRequest::simple("something unrecognised"))
        .await
        .unwrap();
    assert_eq!(resp.content, "I don't know");
}

#[tokio::test]
async fn mock_health_check() {
    let m = mock();
    assert!(m.health_check().await.is_ok());
}

// ── Confidence estimate tests ───────────────────────────────────────────────

#[test]
fn estimate_confidence_no_hedging() {
    let resp = CompletionResponse {
        content: "The answer is 42.".to_string(),
        tool_calls: vec![],
        tokens_in: 10,
        tokens_out: 5,
        latency_ms: 50,
        model_used: "test".to_string(),
        provider_name: "test".to_string(),
        cost_usd: 0.0,
    };
    assert!((resp.estimate_confidence() - 0.85).abs() < 0.01);
}

#[test]
fn estimate_confidence_with_hedging() {
    let resp = CompletionResponse {
        content: "I think it might be 42, but I'm not sure.".to_string(),
        tool_calls: vec![],
        tokens_in: 10,
        tokens_out: 10,
        latency_ms: 50,
        model_used: "test".to_string(),
        provider_name: "test".to_string(),
        cost_usd: 0.0,
    };
    let conf = resp.estimate_confidence();
    assert!(conf < 0.85, "should be lower than baseline: {}", conf);
}

#[test]
fn estimate_confidence_floor() {
    let resp = CompletionResponse {
        content: "I'm not sure, I think it's possibly something, might be unclear, I don't know, it depends, I cannot say".to_string(),
        tool_calls: vec![],
        tokens_in: 10, tokens_out: 20, latency_ms: 50,
        model_used: "test".to_string(), provider_name: "test".to_string(),
        cost_usd: 0.0,
    };
    assert!((resp.estimate_confidence() - 0.3).abs() < 0.01);
}

// ── Registry tests ──────────────────────────────────────────────────────────

#[tokio::test]
async fn registry_from_mock_config() {
    let config = ForgeConfig::default_mock_config();
    let registry = ProviderRegistry::from_config(config).unwrap();
    let resp = registry
        .resolve_and_complete(CompletionRequest::simple("hello"), None)
        .await
        .unwrap();
    assert_eq!(resp.provider_name, "mock");
}

#[tokio::test]
async fn registry_explicit_pin() {
    let config = ForgeConfig::default_mock_config();
    let registry = ProviderRegistry::from_config(config).unwrap();
    let hint = CapabilityHint {
        provider_name: Some("mock".to_string()),
        ..Default::default()
    };
    let resp = registry
        .resolve_and_complete(CompletionRequest::simple("test"), Some(&hint))
        .await
        .unwrap();
    assert_eq!(resp.provider_name, "mock");
}

// ── Cost tracker tests ──────────────────────────────────────────────────────

#[test]
fn budget_exceeded() {
    let tracker = CostTracker::new(Some(0.001), 80);
    let resp = CompletionResponse {
        cost_usd: 0.002,
        content: "hello".to_string(),
        tool_calls: vec![],
        tokens_in: 100,
        tokens_out: 50,
        latency_ms: 1,
        model_used: "mock".to_string(),
        provider_name: "mock".to_string(),
    };
    assert!(matches!(
        tracker.record(&resp),
        Err(BudgetError::Exceeded { .. })
    ));
}

// ── Config tests ────────────────────────────────────────────────────────────

#[test]
fn config_round_trip() {
    let toml_str = r#"
[llm]
default = "mock"

[llm.budget]
max_cost_usd = 1.0
alert_at_pct = 90

[providers.mock]
type = "mock"
model = "mock-model"
"#;
    let config: ForgeConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.llm.default, "mock");
    assert_eq!(config.llm.budget.as_ref().unwrap().max_cost_usd, Some(1.0));
}

// ── Request builder tests ───────────────────────────────────────────────────

#[test]
fn completion_request_builder() {
    let req = CompletionRequest::simple("hello")
        .with_system("you are helpful")
        .with_temperature(0.5)
        .with_max_tokens(2048);
    assert_eq!(req.prompt, "hello");
    assert_eq!(req.system.as_deref(), Some("you are helpful"));
    assert_eq!(req.temperature, 0.5);
    assert_eq!(req.max_tokens, 2048);
}

// ── Provider health-check tests (#617) ──────────────────────────────────────

use forge::config::ProviderConfig;
use forge::llm::providers::openai_compat::OpenAICompatProvider;
use forge::llm::ProviderError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

struct CapturedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn openai_provider(base_url: String, api_key: &str) -> OpenAICompatProvider {
    let config = ProviderConfig {
        type_: "openai-compat".to_string(),
        model: Some("test-model".to_string()),
        base_url: Some(base_url),
        api_key: None,
        // Windows retries a refused loopback connection for about 2 s.
        timeout_secs: Some(10),
        fallback: None,
        capabilities: None,
        headers: None,
    };
    OpenAICompatProvider::new("test-provider", api_key, "test-model", &config).unwrap()
}

async fn spawn_models_listener(
    status: u16,
    body: &'static str,
) -> (String, oneshot::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let mut lines = text.split("\r\n");
        let mut first = lines.next().unwrap_or("").split_whitespace();
        let method = first.next().unwrap_or("").to_string();
        let path = first.next().unwrap_or("").to_string();
        let headers = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            })
            .collect();
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            404 => "Not Found",
            405 => "Method Not Allowed",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        let _ = tx.send(CapturedRequest {
            method,
            path,
            headers,
        });
    });
    (format!("http://{addr}/v1"), rx)
}

fn unused_local_port_url(path: &str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}{path}")
}

#[tokio::test]
async fn openai_compat_health_check_statuses_and_request() {
    let api_key = "secret-key";
    for (status, healthy) in [
        (200, true),
        (404, true),
        (405, true),
        (401, false),
        (500, false),
    ] {
        let body = if status == 401 {
            r#"{"error":{"message":"invalid key secret-key"}}"#
        } else {
            r#"{"error":{"message":"request failed"}}"#
        };
        let (base_url, rx) = spawn_models_listener(status, body).await;
        let provider = openai_provider(base_url, api_key);

        let result = provider.health_check().await;
        assert_eq!(result.is_ok(), healthy, "status {status}: {result:?}");
        if let Err(err) = result {
            assert!(
                !err.to_string().contains(api_key),
                "key leaked in error: {err}"
            );
        }

        let request = rx.await.expect("listener accepted no request");
        assert_eq!(request.method, "GET", "health check must not POST");
        assert_eq!(request.path, "/v1/models");
        assert_eq!(request.header("authorization"), Some("Bearer secret-key"));
    }
}

#[tokio::test]
async fn openai_compat_health_check_connection_refused_is_error() {
    let api_key = "secret-key";
    let base_url = unused_local_port_url("/v1");
    let provider = openai_provider(base_url, api_key);

    let err = provider
        .health_check()
        .await
        .expect_err("connection refused must fail the health check");
    assert!(
        matches!(err, ProviderError::Unavailable { .. }),
        "unexpected error: {err:?}"
    );
    assert!(
        !err.to_string().contains(api_key),
        "key leaked in error: {err}"
    );
}
