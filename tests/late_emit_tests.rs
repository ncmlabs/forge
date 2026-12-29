// Issue #741: work a returned request or run aborted publishes nothing more.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::http_server::ForgeServer;
use forge::runtime::task_owner::RunOwner;
use forge::tracer::Tracer;
use tokio::sync::mpsc;

const ENDPOINT_FLOW: &str = r#"#! boundary: server

use
  llm.reason

event Item
  n: Number

flow twostage
  gives Text

  stage fail
    result = reason "fail probe"
    give result

  stage held
    result = reason "held probe"
    emit Item(n: 1)
    give result

endpoint probe() -> Text
  result = try twostage() or "fallback"
  give result
"#;

fn response(name: &str, content: &str) -> CompletionResponse {
    CompletionResponse {
        content: content.to_string(),
        tool_calls: vec![],
        tokens_in: 1,
        tokens_out: 1,
        latency_ms: 1,
        model_used: "mock-model".to_string(),
        provider_name: name.to_string(),
        cost_usd: 0.0,
    }
}

struct LateEmitProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<String>,
    releases: std::sync::Mutex<HashMap<String, std::sync::mpsc::Receiver<()>>>,
}

#[async_trait]
impl LLMProvider for LateEmitProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let label = if req.prompt.contains("fail") {
            "fail"
        } else {
            "held"
        };
        let _ = self.started.send(label.to_string());
        let release = self
            .releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label)
            .expect("one release per stage");
        release.recv().expect("the test releases the stage");
        match label {
            "fail" => Err(ProviderError::Rejected {
                provider: self.name.clone(),
                reason: "fail stage failed".to_string(),
            }),
            _ => Ok(response(&self.name, "held answer")),
        }
    }
}

fn late_emit_provider(
    labels: &[&str],
) -> (
    Arc<ProviderRegistry>,
    mpsc::UnboundedReceiver<String>,
    HashMap<String, std::sync::mpsc::Sender<()>>,
) {
    let mut releases = HashMap::new();
    let mut senders = HashMap::new();
    for label in labels {
        let (tx, rx) = std::sync::mpsc::channel();
        senders.insert((*label).to_string(), tx);
        releases.insert((*label).to_string(), rx);
    }
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(LateEmitProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
            started: started_tx,
            releases: std::sync::Mutex::new(releases),
        }),
    );
    (Arc::new(registry), started_rx, senders)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_stage_emit_after_the_endpoint_answered_publishes_nothing() {
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(ENDPOINT_FLOW).expect("parse");
    let (providers, mut started, senders) = late_emit_provider(&["fail", "held"]);
    let bus = EventBus::new_shared(Some(tracer.clone()));
    let (tx, mut rx) = mpsc::channel(8);
    bus.write()
        .await
        .subscribe_into("Item", "outside", None, tx);
    let owner = RunOwner::new();
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_run_owner(owner.clone())
        .with_stdout_echo(false);
    let server = ForgeServer::new(executor, None).with_event_bus(bus.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server.build_router()).await;
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("server did not start");

    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/probe");
    let request = tokio::spawn(async move { client.get(url).send().await.expect("request") });

    let mut seen = HashSet::new();
    while seen.len() < 2 {
        let label = started
            .recv()
            .await
            .expect("both stages must reach the provider");
        seen.insert(label);
    }
    senders["fail"]
        .send(())
        .expect("release the failing stage");

    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("the endpoint must answer")
        .expect("request task");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "fallback");
    assert!(
        rx.try_recv().is_err(),
        "nothing may be published before the held stage is released"
    );

    senders["held"].send(()).expect("release the held stage");
    tokio::time::timeout(Duration::from_secs(2), async {
        while owner.running() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the released stage must end");

    assert!(
        rx.try_recv().is_err(),
        "a stage released after the endpoint answered published an event"
    );
    assert!(
        bus.read().await.overflow_error().is_none(),
        "an event after the endpoint answered recorded an overflow"
    );
    assert!(
        !tracer
            .captured_log()
            .iter()
            .any(|(name, value)| name == "event_emit" && value["event_name"] == "Item"),
        "an event after the endpoint answered was traced as emitted"
    );
    assert!(!owner.is_stopped(), "the server's owner must stay open");
    server_handle.abort();
}
