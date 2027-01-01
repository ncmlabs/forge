// Integrated acceptance tests for trace identity (#684).
//
// Cases 1-10 of the #684 contract. Synchronisation uses barriers, channels and
// bounded yield loops over the captured trace — never sleeps.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::{AgentDecl, Program, SystemDecl, TopLevel, WardenDecl};
use forge::cli_output::RunSummary;
use forge::llm::cost_tracker::CostTracker;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, EmbeddingProvider, EmbeddingRequest, EmbeddingResponse,
    LLMProvider, ProviderCapabilities, ProviderError,
};
use forge::runtime::agent::{AgentProcess, AgentSignal};
use forge::runtime::event_bus::{EventPayload, SharedEventBus};
use forge::runtime::executor::{RuntimeError, TaskExecutor};
use forge::runtime::instance_registry::SharedInstanceRegistry;
use forge::runtime::skill_executor::SkillExecutor;
use forge::runtime::skill_loader::SkillLoader;
use forge::runtime::skill_registry::SkillRegistry;
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::SystemRuntime;
use forge::runtime::vector_index::VectorIndex;
use forge::runtime::warded::WardedRuntime;
use forge::tracer::Tracer;
use tokio::sync::{mpsc, oneshot, Barrier, Notify};

// ── Helpers ─────────────────────────────────────────────────────────────────

fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn system_decl_for(program: &Program) -> SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must declare a system")
}

fn warden_decl_for(program: &Program, name: &str) -> WardenDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(w) if w.name.node == name => Some(w.clone()),
            _ => None,
        })
        .expect("source must declare the warden")
}

fn parse_agent(src: &str) -> (AgentDecl, Program) {
    let program = parse_program(src);
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("source must declare an agent");
    (decl, program)
}

fn system_runtime(src: &str, providers: Arc<ProviderRegistry>, tracer: Tracer) -> SystemRuntime {
    let program = parse_program(src);
    let decl = system_decl_for(&program);
    SystemRuntime::new(&decl, &program, providers, Some(tracer), None)
        .expect("system runtime builds")
}

fn system_runtime_with_skills(
    src: &str,
    providers: Arc<ProviderRegistry>,
    tracer: Tracer,
    skill_executor: Arc<SkillExecutor>,
) -> SystemRuntime {
    let program = parse_program(src);
    let decl = system_decl_for(&program);
    SystemRuntime::new_with_skills(
        &decl,
        &program,
        providers,
        Some(tracer),
        None,
        Some(skill_executor),
    )
    .expect("system runtime builds")
}

fn mock_registry_with(provider: Arc<dyn LLMProvider>) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new("mock");
    registry.register("mock", provider);
    Arc::new(registry)
}

fn mock_registry() -> Arc<ProviderRegistry> {
    mock_registry_with(Arc::new(
        MockProvider::new("mock").with_default("mock response"),
    ))
}

fn priced_registry() -> Arc<ProviderRegistry> {
    mock_registry_with(Arc::new(
        MockProvider::new("mock")
            .with_default("priced response")
            .with_cost(Some(1.0), Some(1.0)),
    ))
}

fn completion(name: &str, content: &str) -> CompletionResponse {
    CompletionResponse {
        content: content.to_string(),
        tool_calls: Vec::new(),
        tokens_in: 4,
        tokens_out: 2,
        latency_ms: 1,
        model_used: "test-model".to_string(),
        provider_name: name.to_string(),
        cost_usd: 0.0,
        confidence: forge::llm::AnswerConfidence::measured(0.85),
    }
}

fn frames(tracer: &Tracer, event: &str) -> Vec<serde_json::Value> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == event)
        .map(|(_, value)| value)
        .collect()
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn started_count(tracer: &Tracer, agent: &str) -> usize {
    frames(tracer, "AgentStarted")
        .iter()
        .filter(|frame| frame["agent"] == agent)
        .count()
}

fn lineage(tracer: &Tracer, agent: &str) -> Vec<(String, u64, Option<String>)> {
    frames(tracer, "AgentStarted")
        .iter()
        .filter(|frame| frame["agent"] == agent)
        .map(|frame| {
            (
                frame["instance_id"]
                    .as_str()
                    .expect("AgentStarted carries instance_id")
                    .to_string(),
                frame["attempt"]
                    .as_u64()
                    .expect("AgentStarted carries attempt"),
                frame["previous_instance_id"].as_str().map(str::to_string),
            )
        })
        .collect()
}

async fn registered_instance_id(registry: &SharedInstanceRegistry, name: &str) -> uuid::Uuid {
    registry
        .read()
        .await
        .find_by_name(name)
        .into_iter()
        .next()
        .map(|instance| instance.instance_id)
        .unwrap_or_else(|| panic!("no registered instance named {name}"))
}

async fn publish_event(bus: &SharedEventBus, event_name: &str) {
    bus.read().await.publish(&EventPayload {
        event_name: event_name.to_string(),
        args: Vec::new(),
        source_agent: "test".to_string(),
        fields: HashMap::new(),
    });
}

fn assert_summary_reconciles(tracer: &Tracer) -> serde_json::Value {
    let summary = RunSummary::collect(&tracer.stats().snapshot());
    let doc = serde_json::to_value(&summary).expect("serialize summary");
    let rows = doc["by_agent"]
        .as_array()
        .expect("by_agent must be an array");
    let outside = &doc["outside_agent"];

    let mut llm_calls = 0u64;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut warden_events = 0u64;
    let mut cost_usd = 0.0f64;
    for row in rows.iter().chain(std::iter::once(outside)) {
        llm_calls += row["llm_calls"].as_u64().expect("llm_calls");
        tokens_in += row["tokens_in"].as_u64().expect("tokens_in");
        tokens_out += row["tokens_out"].as_u64().expect("tokens_out");
        warden_events += row["warden_events"].as_u64().expect("warden_events");
        let row_cost = row["cost_usd"].as_f64().expect("cost_usd");
        assert!(row_cost >= 0.0, "cost_usd must be non-negative: {row}");
        cost_usd += row_cost;
    }

    assert_eq!(doc["llm_calls"].as_u64(), Some(llm_calls), "{doc}");
    assert_eq!(doc["tokens_in"].as_u64(), Some(tokens_in), "{doc}");
    assert_eq!(doc["tokens_out"].as_u64(), Some(tokens_out), "{doc}");
    assert_eq!(doc["warden_events"].as_u64(), Some(warden_events), "{doc}");
    assert_eq!(
        doc["cost_usd"].as_f64(),
        Some(cost_usd),
        "summary cost must equal the row-order fold exactly: {doc}"
    );
    doc
}

fn create_llm_skill(name: &str, allowed_tools: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let skill_dir = dir.path().join(name);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    let tools: String = allowed_tools
        .iter()
        .map(|tool| format!("  - {tool}\n"))
        .collect();
    let mut file = std::fs::File::create(skill_dir.join("SKILL.md")).expect("create SKILL.md");
    write!(
        file,
        "---\nname: {name}\ndescription: LLM-backed test skill\ntimeout: 30\nallowed-tools:\n{tools}---\n\nDo the requested work.\n"
    )
    .expect("write SKILL.md");
    dir
}

fn skill_registry_for(dir: &tempfile::TempDir) -> Arc<Mutex<SkillRegistry>> {
    let mut registry = SkillRegistry::new();
    for skill in SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]) {
        registry.register(skill);
    }
    Arc::new(Mutex::new(registry))
}

async fn run_system_with_storage(
    src: &str,
    store_path: &Path,
    tracer: Option<Tracer>,
) -> Result<(), RuntimeError> {
    let storage = Arc::new(ForgeStorage::open(store_path).expect("open storage"));
    let executor = TaskExecutor::new(parse_program(src), mock_registry(), tracer)
        .with_stdout_echo(false)
        .with_storage(storage);
    executor.run().await.map(|_| ())
}

struct BarrierProvider {
    name: String,
    caps: ProviderCapabilities,
    barrier: Arc<Barrier>,
}

#[async_trait]
impl LLMProvider for BarrierProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.barrier.wait().await;
        Ok(completion(
            &self.name,
            &format!("done: {}", request.prompt.len()),
        ))
    }
}

struct GateProvider {
    name: String,
    caps: ProviderCapabilities,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl LLMProvider for GateProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let release = self.release.lock().await.take();
        if let Some(rx) = release {
            let _ = rx.await;
        }
        Ok(completion(&self.name, "released"))
    }
}

fn gated_registry() -> (
    Arc<ProviderRegistry>,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let provider = GateProvider {
        name: "mock".to_string(),
        caps: ProviderCapabilities::default(),
        entered: Mutex::new(Some(entered_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    };
    (
        mock_registry_with(Arc::new(provider)),
        entered_rx,
        release_tx,
    )
}

struct PricedEmbeddingProvider;

#[async_trait]
impl EmbeddingProvider for PricedEmbeddingProvider {
    fn name(&self) -> &str {
        "priced-embed"
    }

    fn embedding_dimensions(&self) -> usize {
        4
    }

    fn cost_per_1k_tokens(&self) -> f32 {
        1.0
    }

    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse, ProviderError> {
        Ok(EmbeddingResponse {
            embeddings: vec![vec![1.0, 0.0, 0.0, 0.0]],
            model_used: "priced-embed-model".to_string(),
            tokens_used: 9,
            cost_usd: 0.25,
        })
    }
}

// ── Case 1: two instances of one declaration overlap ────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_instances_of_one_declaration_overlapping_llm_calls_keep_their_identity() {
    let barrier = Arc::new(Barrier::new(2));
    let providers = mock_registry_with(Arc::new(BarrierProvider {
        name: "mock".to_string(),
        caps: ProviderCapabilities::default(),
        barrier,
    }));
    let tracer = Tracer::with_capture();
    let runtime = system_runtime(
        r#"use
  llm.reason

agent worker
  on start
    result = reason "overlap probe"
    say result

system pair
  use
    a: worker
    b: worker
"#,
        providers,
        tracer.clone(),
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("overlapping instances should finish")
        .expect("system should succeed");

    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 2, "both instances must call: {requests:?}");
    assert_eq!(
        responses.len(),
        2,
        "every request must respond: {responses:?}"
    );

    let request_by_id: HashMap<String, serde_json::Value> = requests
        .iter()
        .map(|request| {
            (
                request["request_id"]
                    .as_str()
                    .expect("request_id")
                    .to_string(),
                request.clone(),
            )
        })
        .collect();
    assert_eq!(request_by_id.len(), 2, "request ids must be distinct");
    let request_instances: HashSet<String> = requests
        .iter()
        .map(|request| {
            request["instance_id"]
                .as_str()
                .expect("request instance_id")
                .to_string()
        })
        .collect();
    assert_eq!(
        request_instances.len(),
        2,
        "two instances of one declaration must be distinct: {requests:?}"
    );

    for response in &responses {
        let request_id = response["request_id"]
            .as_str()
            .expect("response request_id");
        let request = request_by_id
            .get(request_id)
            .unwrap_or_else(|| panic!("response for unknown request {request_id}: {response}"));
        assert_eq!(
            response["instance_id"], request["instance_id"],
            "response for {request_id} must carry the requesting instance's id"
        );
        assert_eq!(response["agent"], request["agent"]);
        assert_eq!(response["attempt"], request["attempt"]);
        assert_eq!(request["agent"], "worker");
        assert_eq!(request["attempt"], 1);
    }
    for request in &requests {
        let request_id = request["request_id"].as_str().expect("request_id");
        assert!(
            responses
                .iter()
                .any(|response| response["request_id"] == request_id),
            "request {request_id} has no response"
        );
    }

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 2, "{snapshot:?}");
    for row in &snapshot.by_agent {
        assert_eq!(row.identity.agent, "worker");
        assert_eq!(row.identity.attempt, 1);
        assert_eq!(row.bucket.llm_calls, 1);
    }
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}

// ── Case 2: parallel requests, reverse-order responses ──────────────────────

const FIRST_PROMPT: &str = "first probe";
const SECOND_PROMPT: &str = "second probe";

struct ReverseOrderProvider {
    name: String,
    caps: ProviderCapabilities,
    started: mpsc::UnboundedSender<()>,
    first_gate: Arc<Notify>,
    second_gate: Arc<Notify>,
}

#[async_trait]
impl LLMProvider for ReverseOrderProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let gate = if request.prompt.contains("first") {
            &self.first_gate
        } else {
            &self.second_gate
        };
        let _ = self.started.send(());
        gate.notified().await;
        Ok(completion(&self.name, "paired response"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_requests_in_one_agent_pair_by_request_id_when_responses_arrive_in_reverse_order()
{
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let first_gate = Arc::new(Notify::new());
    let second_gate = Arc::new(Notify::new());
    let providers = mock_registry_with(Arc::new(ReverseOrderProvider {
        name: "mock".to_string(),
        caps: ProviderCapabilities::default(),
        started: started_tx,
        first_gate: first_gate.clone(),
        second_gate: second_gate.clone(),
    }));
    let tracer = Tracer::with_capture();
    let source = format!(
        r#"use
  llm.reason

flow pairflow
  gives Text

  stage first
    give reason "{FIRST_PROMPT}"

  stage second
    give reason "{SECOND_PROMPT}"

agent worker
  on start
    result = pairflow()
    say result
"#
    );
    let (decl, program) = parse_agent(&source);
    let mut agent = AgentProcess::new(
        decl,
        None,
        providers,
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    );
    let identity = agent.identity().clone();
    let handle = tokio::spawn(async move { agent.run().await });

    tokio::time::timeout(Duration::from_secs(5), async {
        started_rx.recv().await.expect("first request arrives");
        started_rx.recv().await.expect("second request arrives");
    })
    .await
    .expect("both parallel requests must reach the provider");

    let requests = frames(&tracer, "llm_request");
    assert_eq!(requests.len(), 2, "both stages must request: {requests:?}");
    let first_prompt_is_first =
        requests[0]["prompt_len"].as_u64() == Some(FIRST_PROMPT.len() as u64);
    let second_prompt_is_first =
        requests[1]["prompt_len"].as_u64() == Some(FIRST_PROMPT.len() as u64);
    assert_ne!(
        first_prompt_is_first, second_prompt_is_first,
        "the two requests must be the two distinct prompts: {requests:?}"
    );

    let first_request_id = requests[0]["request_id"]
        .as_str()
        .expect("first request_id")
        .to_string();
    let second_request_id = requests[1]["request_id"]
        .as_str()
        .expect("second request_id")
        .to_string();

    // Respond to the second traced request first.
    if second_prompt_is_first {
        first_gate.notify_one();
    } else {
        second_gate.notify_one();
    }
    let second_for_wait = second_request_id.clone();
    wait_until("second request's response", || {
        tracer.captured_log().iter().any(|(name, frame)| {
            name == "llm_response" && frame["request_id"] == second_for_wait.as_str()
        })
    })
    .await;

    // Now let the first traced request respond.
    if second_prompt_is_first {
        second_gate.notify_one();
    } else {
        first_gate.notify_one();
    }

    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("agent should finish after both responses")
        .expect("agent task join")
        .expect("agent run");

    let responses = frames(&tracer, "llm_response");
    assert_eq!(
        responses.len(),
        2,
        "every request must respond: {responses:?}"
    );
    let response_ids: Vec<&str> = responses
        .iter()
        .map(|response| {
            response["request_id"]
                .as_str()
                .expect("response request_id")
        })
        .collect();
    assert_eq!(
        response_ids,
        vec![second_request_id.as_str(), first_request_id.as_str()],
        "responses must arrive in the reverse order of requests"
    );

    for response in &responses {
        let request = requests
            .iter()
            .find(|request| request["request_id"] == response["request_id"])
            .expect("response must pair with a request");
        assert_eq!(
            response["instance_id"], request["instance_id"],
            "pairing must go through request_id"
        );
        assert_eq!(response["agent"], request["agent"]);
        assert_eq!(response["attempt"], request["attempt"]);
        assert_eq!(response["agent"], identity.agent);
        assert_eq!(response["instance_id"], identity.instance_id.to_string());
        assert_eq!(response["attempt"], identity.attempt);
        assert_eq!(response["attempt"], 1);
    }

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot.by_agent[0].bucket.llm_calls, 2);
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}

// ── Case 3: shared unscoped skill executor, calling-agent identity ──────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_skill_executor_built_with_unscoped_run_tracer_attributes_to_calling_agents() {
    let skill_dir = create_llm_skill("shared", &["Read"]);
    let barrier = Arc::new(Barrier::new(2));
    let providers = mock_registry_with(Arc::new(BarrierProvider {
        name: "mock".to_string(),
        caps: ProviderCapabilities::default(),
        barrier,
    }));
    let tracer = Tracer::with_capture();
    // `forge run` builds the shared executor with the run tracer attached, but
    // unscoped: each caller's scoped tracer must still win for its invocation.
    let skill_executor = Arc::new(
        SkillExecutor::new(providers.clone(), skill_registry_for(&skill_dir))
            .with_tracer(Arc::new(tracer.clone())),
    );
    let runtime = system_runtime_with_skills(
        r#"use
  skill.shared.invoke

agent alpha
  on start
    result = skill.shared.invoke("from-alpha")
    say result

agent beta
  on start
    result = skill.shared.invoke("from-beta")
    say result

system pair
  use
    a: alpha
    b: beta
"#,
        providers,
        tracer.clone(),
        skill_executor,
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("concurrent skill calls should finish")
        .expect("system should succeed");

    let started = frames(&tracer, "AgentStarted");
    let started_identity: HashMap<String, (String, u64)> = started
        .iter()
        .map(|frame| {
            (
                frame["agent"].as_str().expect("agent").to_string(),
                (
                    frame["instance_id"]
                        .as_str()
                        .expect("instance_id")
                        .to_string(),
                    frame["attempt"].as_u64().expect("attempt"),
                ),
            )
        })
        .collect();
    assert_eq!(started_identity.len(), 2, "{started:?}");

    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(responses.len(), 2, "{responses:?}");
    let mut request_agents = HashSet::new();
    for request in &requests {
        let agent = request["agent"].as_str().expect("agent");
        let (instance_id, attempt) = started_identity
            .get(agent)
            .unwrap_or_else(|| panic!("skill frame for unknown agent {agent}: {request}"));
        assert_eq!(request["operation"], "skill");
        assert_eq!(request["instance_id"], instance_id.as_str());
        assert_eq!(request["attempt"].as_u64(), Some(*attempt));
        request_agents.insert(agent.to_string());
    }
    assert_eq!(
        request_agents,
        HashSet::from(["alpha".to_string(), "beta".to_string()]),
        "both callers' skill LLM frames must be present"
    );

    for response in &responses {
        let request = requests
            .iter()
            .find(|request| request["request_id"] == response["request_id"])
            .expect("skill response must pair with a request");
        assert_eq!(response["instance_id"], request["instance_id"]);
        assert_eq!(response["agent"], request["agent"]);
        assert_eq!(response["attempt"], request["attempt"]);
    }

    let calls = frames(&tracer, "skill_call");
    let returns = frames(&tracer, "skill_return");
    assert_eq!(calls.len(), 2, "one skill_call per caller: {calls:?}");
    assert_eq!(returns.len(), 2, "one skill_return per caller: {returns:?}");
    for frame in &calls {
        assert_eq!(frame["skill"], "shared.invoke", "{frame}");
    }
    for frame in &returns {
        assert_eq!(frame["skill"], "shared.invoke", "{frame}");
        assert_eq!(frame["success"], true, "{frame}");
    }

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 2, "{snapshot:?}");
    for row in &snapshot.by_agent {
        assert!(
            started_identity.contains_key(&row.identity.agent),
            "summary row names an agent that did not start: {row:?}"
        );
        assert_eq!(row.bucket.llm_calls, 1, "{row:?}");
        let (instance_id, attempt) = started_identity
            .get(&row.identity.agent)
            .expect("row agent started");
        assert_eq!(&row.identity.instance_id.to_string(), instance_id);
        assert_eq!(row.identity.attempt, *attempt as u32);
    }
    assert_eq!(
        snapshot.outside_agent.llm_calls, 0,
        "skill calls must not count outside the calling agent"
    );
}

// ── Case 4: inheritance for tasks/pool tasks; new identities for pool/spawn ─

#[tokio::test]
async fn task_called_from_agent_inherits_agent_identity() {
    let tracer = Tracer::with_capture();
    let runtime = system_runtime(
        r#"use
  llm.reason

task ask
  needs prompt: Text
  gives Text
  do
    answer = reason "task probe {prompt}"
    give answer

agent caller
  on start
    result = ask("go")
    say result

system s
  use
    c: caller
"#,
        mock_registry(),
        tracer.clone(),
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system should finish")
        .expect("system should succeed");

    let started = frames(&tracer, "AgentStarted");
    let caller = started
        .iter()
        .find(|frame| frame["agent"] == "caller")
        .expect("caller AgentStarted");
    let caller_id = caller["instance_id"].as_str().expect("caller id");
    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    for frame in requests.iter().chain(responses.iter()) {
        assert_eq!(frame["agent"], "caller", "{frame}");
        assert_eq!(frame["instance_id"], caller_id, "{frame}");
        assert_eq!(frame["attempt"], 1, "{frame}");
    }
    let calls = frames(&tracer, "task_call");
    let returns = frames(&tracer, "task_return");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["task"], "ask");
    assert_eq!(returns.len(), 1, "{returns:?}");
    assert_eq!(returns[0]["task"], "ask");
    assert_eq!(returns[0]["success"], true);

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot.by_agent[0].identity.agent, "caller");
    assert_eq!(snapshot.by_agent[0].bucket.llm_calls, 1);
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}

#[tokio::test]
async fn pool_task_workers_called_from_agent_inherit_agent_identity() {
    let tracer = Tracer::with_capture();
    let runtime = system_runtime(
        r#"use
  llm.reason

task Worker
  needs input: Text
  gives Text
  do
    answer = reason "pool task probe {input}"
    give answer

agent caller
  on start
    result = workers.send("run", "go")
    say result

pool workers
  workers: Worker * 2
  strategy: all

system s
  use
    c: caller
"#,
        mock_registry(),
        tracer.clone(),
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system should finish")
        .expect("system should succeed");

    let caller = frames(&tracer, "AgentStarted")
        .into_iter()
        .find(|frame| frame["agent"] == "caller")
        .expect("caller AgentStarted");
    let caller_id = caller["instance_id"].as_str().expect("caller id");
    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(responses.len(), 2, "{responses:?}");
    for frame in requests.iter().chain(responses.iter()) {
        assert_eq!(frame["agent"], "caller", "{frame}");
        assert_eq!(frame["instance_id"], caller_id, "{frame}");
        assert_eq!(frame["attempt"], 1, "{frame}");
    }

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot.by_agent[0].identity.agent, "caller");
    assert_eq!(snapshot.by_agent[0].bucket.llm_calls, 2);
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}

#[tokio::test]
async fn pool_agents_get_new_identities() {
    let tracer = Tracer::with_capture();
    let runtime = system_runtime(
        r#"use
  llm.reason

agent Worker
  on run
    result = reason "pool agent probe"
    give result

agent caller
  on start
    result = workers.send("run", "go")
    say result

pool workers
  workers: Worker * 2
  strategy: all

system s
  use
    c: caller
"#,
        mock_registry(),
        tracer.clone(),
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system should finish")
        .expect("system should succeed");

    let started = frames(&tracer, "AgentStarted");
    let caller = started
        .iter()
        .find(|frame| frame["agent"] == "caller")
        .expect("caller AgentStarted");
    let caller_id = caller["instance_id"].as_str().expect("caller id");

    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(responses.len(), 2, "{responses:?}");
    let mut pool_instance_ids = HashSet::new();
    for frame in requests.iter().chain(responses.iter()) {
        assert_eq!(frame["agent"], "Worker", "{frame}");
        assert_eq!(frame["attempt"], 1, "{frame}");
        assert!(
            frame.get("previous_instance_id").is_none(),
            "a pool agent starts its own lineage: {frame}"
        );
        assert_ne!(
            frame["instance_id"], caller_id,
            "a pool agent must not inherit the caller's instance id: {frame}"
        );
        pool_instance_ids.insert(
            frame["instance_id"]
                .as_str()
                .expect("pool agent instance_id")
                .to_string(),
        );
    }
    assert_eq!(
        pool_instance_ids.len(),
        2,
        "each pool agent gets its own instance id"
    );

    let snapshot = tracer.stats().snapshot();
    let worker_rows: Vec<_> = snapshot
        .by_agent
        .iter()
        .filter(|row| row.identity.agent == "Worker")
        .collect();
    assert_eq!(worker_rows.len(), 2, "{snapshot:?}");
    for row in &worker_rows {
        assert_eq!(row.identity.attempt, 1);
        assert!(row.identity.previous_instance_id.is_none());
        assert_eq!(row.bucket.llm_calls, 1);
        assert!(
            pool_instance_ids.contains(&row.identity.instance_id.to_string()),
            "summary row must name the traced pool agent: {row:?}"
        );
        assert_ne!(
            row.identity.instance_id.to_string(),
            caller_id,
            "pool agent row reused the caller's identity"
        );
    }
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawned_child_gets_new_identity_and_matches_registry_id() {
    let tracer = Tracer::with_capture();
    let (providers, entered_rx, release_tx) = gated_registry();
    let program = parse_program(
        r#"use
  llm.reason

agent child
  on start
    result = reason "child probe"
    say result

agent parent
  on start
    spawn child as "c"

system s
  use
    p: parent
"#,
    );
    let decl = system_decl_for(&program);
    let runtime = SystemRuntime::new(&decl, &program, providers, Some(tracer.clone()), None)
        .expect("system runtime builds");
    let registry = runtime.instance_registry().clone();
    let system = tokio::spawn(async move { runtime.start().await });

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("child never reached its provider")
        .expect("entered channel");

    let started = frames(&tracer, "AgentStarted");
    let child = started
        .iter()
        .find(|frame| frame["agent"] == "child")
        .expect("child AgentStarted");
    let parent = started
        .iter()
        .find(|frame| frame["agent"] == "parent")
        .expect("parent AgentStarted");
    let child_id = child["instance_id"].as_str().expect("child id");
    let parent_id = parent["instance_id"].as_str().expect("parent id");
    assert_ne!(child_id, parent_id, "child reused the parent instance id");
    assert_eq!(child["attempt"], 1);
    assert!(
        child.get("previous_instance_id").is_none(),
        "a spawned child starts its own lineage: {child}"
    );

    let registered = registry.read().await.find_by_name("child");
    assert_eq!(registered.len(), 1, "expected one registered child");
    assert_eq!(
        registered[0].instance_id.to_string(),
        child_id,
        "registry id must equal the traced child instance_id"
    );

    release_tx
        .send(())
        .expect("release the gated child provider");
    tokio::time::timeout(Duration::from_secs(5), system)
        .await
        .expect("system should finish after child release")
        .expect("system task join")
        .expect("system should succeed");

    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    for frame in requests.iter().chain(responses.iter()) {
        assert_eq!(frame["agent"], "child", "{frame}");
        assert_eq!(frame["instance_id"], child_id, "{frame}");
        assert_eq!(frame["attempt"], 1, "{frame}");
    }
}

// ── Case 5: restart lineage and stale queued failure ────────────────────────

const RESTART_SOURCE: &str = r#"event Trigger
  n: Number

agent worker
  subscribe Trigger
  on Trigger
    say missing_variable

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system s
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_lineage_and_stale_queued_failure_drop_without_ward_action() {
    let program = parse_program(RESTART_SOURCE);
    let warden = warden_decl_for(&program, "boss");
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(warden, &program, mock_registry(), Some(tracer.clone()));
    runtime.spawn_all().await.expect("spawn worker");
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    let first = registered_instance_id(&registry, "worker").await;
    let supervisor = tokio::spawn(async move { runtime.run().await });

    wait_until("first worker attempt", || {
        started_count(&tracer, "worker") >= 1
    })
    .await;
    signals
        .send(AgentSignal::Crash {
            agent_name: "worker".to_string(),
        })
        .await
        .expect("send crash");
    wait_until("worker replacement", || {
        started_count(&tracer, "worker") >= 2
    })
    .await;
    let second = registered_instance_id(&registry, "worker").await;
    assert_ne!(second, first, "restart kept the first instance id");

    let lineage = lineage(&tracer, "worker");
    assert_eq!(lineage.len(), 2, "{lineage:?}");
    assert_eq!(lineage[0].1, 1);
    assert_eq!(lineage[0].2, None);
    assert_eq!(
        lineage[0].0,
        first.to_string(),
        "first AgentStarted must name the first registry id"
    );
    assert_eq!(lineage[1].1, 2, "{lineage:?}");
    assert_eq!(
        lineage[1].2.as_deref(),
        Some(first.to_string().as_str()),
        "replacement must name its predecessor: {lineage:?}"
    );
    assert_eq!(lineage[1].0, second.to_string());
    assert_eq!(
        frames(&tracer, "AgentStarted")
            .iter()
            .filter(|frame| frame["agent"] == "worker")
            .filter(|frame| frame["attempt"] == 2)
            .count(),
        1,
        "exactly one replacement AgentStarted"
    );

    // A failure queued by the replaced instance must be dropped, not acted on.
    signals
        .send(AgentSignal::From {
            origin: first,
            nudges: 0,
            signal: Box::new(AgentSignal::Crash {
                agent_name: "worker".to_string(),
            }),
        })
        .await
        .expect("send stale signal");
    signals
        .send(AgentSignal::Shutdown)
        .await
        .expect("send shutdown");
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor task join");
    assert!(result.is_ok(), "supervisor returned an error: {result:?}");

    let drops = frames(&tracer, "stale_signal_dropped");
    assert_eq!(drops.len(), 1, "expected one stale drop: {drops:?}");
    assert_eq!(drops[0]["warden"], "boss");
    assert_eq!(drops[0]["agent"], "worker");
    assert_eq!(drops[0]["signal"], "crash");
    assert_eq!(drops[0]["origin"], first.to_string());
    assert_eq!(drops[0]["current_instance_id"], second.to_string());

    let actions = frames(&tracer, "ward_action");
    assert_eq!(
        actions.len(),
        1,
        "a stale queued failure must not add a ward_action: {actions:?}"
    );
    assert_eq!(actions[0]["failure_type"], "Crash");
    assert_eq!(actions[0]["instance_id"], first.to_string());
    assert_eq!(actions[0]["attempt"], 1);
    assert_eq!(
        started_count(&tracer, "worker"),
        2,
        "the stale failure started another instance"
    );
}

const SCOPE_ALL_SOURCE: &str = r#"event Trigger
  n: Number

agent crasher
  subscribe Trigger
  on Trigger
    say missing_variable

agent sibling
  subscribe Trigger
  on Trigger
    say "sibling"

warden boss
  manages [crasher, sibling]
  on crash: restart, all
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system scope_all
  use
    c: crasher
    s: sibling
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_all_restart_advances_each_siblings_lineage() {
    let program = parse_program(SCOPE_ALL_SOURCE);
    let warden = warden_decl_for(&program, "boss");
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(warden, &program, mock_registry(), Some(tracer.clone()));
    runtime.spawn_all().await.expect("spawn agents");
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });

    wait_until("both first attempts started", || {
        started_count(&tracer, "crasher") >= 1 && started_count(&tracer, "sibling") >= 1
    })
    .await;
    let first_crasher = lineage(&tracer, "crasher")[0].0.clone();
    let first_sibling = lineage(&tracer, "sibling")[0].0.clone();

    signals
        .send(AgentSignal::Crash {
            agent_name: "crasher".to_string(),
        })
        .await
        .expect("send crash");
    wait_until("both scope-all replacements started", || {
        started_count(&tracer, "crasher") >= 2 && started_count(&tracer, "sibling") >= 2
    })
    .await;
    signals
        .send(AgentSignal::Shutdown)
        .await
        .expect("send shutdown");
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor task join");
    assert!(result.is_ok(), "supervisor returned an error: {result:?}");

    for (agent, first) in [("crasher", first_crasher), ("sibling", first_sibling)] {
        let l = lineage(&tracer, agent);
        assert_eq!(l.len(), 2, "{agent}: one scope-all restart: {l:?}");
        assert_eq!(l[0].1, 1, "{agent}: {l:?}");
        assert_eq!(l[0].2, None, "{agent}: {l:?}");
        assert_eq!(l[1].1, 2, "{agent}: {l:?}");
        assert_eq!(
            l[1].2.as_deref(),
            Some(first.as_str()),
            "{agent}: replacement must chain to its own predecessor: {l:?}"
        );
        assert_ne!(l[1].0, first, "{agent}: replacement reused instance id");
    }
    let actions = frames(&tracer, "ward_action");
    assert_eq!(
        actions.len(),
        1,
        "scope siblings added a warden event: {actions:?}"
    );
    assert_eq!(actions[0]["failure_type"], "Crash");
    assert_eq!(actions[0]["scope"], "All");
}

// ── Case 6: reconciliation scenarios ────────────────────────────────────────

#[tokio::test]
async fn summary_reconciles_outside_agent_only() {
    let tracer = Tracer::with_capture();
    let program = parse_program(
        r#"use
  llm.reason

fn main
  answer = reason "outside only probe"
  say answer
"#,
    );
    let executor =
        TaskExecutor::new(program, priced_registry(), Some(tracer.clone())).with_stdout_echo(false);
    executor.run().await.expect("outside reason run");

    let doc = assert_summary_reconciles(&tracer);
    assert!(doc["by_agent"].as_array().unwrap().is_empty(), "{doc}");
    assert_eq!(doc["outside_agent"]["llm_calls"], 1, "{doc}");
    assert!(
        doc["outside_agent"]["tokens_in"].as_u64().unwrap() > 0,
        "{doc}"
    );
    assert!(
        doc["outside_agent"]["tokens_out"].as_u64().unwrap() > 0,
        "{doc}"
    );
    assert!(
        doc["outside_agent"]["cost_usd"].as_f64().unwrap() > 0.0,
        "{doc}"
    );
    assert_eq!(doc["llm_calls"].as_u64(), Some(1), "{doc}");
}

#[tokio::test]
async fn summary_reconciles_agent_with_zero_calls() {
    let tracer = Tracer::with_capture();
    let program = parse_program(
        r#"agent worker
  on start
    say "hi"

fn main
  spawn worker as "w"
"#,
    );
    let executor =
        TaskExecutor::new(program, mock_registry(), Some(tracer.clone())).with_stdout_echo(false);
    executor.run().await.expect("zero-call agent run");

    let doc = assert_summary_reconciles(&tracer);
    let rows = doc["by_agent"].as_array().expect("by_agent rows");
    assert_eq!(rows.len(), 1, "{doc}");
    assert_eq!(rows[0]["agent"], "worker");
    assert_eq!(rows[0]["llm_calls"], 0);
    assert_eq!(rows[0]["tokens_in"], 0);
    assert_eq!(rows[0]["tokens_out"], 0);
    assert_eq!(rows[0]["cost_usd"], 0.0);
    assert_eq!(rows[0]["warden_events"], 0);
    assert_eq!(doc["llm_calls"].as_u64(), Some(0), "{doc}");
}

#[tokio::test]
async fn summary_reconciles_embedding_only() {
    let tracer = Tracer::with_capture();
    let program = parse_program(
        r#"use
  data.embed

fn main
  id = data.embed("embedding-only content")
  say id
"#,
    );
    let embedding: forge::llm::BoxedEmbeddingProvider = Arc::new(PricedEmbeddingProvider);
    let index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let executor = TaskExecutor::new(program, mock_registry(), Some(tracer.clone()))
        .with_embeddings(embedding, index)
        .with_stdout_echo(false);
    executor.run().await.expect("embedding-only run");

    let doc = assert_summary_reconciles(&tracer);
    assert!(doc["by_agent"].as_array().unwrap().is_empty(), "{doc}");
    assert_eq!(doc["outside_agent"]["llm_calls"], 1, "{doc}");
    assert!(
        doc["outside_agent"]["tokens_in"].as_u64().unwrap() > 0,
        "{doc}"
    );
    assert_eq!(doc["outside_agent"]["tokens_out"], 0, "{doc}");
    assert!(
        doc["outside_agent"]["cost_usd"].as_f64().unwrap() > 0.0,
        "{doc}"
    );
    assert!(
        doc["confidence"].is_null(),
        "embedding placeholder confidence must not be pooled: {doc}"
    );
    assert!(doc["outside_agent"]["confidence"].is_null(), "{doc}");
}

#[tokio::test]
async fn summary_reconciles_budget_crossing_run() {
    let tracer = Tracer::with_capture();
    let program = parse_program(
        r#"use
  llm.reason

agent worker
  on start
    answer = reason "budget crossing probe"
    say answer

system s
  use
    w: worker
"#,
    );
    let tracker = CostTracker::new(Some(0.0001), 100);
    let executor = TaskExecutor::new(program, priced_registry(), Some(tracer.clone()))
        .with_cost_tracker(tracker)
        .with_stdout_echo(false);
    let err = executor
        .run()
        .await
        .expect_err("the crossing call must fail the run");
    assert!(
        matches!(err, RuntimeError::BudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );

    let doc = assert_summary_reconciles(&tracer);
    let rows = doc["by_agent"].as_array().expect("by_agent rows");
    assert_eq!(rows.len(), 1, "{doc}");
    assert_eq!(rows[0]["agent"], "worker");
    assert_eq!(rows[0]["llm_calls"], 1);
    assert!(rows[0]["cost_usd"].as_f64().unwrap() > 0.0001, "{doc}");
    let budget_events = frames(&tracer, "budget_exceeded");
    assert_eq!(budget_events.len(), 1, "{budget_events:?}");
}

const FAILED_ATTEMPT_SOURCE: &str = r#"use
  llm.reason

event Trigger
  n: Number

agent worker
  subscribe Trigger
  on start
    answer = reason "failed attempt boot probe"
    say answer
  on Trigger
    say missing_variable

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system guarded
  use
    w: worker
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summary_reconciles_run_with_failed_attempt() {
    let program = parse_program(FAILED_ATTEMPT_SOURCE);
    let warden = warden_decl_for(&program, "boss");
    let tracer = Tracer::with_capture();
    let mut runtime = WardedRuntime::new(warden, &program, priced_registry(), Some(tracer.clone()));
    runtime.spawn_all().await.expect("spawn worker");
    let bus = runtime.event_bus().clone();
    let signals = runtime.signal_sender();
    let supervisor = tokio::spawn(async move { runtime.run().await });
    publish_event(&bus, "Trigger").await;

    wait_until("failed attempt and replacement both called the LLM", || {
        started_count(&tracer, "worker") >= 2 && frames(&tracer, "llm_response").len() >= 2
    })
    .await;
    signals
        .send(AgentSignal::Shutdown)
        .await
        .expect("send shutdown");
    let result = tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not return after shutdown")
        .expect("supervisor task join");
    assert!(result.is_ok(), "supervisor returned an error: {result:?}");

    let doc = assert_summary_reconciles(&tracer);
    let rows = doc["by_agent"].as_array().expect("by_agent rows");
    assert_eq!(rows.len(), 2, "{doc}");
    assert_eq!(rows[0]["agent"], "worker");
    assert_eq!(rows[0]["attempt"], 1);
    assert_eq!(rows[1]["agent"], "worker");
    assert_eq!(rows[1]["attempt"], 2);
    assert_eq!(rows[0]["llm_calls"], 1, "{doc}");
    assert_eq!(rows[1]["llm_calls"], 1, "{doc}");
    assert_eq!(rows[0]["warden_events"], 1, "{doc}");
    assert_eq!(rows[1]["warden_events"], 0, "{doc}");
    assert_eq!(doc["outside_agent"]["warden_events"], 0, "{doc}");
    assert_eq!(doc["warden_events"].as_u64(), Some(1), "{doc}");
}

// ── Case 7: pooled run confidence ───────────────────────────────────────────

#[tokio::test]
async fn run_confidence_pools_samples_across_agents() {
    struct MeasuredMock(MockProvider);

    #[async_trait]
    impl LLMProvider for MeasuredMock {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn capabilities(&self) -> &ProviderCapabilities {
            self.0.capabilities()
        }
        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            let mut resp = self.0.complete(request).await?;
            let confidence = if resp.content.contains("i think") {
                0.69
            } else {
                0.85
            };
            resp.confidence = forge::llm::AnswerConfidence::measured(confidence);
            Ok(resp)
        }
    }

    let mock = MockProvider::new("mock")
        .with_response("hedge", "i think unclear")
        .with_response("certain", "certain")
        .with_default("fallback");
    let providers = mock_registry_with(Arc::new(MeasuredMock(mock)));
    let tracer = Tracer::with_capture();
    let runtime = system_runtime(
        r#"use
  llm.reason

agent worker
  on start
    first = reason "hedge sample one"
    second = reason "hedge sample two"
    say first
    say second

agent outsider
  on start
    answer = reason "certain sample"
    say answer

system s
  use
    w: worker
    o: outsider
"#,
        providers,
        tracer.clone(),
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system should finish")
        .expect("system should succeed");

    let summary = RunSummary::collect(&tracer.stats().snapshot());
    let doc = serde_json::to_value(&summary).expect("serialize summary");
    let rows = doc["by_agent"].as_array().expect("by_agent rows");
    assert_eq!(rows.len(), 2, "{doc}");
    let worker = rows
        .iter()
        .find(|row| row["agent"] == "worker")
        .expect("worker row");
    let outsider = rows
        .iter()
        .find(|row| row["agent"] == "outsider")
        .expect("outsider row");
    assert_eq!(worker["llm_calls"], 2, "{doc}");
    assert_eq!(outsider["llm_calls"], 1, "{doc}");

    let worker_p50 = worker["confidence"]["p50"].as_f64().expect("worker p50");
    let outsider_p50 = outsider["confidence"]["p50"]
        .as_f64()
        .expect("outsider p50");
    assert!(
        worker_p50 < outsider_p50,
        "fixture must separate row confidences: {doc}"
    );
    let pooled_p50 = doc["confidence"]["p50"].as_f64().expect("run p50");
    let median_of_medians = (worker_p50 + outsider_p50) / 2.0;
    assert!(
        (pooled_p50 - worker_p50).abs() < 1e-6,
        "run confidence must be the pooled median ({worker_p50}), not {pooled_p50}: {doc}"
    );
    assert!(
        (pooled_p50 - median_of_medians).abs() > 0.01,
        "test must distinguish pooled median {pooled_p50} from median-of-medians {median_of_medians}: {doc}"
    );
    assert_eq!(
        doc["confidence"]["min"].as_f64(),
        Some(worker_p50),
        "run min is the pooled minimum: {doc}"
    );
}

// ── Case 8: no prompt text anywhere in the trace ────────────────────────────

const TRACE_MARKER: &str = "UNIQUE_TRACE_MARKER_684_NEVER_IN_TRACE";

#[tokio::test]
async fn prompt_skill_input_and_embedded_content_never_appear_in_trace() {
    let skill_dir = create_llm_skill("echo", &["Read"]);
    let providers = mock_registry_with(Arc::new(
        MockProvider::new("mock").with_default("ordinary response"),
    ));
    let tracer = Tracer::with_capture();
    let skill_executor = Arc::new(
        SkillExecutor::new(providers.clone(), skill_registry_for(&skill_dir))
            .with_tracer(Arc::new(tracer.clone())),
    );
    let embedding: forge::llm::BoxedEmbeddingProvider = Arc::new(PricedEmbeddingProvider);
    let index = Arc::new(tokio::sync::Mutex::new(VectorIndex::new(4, None).unwrap()));
    let source = format!(
        r#"use
  llm.reason
  skill.echo.invoke
  data.embed

fn main
  first = reason "{TRACE_MARKER} reason prompt"
  second = skill.echo.invoke("{TRACE_MARKER} skill input")
  id = data.embed("{TRACE_MARKER} embedded content")
  say "done"
"#
    );
    let executor = TaskExecutor::new(parse_program(&source), providers, Some(tracer.clone()))
        .with_skill_executor(skill_executor)
        .with_embeddings(embedding, index)
        .with_stdout_echo(false);
    executor.run().await.expect("program should run");

    let requests = frames(&tracer, "llm_request");
    let operations: HashSet<String> = requests
        .iter()
        .filter_map(|frame| frame["operation"].as_str().map(str::to_string))
        .collect();
    for operation in ["reason", "skill", "embed"] {
        assert!(
            operations.contains(operation),
            "missing {operation} request: {requests:?}"
        );
    }
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(frames(&tracer, "llm_response").len(), 3);

    let log = tracer.captured_log();
    assert!(!log.is_empty(), "trace must contain frames");
    for (event, frame) in &log {
        assert!(
            !frame.to_string().contains(TRACE_MARKER),
            "{event} leaked the marker into the trace: {frame}"
        );
    }
}

// ── Case 9: aborted shutdown and restored state frames carry identity ───────

#[tokio::test]
async fn aborted_process_shutdown_frame_carries_identity() {
    let (providers, entered_rx, _release_tx) = gated_registry();
    let tracer = Tracer::with_capture();
    let (decl, program) = parse_agent(
        r#"use
  llm.reason

agent blocked
  on start
    answer = reason "hold probe"
    say answer
"#,
    );
    let mut agent = AgentProcess::new(
        decl,
        None,
        providers,
        Some(tracer.clone()),
        program,
        None,
        None,
        None,
    );
    let identity = agent.identity().clone();
    let handle = tokio::spawn(async move { agent.run().await });
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("handler never reached the provider")
        .expect("entered channel");

    handle.abort();
    assert!(
        handle
            .await
            .expect_err("aborted task must be cancelled")
            .is_cancelled(),
        "agent task was not cancelled"
    );

    let shutdowns = frames(&tracer, "AgentShutdown");
    assert_eq!(shutdowns.len(), 1, "expected one shutdown: {shutdowns:?}");
    let shutdown = &shutdowns[0];
    assert_eq!(shutdown["agent"], "blocked");
    assert_eq!(shutdown["reason"], "aborted");
    assert_eq!(
        shutdown["instance_id"],
        identity.instance_id.to_string(),
        "aborted AgentShutdown must carry the process instance_id"
    );
    assert_eq!(shutdown["attempt"], identity.attempt);
    assert_eq!(shutdown["attempt"], 1);
    assert!(
        shutdown.get("previous_instance_id").is_none(),
        "first attempt must not carry previous_instance_id: {shutdown}"
    );
}

const RESUME_SYSTEM: &str = r#"event Init
  n: Number

states Phase
  waiting -> ready

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
    count: Number
  subscribe Init
  on start
    if lifecycle == ready
      retire

  on Init(n: Number)
    requires lifecycle == waiting on fail: give "already"
    memory.note = "saved"
    memory.count = memory.count + 1
    transition to ready
    retire

agent driver
  on start
    emit Init(n: 1)

system resume_system
  use
    w: worker
    d: driver
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_process_state_frame_carries_identity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_path = dir.path().join("store.redb");
    run_system_with_storage(RESUME_SYSTEM, &store_path, None)
        .await
        .expect("first run should persist state");

    let tracer = Tracer::with_capture();
    run_system_with_storage(RESUME_SYSTEM, &store_path, Some(tracer.clone()))
        .await
        .expect("second run should restore state");

    let started = frames(&tracer, "AgentStarted");
    let worker_started = started
        .iter()
        .find(|frame| frame["agent"] == "worker")
        .expect("worker AgentStarted");
    let restored = frames(&tracer, "agent_state_restored");
    assert_eq!(restored.len(), 1, "{restored:?}");
    let restored = &restored[0];
    assert_eq!(restored["agent"], "worker");
    assert_eq!(
        restored["instance_id"], worker_started["instance_id"],
        "agent_state_restored must carry the restoring process's instance_id"
    );
    assert_eq!(restored["attempt"], worker_started["attempt"]);
    assert_eq!(restored["attempt"], 1);
    assert!(
        restored.get("previous_instance_id").is_none(),
        "first attempt restore must not carry previous_instance_id: {restored}"
    );
    assert_eq!(restored["lifecycle_state"], "ready");
    assert_eq!(
        restored["memory_keys_restored"],
        serde_json::json!(["count", "note"])
    );
    let log = tracer.captured_log();
    let restored_pos = log
        .iter()
        .position(|(name, frame)| {
            name == "agent_state_restored" && frame["instance_id"] == worker_started["instance_id"]
        })
        .expect("agent_state_restored frame position");
    let started_pos = log
        .iter()
        .position(|(name, frame)| {
            name == "AgentStarted" && frame["instance_id"] == worker_started["instance_id"]
        })
        .expect("AgentStarted frame position");
    assert!(
        restored_pos < started_pos,
        "agent_state_restored must precede AgentStarted: {restored_pos} >= {started_pos}"
    );
}

// ── Case 10: real `reason` call site pairs request_id ───────────────────────

const REASON_SOURCE: &str = r#"use
  llm.reason

agent reasoner
  on start
    answer = reason "request response pairing probe"
    say answer

system pairing
  use
    r: reasoner
"#;

#[tokio::test]
async fn real_reason_call_site_pairs_request_and_response_by_request_id() {
    let tracer = Tracer::with_capture();
    let providers = mock_registry_with(Arc::new(
        MockProvider::new("mock").with_default("paired answer"),
    ));
    let executor = TaskExecutor::new(
        parse_program(REASON_SOURCE),
        providers,
        Some(tracer.clone()),
    )
    .with_stdout_echo(false);
    executor.run().await.expect("fixture should run");

    let requests = frames(&tracer, "llm_request");
    let responses = frames(&tracer, "llm_response");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(responses.len(), 1, "{responses:?}");
    let request = &requests[0];
    let response = &responses[0];
    assert_eq!(request["operation"], "reason");
    assert_eq!(response["operation"], "reason");
    let request_id = request["request_id"].as_str().expect("request_id");
    assert!(
        uuid::Uuid::parse_str(request_id).is_ok(),
        "request_id must be a UUID: {request_id}"
    );
    assert_eq!(
        response["request_id"], request["request_id"],
        "response must pair with its request by request_id"
    );
    assert_eq!(request["agent"], "reasoner");
    assert_eq!(response["agent"], request["agent"]);
    assert_eq!(response["instance_id"], request["instance_id"]);
    assert_eq!(response["attempt"], request["attempt"]);
    assert_eq!(request["attempt"], 1);

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot.by_agent[0].identity.agent, "reasoner");
    assert_eq!(
        snapshot.by_agent[0].identity.instance_id.to_string(),
        request["instance_id"]
    );
    assert_eq!(snapshot.by_agent[0].bucket.llm_calls, 1);
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}
