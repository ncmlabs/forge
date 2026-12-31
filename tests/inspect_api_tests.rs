// FORGE introspection API integration tests — issue #139

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::{AgentContext, TimerManager};
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::http_server::ForgeServer;
use forge::runtime::instance_registry::{
    InstanceRegistry, SharedInstanceRegistry, SharedProcessState,
};
use forge::runtime::memory::AgentMemory;
use forge::runtime::storage::ForgeStorage;
use forge::runtime::system::TopologySnapshot;
use forge::runtime::warded::{SharedWardenSnapshots, WardenSnapshot};

// ── Helpers ──────────────────────────────────────────────────────

fn mock_registry() -> Arc<ProviderRegistry> {
    let config = ForgeConfig::default_mock_config();
    Arc::new(ProviderRegistry::from_config(config).expect("mock registry should build"))
}

fn parse_and_build(source: &str) -> TaskExecutor {
    let program = forge::parser::parse(source).expect("parse failed");
    TaskExecutor::new(program, mock_registry(), None)
}

/// Minimal FORGE source with a dummy endpoint for the server to serve.
const MINIMAL_SOURCE: &str = r#"#! boundary: server

task greet
  needs name: Text
  gives Text
  do
    give "Hello, {name}!"

endpoint home(name: Text) -> Text
  result = greet(name)
  give result
"#;

/// Spawn a server with introspection handles wired up.
async fn spawn_inspect_server(
    registry: Option<SharedInstanceRegistry>,
    storage: Option<Arc<ForgeStorage>>,
    warden_snaps: Option<SharedWardenSnapshots>,
    topology: Option<TopologySnapshot>,
    event_bus: Option<forge::runtime::event_bus::SharedEventBus>,
) -> String {
    let executor = parse_and_build(MINIMAL_SOURCE);
    let mut server = ForgeServer::new(executor, None);

    if let Some(reg) = registry {
        server = server.with_instance_registry(reg);
    }
    if let Some(s) = storage {
        server = server.with_inspect_storage(s);
    }
    if let Some(ws) = warden_snaps {
        server = server.with_warden_snapshots(ws);
    }
    if let Some(t) = topology {
        server = server.with_topology(t);
    }
    if let Some(bus) = event_bus {
        server = server.with_event_bus(bus);
    }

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
    format!("http://127.0.0.1:{port}")
}

// ── /inspect/agents ────────────────────────────────────────────

#[tokio::test]
async fn inspect_agents_empty_without_registry() {
    let base = spawn_inspect_server(None, None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/agents"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn inspect_agents_with_populated_registry() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    {
        let mut guard = registry.write().await;
        guard.register("git_inspector", Some("inspector"));
        guard.register("analyst", None);
    }

    let base = spawn_inspect_server(Some(registry), None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/agents"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 2);

    // Check fields are present
    for agent in &body {
        assert!(agent.get("id").is_some());
        assert!(agent.get("name").is_some());
        assert!(agent.get("uptime_ms").is_some());
        assert_eq!(agent["status"], "running");
    }
}

#[tokio::test]
async fn inspect_agents_reports_ended_status() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let process_state = SharedProcessState::running();
    let id = {
        let mut guard = registry.write().await;
        guard.register_with_id_with_worktree_and_state(
            uuid::Uuid::new_v4(),
            "ended_agent",
            Some("ended_alias"),
            None,
            process_state.clone(),
        )
    };
    process_state.mark_ended();

    let base = spawn_inspect_server(Some(registry), None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/agents"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    let agent = body
        .iter()
        .find(|agent| agent["id"] == id.to_string())
        .expect("ended agent in list");
    assert_eq!(agent["status"], "ended");

    let resp = reqwest::get(format!("{base}/__forge/inspect/agents/{id}"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let detail: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(detail["status"], "ended");
}

// ── /inspect/agents/:id ────────────────────────────────────────

#[tokio::test]
async fn inspect_agent_not_found() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let base = spawn_inspect_server(Some(registry), None, None, None, None).await;

    let resp = reqwest::get(format!(
        "{base}/__forge/inspect/agents/00000000-0000-0000-0000-000000000000"
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn inspect_agent_invalid_uuid() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let base = spawn_inspect_server(Some(registry), None, None, None, None).await;

    let resp = reqwest::get(format!("{base}/__forge/inspect/agents/not-a-uuid"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn inspect_agent_by_id_returns_summary() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
    let id = {
        let mut guard = registry.write().await;
        guard.register("test_agent", Some("my_alias"))
    };

    let base = spawn_inspect_server(Some(registry), None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/agents/{id}"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "test_agent");
    assert_eq!(body["alias"], "my_alias");
    assert_eq!(body["status"], "running");
}

#[tokio::test]
async fn inspect_agent_deep_returns_memory_and_flags() {
    let registry: SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));

    // Build an AgentContext with memory fields
    let mut memory = AgentMemory::empty();
    memory.set(
        "scan_count",
        ConfidentValue::deterministic(Value::Number(5.0)),
    );
    memory.set(
        "last_health",
        ConfidentValue::deterministic(Value::Text("healthy".to_string())),
    );

    let ctx = AgentContext::new(memory, None, None, TimerManager::empty(), 3);
    let ctx_ref = Arc::new(Mutex::new(ctx));

    let id = {
        let mut guard = registry.write().await;
        guard.register_with_context("git_inspector", Some("inspector"), ctx_ref)
    };

    let base = spawn_inspect_server(Some(registry), None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/agents/{id}"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();

    // Verify agent metadata
    assert_eq!(body["name"], "git_inspector");
    assert_eq!(body["alias"], "inspector");
    assert_eq!(body["status"], "running");

    // Verify deep inspection: memory fields present
    assert!(body.get("memory").is_some(), "missing memory field");
    let mem = &body["memory"];
    assert!(
        mem.get("scan_count").is_some(),
        "missing scan_count in memory"
    );
    assert!(
        mem.get("last_health").is_some(),
        "missing last_health in memory"
    );

    // Verify stuck/hallucination flags
    assert_eq!(body["stuck"], false);
    assert_eq!(body["hallucinating"], false);

    // Verify event counts
    assert_eq!(body["event_count"], 0);
    assert_eq!(body["escalation_count"], 0);
}

// ── /inspect/topology ──────────────────────────────────────────

#[tokio::test]
async fn inspect_topology_empty() {
    let base = spawn_inspect_server(None, None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/topology"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body, serde_json::json!({}));
}

#[tokio::test]
async fn inspect_topology_with_snapshot() {
    let topo = TopologySnapshot {
        system_name: "test_system".to_string(),
        bindings: vec![
            ("inspector".to_string(), "git_inspector".to_string()),
            ("analyst".to_string(), "code_analyst".to_string()),
        ],
        wiring: vec![vec!["inspector".to_string(), "analyst".to_string()]],
    };

    let bus = EventBus::new_shared(None);
    {
        let mut guard = bus.write().await;
        let _rx = guard.subscribe("ScanComplete", "analyst", None);
        guard.add_route("git_inspector", "code_analyst");
    }

    let base = spawn_inspect_server(None, None, None, Some(topo), Some(bus)).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/topology"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["system_name"], "test_system");
    assert_eq!(body["bindings"].as_array().unwrap().len(), 2);
    assert_eq!(body["wiring"].as_array().unwrap().len(), 1);
    assert_eq!(body["subscribers"].as_array().unwrap().len(), 1);
    assert_eq!(body["subscribers"][0]["event"], "ScanComplete");
    assert_eq!(body["routes"]["git_inspector"][0], "code_analyst");
}

// ── /inspect/wardens ───────────────────────────────────────────

#[tokio::test]
async fn inspect_wardens_empty() {
    let base = spawn_inspect_server(None, None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/wardens"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn inspect_wardens_with_snapshot() {
    let snaps: SharedWardenSnapshots = Arc::new(tokio::sync::RwLock::new(vec![WardenSnapshot {
        name: "repo_warden".to_string(),
        managed_agents: vec!["inspector".to_string(), "analyst".to_string()],
        degraded_agents: vec![],
        retry_counts: {
            let mut m = HashMap::new();
            m.insert("inspector:Stuck".to_string(), 2);
            m
        },
        circuit_breaker_tripped: false,
    }]));

    let base = spawn_inspect_server(None, None, Some(snaps), None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/wardens"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 1);
    assert_eq!(body[0]["name"], "repo_warden");
    assert_eq!(body[0]["managed_agents"].as_array().unwrap().len(), 2);
    assert_eq!(body[0]["retry_counts"]["inspector:Stuck"], 2);
    assert_eq!(body[0]["circuit_breaker_tripped"], false);
}

// ── /inspect/storage ───────────────────────────────────────────

#[tokio::test]
async fn inspect_storage_empty() {
    let base = spawn_inspect_server(None, None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/storage"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn inspect_storage_lists_keys_with_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("test.redb")).unwrap());
    storage.store("health:label", "healthy").unwrap();
    storage
        .store("agent:inspector:memory", r#"{"scan_count":5}"#)
        .unwrap();

    let base = spawn_inspect_server(None, Some(storage), None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/storage"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 2);

    // Check structure
    for entry in &body {
        assert!(entry.get("key").is_some());
        assert!(entry.get("size_bytes").is_some());
    }
}

#[tokio::test]
async fn inspect_storage_with_prefix_filter() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("test.redb")).unwrap());
    storage.store("health:label", "healthy").unwrap();
    storage
        .store("agent:inspector:memory", r#"{"scan_count":5}"#)
        .unwrap();
    storage
        .store("agent:analyst:memory", r#"{"insight_count":3}"#)
        .unwrap();

    let base = spawn_inspect_server(None, Some(storage), None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/storage?prefix=agent:"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Vec<serde_json::Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 2);
    for entry in &body {
        assert!(entry["key"].as_str().unwrap().starts_with("agent:"));
    }
}

// ── /inspect/mastery (#304 T5.3) ───────────────────────────────

#[tokio::test]
async fn inspect_mastery_empty_when_not_wired() {
    let base = spawn_inspect_server(None, None, None, None, None).await;
    let resp = reqwest::get(format!("{base}/__forge/inspect/mastery"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["specialists"].as_array().unwrap().len() == 5);
    assert!(body["projects"].as_array().unwrap().is_empty());
    assert!(body["mastery"].as_object().unwrap().is_empty());
    assert_eq!(body["tasks"]["total_tasks"].as_u64(), Some(0));
}

#[tokio::test]
async fn inspect_mastery_surfaces_aggregator_and_knowledge() {
    use forge::runtime::knowledge_store::KnowledgeStore;
    use forge::runtime::task_history_aggregator::TaskHistoryAggregator;

    // Seed a knowledge store with two SWARM-MASTERY snapshots for the same
    // (specialist, project): a novice->apprentice transition and the
    // baseline novice entry.
    let kdir = tempfile::tempdir().unwrap();
    let kpath = kdir.path().join("knowledge.json");
    let mut ks = KnowledgeStore::new(kpath.to_str().unwrap(), Some(100), None).unwrap();
    ks.learn_direct(
        "SWARM-MASTERY specialist:planner project:forge-playground level:novice score:50 clean:1 regress:0 total:1 last_task:T1",
        Some("mastery-planner-forge-playground"),
        Some(1.0),
    )
    .unwrap();
    ks.learn_direct(
        "SWARM-MASTERY specialist:planner project:forge-playground level:apprentice score:55 clean:2 regress:0 total:2 last_task:T2",
        Some("mastery-planner-forge-playground"),
        Some(1.0),
    )
    .unwrap();
    let shared_ks: forge::runtime::knowledge_store::SharedKnowledgeStore = Arc::new(Mutex::new(ks));

    // Seed the aggregator with two completed tasks whose review_rounds are
    // decreasing — i.e. the proof-point shape (10th task < 1st).
    let aggregator = Arc::new(tokio::sync::RwLock::new(TaskHistoryAggregator::new(100)));
    {
        let mut a = aggregator.write().await;
        a.record_from_payload(&mk_task_completed("forge-playground", "T1", 3.0));
        a.record_from_payload(&mk_task_completed("forge-playground", "T2", 1.0));
    }

    let executor = parse_and_build(MINIMAL_SOURCE);
    let mut server = ForgeServer::new(executor, None);
    server = server
        .with_mastery_knowledge_store(shared_ks)
        .with_task_history_aggregator(aggregator);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        server.run_on_listener(listener).await.unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let base = format!("http://127.0.0.1:{port}");

    let resp = reqwest::get(format!("{base}/__forge/inspect/mastery"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();

    // Specialists are the canonical 5.
    assert_eq!(body["specialists"].as_array().unwrap().len(), 5);
    // Projects merge: knowledge store contributes "forge-playground", aggregator too.
    let projects: Vec<String> = body["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(projects.contains(&"forge-playground".to_string()));

    // Mastery tuple reflects the latest (apprentice) snapshot.
    let tuple = &body["mastery"]["planner::forge-playground"];
    assert_eq!(tuple["current_level"].as_str(), Some("apprentice"));
    assert_eq!(tuple["current_score"].as_f64(), Some(55.0));
    assert_eq!(tuple["total"].as_u64(), Some(2));
    assert_eq!(tuple["transitions"].as_array().unwrap().len(), 2);

    // Tasks series carries the review_rounds trend.
    let tasks = &body["tasks"]["tasks_by_project"]["forge-playground"];
    assert_eq!(tasks.as_array().unwrap().len(), 2);
    assert_eq!(tasks[0]["task_id"].as_str(), Some("T1"));
    assert_eq!(tasks[0]["review_rounds"].as_u64(), Some(3));
    assert_eq!(tasks[1]["task_id"].as_str(), Some("T2"));
    assert_eq!(tasks[1]["review_rounds"].as_u64(), Some(1));
    assert_eq!(body["tasks"]["total_tasks"].as_u64(), Some(2));
}

// ── /inspect/schedules (issue #336) ─────────────────────────────

const SCHEDULE_SOURCE: &str = r#"#! boundary: server

event SlackMessage
  thread_id: Text

event SlackReply
  thread_id: Text

agent sensei
  memory persistent
    thread_id: Text
  schedule mastery_review
    when: daily at "09:00"
    mode: spawn
    prompt: "review"
  correlate on SlackMessage.thread_id
    mode: wake
    emit: SlackReply
  on SlackReply
    say "replied"
  on start
    say "ready"

endpoint hello() -> Text
  give "hi"
"#;

async fn spawn_schedule_inspect_server(storage: Arc<ForgeStorage>) -> String {
    let program = forge::parser::parse(SCHEDULE_SOURCE).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None);
    let mut server = ForgeServer::new(executor, None).with_inspect_storage(storage);
    let mut secrets = HashMap::new();
    secrets.insert("hello".to_string(), "test-secret".to_string());
    server = server.with_webhook_secrets(secrets);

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
    format!("http://127.0.0.1:{port}")
}

#[tokio::test]
async fn inspect_schedules_declared_but_unfired() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("s.redb")).unwrap());
    let base = spawn_schedule_inspect_server(storage).await;

    let body: serde_json::Value = reqwest::get(format!("{base}/__forge/inspect/schedules"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let schedules = body["schedules"].as_array().unwrap();
    assert_eq!(schedules.len(), 1);
    assert_eq!(schedules[0]["agent"], "sensei");
    assert_eq!(schedules[0]["schedule"], "mastery_review");
    assert_eq!(schedules[0]["last_status"], "not_registered");
    assert!(schedules[0]["next_run_at_ms"].is_null());
    assert_eq!(schedules[0]["declaration"]["mode"], "spawn");
    assert_eq!(schedules[0]["declaration"]["when"], "daily 09:00");

    let webhooks = body["webhooks"].as_array().unwrap();
    assert_eq!(webhooks.len(), 1);
    assert_eq!(webhooks[0]["endpoint"], "hello");
    assert_eq!(webhooks[0]["signed"], serde_json::json!(true));

    let corr_decl = body["correlations_declared"].as_array().unwrap();
    assert_eq!(corr_decl.len(), 1);
    assert_eq!(corr_decl[0]["agent"], "sensei");
    assert_eq!(corr_decl[0]["field"], "thread_id");
    assert_eq!(corr_decl[0]["event_type"], "SlackMessage");
    assert_eq!(corr_decl[0]["mode"], "wake");
}

#[tokio::test]
async fn inspect_schedules_merges_live_state() {
    use forge::runtime::storage::{ScheduleState, ScheduleStatus};
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("s.redb")).unwrap());

    // Seed a live state row — the schedule has fired once and errored twice.
    let mut state = ScheduleState::fresh(1_700_000_000_000);
    state.last_run_at_ms = Some(1_699_999_000_000);
    state.last_status = ScheduleStatus::Error;
    state.consecutive_errors = 2;
    storage
        .upsert_schedule_state("sensei", "mastery_review", &state)
        .unwrap();
    // And a correlation row for the live count surface.
    storage
        .upsert_correlation("sensei", "thread_id", "T9", "alias-9")
        .unwrap();

    let base = spawn_schedule_inspect_server(storage).await;
    let body: serde_json::Value = reqwest::get(format!("{base}/__forge/inspect/schedules"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let schedules = body["schedules"].as_array().unwrap();
    assert_eq!(schedules.len(), 1);
    assert_eq!(schedules[0]["last_status"], "error");
    assert_eq!(schedules[0]["consecutive_errors"], 2);
    assert_eq!(schedules[0]["next_run_at_ms"], 1_700_000_000_000_u64);
    assert_eq!(schedules[0]["last_run_at_ms"], 1_699_999_000_000_u64);

    let corr_live = body["correlations_live"].as_array().unwrap();
    assert_eq!(corr_live.len(), 1);
    assert_eq!(corr_live[0]["agent"], "sensei");
    assert_eq!(corr_live[0]["field"], "thread_id");
    assert_eq!(corr_live[0]["value_count"], 1);
}

#[tokio::test]
async fn inspect_schedules_never_exposes_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("s.redb")).unwrap());
    let base = spawn_schedule_inspect_server(storage).await;

    let text = reqwest::get(format!("{base}/__forge/inspect/schedules"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !text.contains("test-secret"),
        "response must not leak the HMAC secret"
    );
}

// WakeService persists state under the `system` alias (e.g. `probe` in
// `use probe: cadence_probe`), but the schedule declaration lives on
// `AgentDecl.name`. The endpoint must union them via the system bindings
// so each schedule shows up exactly once with both the declaration and
// the live state populated. Regression guard from e2e smoke (#336).
const ALIAS_SCHEDULE_SOURCE: &str = r#"#! boundary: server

agent cadence_probe
  memory persistent
    tick_count: Number
  schedule mastery_review
    when: every 30s
    mode: spawn
    prompt: "tick"
  on start
    say "ready"

system cadence_smoke
  use
    probe: cadence_probe

endpoint health() -> Text
  give "ok"
"#;

#[tokio::test]
async fn inspect_schedules_unions_system_alias_with_declaration() {
    use forge::runtime::storage::{ScheduleState, ScheduleStatus};

    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(ForgeStorage::open(&dir.path().join("s.redb")).unwrap());

    // WakeService keys state by the alias, not the agent name.
    let mut state = ScheduleState::fresh(1_700_000_000_000);
    state.last_run_at_ms = Some(1_699_999_000_000);
    state.last_status = ScheduleStatus::Success;
    storage
        .upsert_schedule_state("probe", "mastery_review", &state)
        .unwrap();

    let program = forge::parser::parse(ALIAS_SCHEDULE_SOURCE).expect("parse failed");
    let executor = TaskExecutor::new(program, mock_registry(), None);
    let server =
        forge::runtime::http_server::ForgeServer::new(executor, None).with_inspect_storage(storage);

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

    let body: serde_json::Value =
        reqwest::get(format!("http://127.0.0.1:{port}/__forge/inspect/schedules"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

    let schedules = body["schedules"].as_array().unwrap();
    assert_eq!(
        schedules.len(),
        1,
        "alias and agent name must merge into a single row, got {}: {:#?}",
        schedules.len(),
        schedules
    );
    assert_eq!(schedules[0]["agent"], "probe");
    assert_eq!(schedules[0]["schedule"], "mastery_review");
    assert_eq!(schedules[0]["last_status"], "success");
    assert_eq!(schedules[0]["declaration"]["mode"], "spawn");
    assert!(schedules[0]["declaration"]["when"]
        .as_str()
        .unwrap()
        .contains("30"));
}

fn mk_task_completed(
    repo: &str,
    task_id: &str,
    review_rounds: f64,
) -> forge::runtime::event_bus::EventPayload {
    let det = |v: Value| ConfidentValue::deterministic(v);
    let mut fields = HashMap::new();
    fields.insert("task_id".to_string(), det(Value::Text(task_id.to_string())));
    fields.insert("repo".to_string(), det(Value::Text(repo.to_string())));
    fields.insert(
        "outcome".to_string(),
        det(Value::Text("merged".to_string())),
    );
    fields.insert("ci_passed_first_try".to_string(), det(Value::Bool(true)));
    fields.insert(
        "review_rounds".to_string(),
        det(Value::Number(review_rounds)),
    );
    fields.insert("time_to_merge".to_string(), det(Value::Number(1800.0)));
    fields.insert("reverted_within_7d".to_string(), det(Value::Bool(false)));
    forge::runtime::event_bus::EventPayload {
        event_name: "TaskCompleted".to_string(),
        args: vec![],
        source_agent: "release_manager".to_string(),
        fields,
    }
}
