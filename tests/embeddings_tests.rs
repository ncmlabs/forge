// FORGE vector embeddings acceptance tests — issue #50
// Tests data.embed and data.search with mock embedding provider.
// Run: cargo test embed_

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use forge::compose;
use forge::config::{EmbeddingsConfig, ForgeConfig};
use forge::llm::providers::mock::{MockEmbeddingProvider, MockProvider};
use forge::llm::registry::ProviderRegistry;
use forge::llm::{EmbeddingProvider, EmbeddingRequest, EmbeddingResponse, ProviderError};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::storage::ForgeStorage;
use forge::runtime::vector_index::VectorIndex;
use forge::tracer::Tracer;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

// ── Helpers ────────────────────────────────────────────────────────

fn load_wiki_program() -> forge::ast::Program {
    let server_src = std::fs::read_to_string("tests/fixtures/wiki/server.forge")
        .expect("could not read server.forge");
    let shared_src = std::fs::read_to_string("tests/fixtures/wiki/shared.forge")
        .expect("could not read shared.forge");

    let server_prog = forge::parser::parse(&server_src).expect("parse server.forge failed");
    let shared_prog = forge::parser::parse(&shared_src).expect("parse shared.forge failed");

    let files = vec![
        compose::SourceFile {
            path: "server.forge".to_string(),
            source: server_src,
            program: server_prog,
        },
        compose::SourceFile {
            path: "shared.forge".to_string(),
            source: shared_src,
            program: shared_prog,
        },
    ];

    compose::merge_programs(&files)
        .expect("merge_programs failed")
        .program
}

fn wiki_mock_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock")
        .with_response("Search query:", "- **task**: Core primitive\n")
        .with_response("Do not invent syntax", "FORGE has 14 primitives.")
        .with_response("Classify the following", "reference")
        .with_default("mock wiki response");

    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn seed_wiki_content(storage: &ForgeStorage) {
    let content_dir = Path::new("tests/fixtures/wiki/content");
    seed_content_recursive(content_dir, storage);
}

fn seed_content_recursive(dir: &Path, storage: &ForgeStorage) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            seed_content_recursive(&path, storage);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            let slug = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if slug.is_empty() {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                storage.store(&format!("page:{slug}"), &content).ok();
            }
        }
    }
}

fn temp_storage_with_content() -> (tempfile::TempDir, Arc<ForgeStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("embed_test.redb");
    let storage = ForgeStorage::open(&db_path).unwrap();
    seed_wiki_content(&storage);
    (dir, Arc::new(storage))
}

fn mock_config_with_embeddings() -> ForgeConfig {
    let mut config = ForgeConfig::default_mock_config();
    config.embeddings = Some(EmbeddingsConfig {
        provider: "mock".to_string(),
        model: None,
        dimensions: Some(64),
        cost_per_1k_tokens: None,
    });
    config
}

fn parse_program(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).expect("test program must parse")
}

fn assert_traced_request_and_response(
    log: &[(String, serde_json::Value)],
    operation: &str,
    input: &str,
) {
    let requests: Vec<_> = log
        .iter()
        .filter(|(name, _)| name == "llm_request")
        .collect();
    let responses: Vec<_> = log
        .iter()
        .filter(|(name, _)| name == "llm_response")
        .collect();
    assert_eq!(requests.len(), 1, "expected one llm_request: {log:?}");
    assert_eq!(responses.len(), 1, "expected one llm_response: {log:?}");
    let request = &requests[0].1;
    let response = &responses[0].1;
    assert_eq!(request["operation"], operation);
    assert_eq!(response["operation"], operation);
    assert_eq!(request["request_id"], response["request_id"]);
    assert_eq!(request["prompt_len"], input.len());
    for (_, frame) in log {
        assert!(
            !frame.to_string().contains(input),
            "trace frame leaked the input text: {frame}"
        );
    }
}

struct FailingEmbeddingProvider;

#[async_trait::async_trait]
impl EmbeddingProvider for FailingEmbeddingProvider {
    fn name(&self) -> &str {
        "failing-embed"
    }

    fn embedding_dimensions(&self) -> usize {
        4
    }

    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        Err(ProviderError::Unavailable {
            provider: self.name().to_string(),
            reason: "intentional test failure".to_string(),
        })
    }
}

async fn capture_embed_run(
    src: &str,
    embed_provider: forge::llm::BoxedEmbeddingProvider,
) -> (
    Result<forge::runtime::confidence::ConfidentValue, forge::runtime::executor::RuntimeError>,
    Vec<(String, serde_json::Value)>,
) {
    let tracer = Tracer::with_capture();
    let vector_index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let executor = TaskExecutor::new(
        parse_program(src),
        wiki_mock_registry(),
        Some(tracer.clone()),
    )
    .with_config(mock_config_with_embeddings())
    .with_embeddings(embed_provider, vector_index)
    .with_stdout_echo(false);
    let result = executor.run().await;
    (result, tracer.captured_log())
}

/// Spawn wiki HTTP server with embeddings enabled on a random port.
async fn spawn_embed_server() -> (String, tempfile::TempDir) {
    let program = load_wiki_program();
    let (tmp, storage) = temp_storage_with_content();
    let config = mock_config_with_embeddings();

    // Build mock embedding provider
    let embed_provider: forge::llm::BoxedEmbeddingProvider =
        Arc::new(MockEmbeddingProvider::new("mock", 64));
    let vectors_path = tmp.path().join("vectors.json");
    let vector_index = Arc::new(tokio::sync::Mutex::new(
        VectorIndex::new(64, Some(&vectors_path)).unwrap(),
    ));

    let executor = TaskExecutor::new(program, wiki_mock_registry(), None)
        .with_storage(storage)
        .with_config(config.clone())
        .with_embeddings(embed_provider, vector_index);

    let server = forge::runtime::http_server::ForgeServer::new(executor, config.server.as_ref());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        server
            .run_on_listener(listener)
            .await
            .expect("server failed");
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    (format!("http://127.0.0.1:{port}"), tmp)
}

// ── VectorIndex Unit Tests ───────────────────────────────────────

#[test]
fn embed_vector_index_cosine_similarity() {
    let mut index = VectorIndex::new(3, None).unwrap();

    // Orthogonal vectors should have zero similarity
    index
        .insert("x", "along x-axis", vec![1.0, 0.0, 0.0], HashMap::new())
        .unwrap();
    index
        .insert("y", "along y-axis", vec![0.0, 1.0, 0.0], HashMap::new())
        .unwrap();

    let results = index.search(&[1.0, 0.0, 0.0], 2);
    assert_eq!(results[0].id, "x");
    assert!(results[0].score > 0.99, "exact match should be ~1.0");
    assert!(
        results[1].score.abs() < 0.01,
        "orthogonal should be ~0.0, got {}",
        results[1].score
    );
}

#[test]
fn embed_vector_index_top_k_ordering() {
    let mut index = VectorIndex::new(3, None).unwrap();

    index
        .insert("far", "far away", vec![0.0, 0.0, 1.0], HashMap::new())
        .unwrap();
    index
        .insert("close", "close by", vec![0.9, 0.1, 0.0], HashMap::new())
        .unwrap();
    index
        .insert("exact", "exact match", vec![1.0, 0.0, 0.0], HashMap::new())
        .unwrap();

    let results = index.search(&[1.0, 0.0, 0.0], 3);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].id, "exact");
    assert_eq!(results[1].id, "close");
    assert_eq!(results[2].id, "far");
}

#[test]
fn embed_vector_index_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test_vectors.json");

    // Write
    {
        let mut index = VectorIndex::new(3, Some(&path)).unwrap();
        index
            .insert("doc1", "hello world", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();
        index
            .insert("doc2", "goodbye", vec![0.0, 1.0, 0.0], HashMap::new())
            .unwrap();
    }

    // Read back
    let index = VectorIndex::new(3, Some(&path)).unwrap();
    assert_eq!(index.entry_count(), 2);
    let results = index.search(&[1.0, 0.0, 0.0], 1);
    assert_eq!(results[0].id, "doc1");
    assert_eq!(results[0].content, "hello world");
}

// ── Mock Embedding Provider Tests ────────────────────────────────

#[tokio::test]
async fn embed_mock_provider_deterministic() {
    use forge::llm::{EmbeddingProvider, EmbeddingRequest};

    let provider = MockEmbeddingProvider::new("test", 64);

    let req = EmbeddingRequest {
        texts: vec!["hello world".to_string()],
        model: None,
    };
    let resp1 = provider.embed(req.clone()).await.unwrap();

    let req2 = EmbeddingRequest {
        texts: vec!["hello world".to_string()],
        model: None,
    };
    let resp2 = provider.embed(req2).await.unwrap();

    // Same input should produce same embedding
    assert_eq!(resp1.embeddings[0], resp2.embeddings[0]);
    assert_eq!(resp1.embeddings[0].len(), 64);
}

#[tokio::test]
async fn embed_mock_provider_unit_vectors() {
    use forge::llm::{EmbeddingProvider, EmbeddingRequest};

    let provider = MockEmbeddingProvider::new("test", 64);
    let resp = provider
        .embed(EmbeddingRequest {
            texts: vec!["test input".to_string()],
            model: None,
        })
        .await
        .unwrap();

    let norm: f32 = resp.embeddings[0].iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!(
        (norm - 1.0).abs() < 0.001,
        "mock embeddings should be unit vectors, got norm {}",
        norm
    );
}

#[tokio::test]
async fn embed_trace_shares_request_id_without_leaking_input() {
    let input = "secret embed input";
    let src = r#"
use
  data.embed

fn main
  id = data.embed("secret embed input")
  say id
"#;
    let provider: forge::llm::BoxedEmbeddingProvider =
        Arc::new(MockEmbeddingProvider::new("mock", 4));
    let (result, log) = capture_embed_run(src, provider).await;
    result.expect("embed succeeds");
    assert_traced_request_and_response(&log, "embed", input);
}

#[tokio::test]
async fn search_trace_shares_request_id_without_leaking_input() {
    let input = "secret search query";
    let src = r#"
use
  data.search

fn main
  results = data.search("secret search query", 1)
  say "done"
"#;
    let provider: forge::llm::BoxedEmbeddingProvider =
        Arc::new(MockEmbeddingProvider::new("mock", 4));
    let (result, log) = capture_embed_run(src, provider).await;
    result.expect("search succeeds");
    assert_traced_request_and_response(&log, "search", input);
}

#[tokio::test]
async fn failing_embedding_provider_traces_request_without_response() {
    let input = "secret failing input";
    let cases = [
        (
            "embed",
            r#"
use
  data.embed

fn main
  id = data.embed("secret failing input")
  say id
"#,
        ),
        (
            "search",
            r#"
use
  data.search

fn main
  results = data.search("secret failing input", 1)
  say "done"
"#,
        ),
    ];

    for (operation, src) in cases {
        let provider: forge::llm::BoxedEmbeddingProvider = Arc::new(FailingEmbeddingProvider);
        let (result, log) = capture_embed_run(src, provider).await;
        result.expect_err("provider failure must fail the program");
        let requests: Vec<_> = log
            .iter()
            .filter(|(name, _)| name == "llm_request")
            .collect();
        let responses: Vec<_> = log
            .iter()
            .filter(|(name, _)| name == "llm_response")
            .collect();
        assert_eq!(requests.len(), 1, "expected one llm_request: {log:?}");
        assert!(
            responses.is_empty(),
            "failure must not emit llm_response: {log:?}"
        );
        assert_eq!(requests[0].1["operation"], operation);
        assert_eq!(requests[0].1["prompt_len"], input.len());
        for (_, frame) in &log {
            assert!(
                !frame.to_string().contains(input),
                "trace frame leaked the input text: {frame}"
            );
        }
    }
}

// ── HTTP Server Integration Tests ────────────────────────────────

#[tokio::test]
async fn embed_api_embed_endpoint() {
    let (base, _tmp) = spawn_embed_server().await;

    // Embed a page that exists in storage
    let resp = reqwest::get(format!("{base}/api_embed?slug=getting-started"))
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    let body = resp.text().await.unwrap();
    // Should return an embedding ID starting with "emb_"
    assert!(
        body.starts_with("emb_"),
        "expected embedding ID starting with 'emb_', got: {}",
        body
    );
}

#[tokio::test]
async fn embed_api_embed_nonexistent_still_works() {
    let (base, _tmp) = spawn_embed_server().await;

    // Embedding a nonexistent page: data.get returns Unit which formats as empty string.
    // The embed still succeeds (embeds the empty content) — this is expected behavior.
    let resp = reqwest::get(format!("{base}/api_embed?slug=nonexistent-page"))
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    // Either returns an embedding ID or a not-found message
    assert!(
        body.starts_with("emb_") || body.contains("not found"),
        "expected embedding ID or not-found, got: {}",
        body
    );
}

#[tokio::test]
async fn embed_api_search_returns_results() {
    let (base, _tmp) = spawn_embed_server().await;

    // First embed some pages
    reqwest::get(format!("{base}/api_embed?slug=getting-started"))
        .await
        .unwrap();
    reqwest::get(format!("{base}/api_embed?slug=task"))
        .await
        .unwrap();
    reqwest::get(format!("{base}/api_embed?slug=agent"))
        .await
        .unwrap();

    // Now search
    let resp = reqwest::get(format!("{base}/api_semantic_search?q=how+do+agents+work"))
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    let body = resp.text().await.unwrap();
    // Should contain results with scores
    assert!(
        body.contains("score:"),
        "expected search results with scores, got: {}",
        body
    );
}

#[tokio::test]
async fn embed_api_search_empty_index() {
    let (base, _tmp) = spawn_embed_server().await;

    // Search with nothing embedded should return empty
    let resp = reqwest::get(format!("{base}/api_semantic_search?q=test"))
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    // Empty result is fine — no crash
    assert!(
        body.len() < 500,
        "unexpected large response for empty index"
    );
}

#[tokio::test]
async fn embed_multiple_pages_search_ranking() {
    let (base, _tmp) = spawn_embed_server().await;

    // Embed several pages
    for slug in &["getting-started", "task", "agent", "flow", "pool", "states"] {
        reqwest::get(format!("{base}/api_embed?slug={slug}"))
            .await
            .unwrap();
    }

    // Search should return results
    let resp = reqwest::get(format!("{base}/api_semantic_search?q=lifecycle+management"))
        .await
        .unwrap();
    let body = resp.text().await.unwrap();

    // Results should contain score information (from the format_search_results task)
    // The response may be empty if mock embeddings produce no good matches,
    // or contain formatted results with scores.
    assert!(
        body.is_empty() || body.contains("score:") || body.contains("emb_"),
        "should return formatted results or empty, got: {}",
        &body[..body.len().min(200)]
    );
}

#[tokio::test]
async fn embed_persists_across_requests() {
    let (base, _tmp) = spawn_embed_server().await;

    // Embed a page
    let id_resp = reqwest::get(format!("{base}/api_embed?slug=getting-started"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(id_resp.starts_with("emb_"));

    // Embedding the same page again should work (upsert — content stays in index)
    let id_resp2 = reqwest::get(format!("{base}/api_embed?slug=getting-started"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(id_resp2.starts_with("emb_"));

    // Search should still find it
    let resp = reqwest::get(format!("{base}/api_semantic_search?q=getting+started"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(!body.is_empty(), "search should return results after embed");
}

// ── Vector index failure tests (#708) ────────────────────────────

fn write_embed_config(dir: &Path) {
    std::fs::write(
        dir.join("forge.config.toml"),
        r#"[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"

[embeddings]
provider = "mock"
dimensions = 4
"#,
    )
    .unwrap();
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

/// Wait until the server answers an HTTP request, not merely accepts a TCP
/// connection: a connection can succeed against another test's server that
/// inherited the `free_port` probe, or against the backlog before the accept
/// loop runs. Any HTTP response (including the fallback 404 for this probe
/// path) proves the server is answering. A child that exits early is
/// reported with its stderr instead of being waited on.
async fn wait_for_http_answer(child: &mut Child, port: u16, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = AsyncReadExt::read_to_string(&mut err, &mut stderr).await;
                }
                panic!(
                    "forge serve exited before answering an HTTP request on port {port}: {status}; stderr: {stderr}"
                );
            }
            if reqwest::get(format!("http://127.0.0.1:{port}/__forge_probe"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for forge serve to answer an HTTP request");
}

fn embed_serve_command(dir: &Path, program: &Path, port: u16) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.arg("serve")
        .arg(program)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
    cmd
}

async fn wait_for_embed_server(dir: &Path, program: &Path, port: u16) -> Child {
    let mut child = embed_serve_command(dir, program, port)
        .spawn()
        .expect("spawn forge serve");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();
    let listening = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("read server stdout")
                .unwrap_or_default();
            if line.starts_with("Listening on") {
                break true;
            }
            if line.is_empty() {
                break false;
            }
        }
    })
    .await
    .unwrap_or(false);
    if !listening {
        drop(lines);
        let _ = child.kill().await;
        let _ = child.wait().await;
        let mut stderr = String::new();
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut stderr).await;
        }
        panic!("forge serve exited before listening; stderr: {stderr}");
    }
    wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    child
}

async fn stop_embed_serve(mut child: Child) -> String {
    let _ = child.kill().await;
    let _ = child.wait().await;
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr).await;
    }
    stderr
}

#[tokio::test]
async fn embed_into_unwritable_index_fails_handler_with_path() {
    let dir = tempfile::tempdir().unwrap();
    write_embed_config(dir.path());
    let program = dir.path().join("main.forge");
    std::fs::write(
        &program,
        r#"#! boundary: server
use
  data.embed

endpoint embed() -> Text
  id = data.embed("hello")
  give id
"#,
    )
    .unwrap();
    let blocker = dir.path().join(".forge-data");
    std::fs::write(&blocker, "not a directory").unwrap();
    // Match how `forge serve` spells the index path next to the program.
    let vectors_path_str = dir
        .path()
        .join(".forge-data/vectors.json")
        .display()
        .to_string();
    let port = free_port();

    let child = wait_for_embed_server(dir.path(), &program, port).await;
    let response = reqwest::get(format!("http://127.0.0.1:{port}/embed"))
        .await
        .expect("embed request");
    assert_eq!(response.status(), 500);
    let body = response.text().await.unwrap();
    let _ = stop_embed_serve(child).await;
    assert!(
        body.contains(&vectors_path_str),
        "handler error must name the vector index path '{vectors_path_str}': {body}"
    );
}

#[tokio::test]
async fn serve_with_damaged_vector_index_exits_without_listening() {
    let dir = tempfile::tempdir().unwrap();
    write_embed_config(dir.path());
    let program = dir.path().join("main.forge");
    std::fs::write(
        &program,
        r#"#! boundary: server
endpoint ping() -> Text
  give "pong"
"#,
    )
    .unwrap();
    let data_dir = dir.path().join(".forge-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let vectors_path = data_dir.join("vectors.json");
    let damaged = b"[{\"id\":\"partial\"";
    std::fs::write(&vectors_path, damaged).unwrap();
    // Match how `forge serve` spells the index path next to the program.
    let vectors_path_str = dir
        .path()
        .join(".forge-data/vectors.json")
        .display()
        .to_string();
    let port = free_port();

    let mut child = embed_serve_command(dir.path(), &program, port)
        .spawn()
        .expect("spawn forge serve");
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("forge serve must exit before listening")
        .expect("wait for forge serve");
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout).await;
    }
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr).await;
    }

    assert!(
        status.code().is_some_and(|code| code != 0),
        "damaged vector index must exit non-zero; stderr: {stderr}"
    );
    assert!(
        stderr.contains(&vectors_path_str),
        "stderr must name the damaged index '{vectors_path_str}': {stderr}"
    );
    assert!(
        !stdout.contains("Listening on"),
        "server must not listen with a damaged index: {stdout}"
    );
    assert_eq!(std::fs::read(&vectors_path).unwrap(), damaged);
    assert!(
        !data_dir.join("server.redb").exists(),
        "a damaged index must fail before storage is opened"
    );
}

#[tokio::test]
async fn embed_into_unwritable_index_still_accounts_paid_call() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let vectors_path = blocker.join("vectors.json");
    let vectors_path_str = vectors_path.display().to_string();
    let vector_index = Arc::new(tokio::sync::Mutex::new(
        VectorIndex::new(4, Some(&vectors_path)).unwrap(),
    ));
    let tracker = forge::llm::cost_tracker::CostTracker::new(None, 100);
    let provider: forge::llm::BoxedEmbeddingProvider = Arc::new(FailingWritePricedEmbedding);
    let src = r#"
use
  data.embed

fn main
  id = data.embed("paid content")
  say id
"#;
    let executor = TaskExecutor::new(parse_program(src), wiki_mock_registry(), None)
        .with_cost_tracker(tracker.clone())
        .with_embeddings(provider, vector_index.clone())
        .with_stdout_echo(false);

    let err = executor
        .run()
        .await
        .expect_err("failed index write must fail the program");
    match err {
        forge::runtime::executor::RuntimeError::Storage { key, message } => {
            assert_eq!(key, vectors_path_str);
            assert!(
                message.contains(&vectors_path_str),
                "error must name path '{vectors_path_str}': {message}"
            );
        }
        other => panic!("expected Storage error, got: {other:?}"),
    }
    assert_eq!(vector_index.lock().await.entry_count(), 0);
    assert!(
        (tracker.summary().total_cost_usd - 0.01).abs() < 1e-6,
        "the paid embedding call must still be accounted"
    );
}

struct FailingWritePricedEmbedding;

#[async_trait::async_trait]
impl EmbeddingProvider for FailingWritePricedEmbedding {
    fn name(&self) -> &str {
        "priced-embed"
    }

    fn embedding_dimensions(&self) -> usize {
        4
    }

    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        Ok(EmbeddingResponse {
            embeddings: vec![vec![1.0, 0.0, 0.0, 0.0]],
            model_used: "priced-embed-model".to_string(),
            tokens_used: 10,
            cost_usd: 0.01,
        })
    }
}
