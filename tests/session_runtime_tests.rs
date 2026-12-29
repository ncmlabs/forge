use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use forge::ast::TopLevel;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::agent::{AgentProcess, AgentSignal};
use forge::runtime::event_bus::EventBus;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::session_manager::{
    default_session_dir, NoopSessionController, SessionConfig, SessionDriver, SessionDriverEvent,
    SessionEvent, SessionListener, SessionManager, SessionRuntimeHandle, SessionState,
};
use forge::runtime::verification::{
    Claim, ClaimKind, Contradiction, ContradictionSeverity, Evidence, EvidenceKind,
    EvidencePolarity,
};
use forge::runtime::verification_engine::{
    StageResult, Validator, VerificationContext, VerificationEngine,
};
use forge::runtime::warded::WardedRuntime;
use forge::runtime::{confidence::ConfidentValue, confidence::Value};
use forge::tracer::{AgentIdentity, Tracer};
use forge::types::ConfidenceSource;

fn mock_registry() -> Arc<ProviderRegistry> {
    let mock = MockProvider::new("mock").with_default("mock");
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn parse_source(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).unwrap_or_else(|e| panic!("parse failed: {:?}", e))
}

fn text_value(s: &str) -> ConfidentValue {
    ConfidentValue::from_skill(Value::Text(s.to_string()), 0.84)
}

/// An AgentResult record: the verification result is injected into its
/// `metadata`, so the driver's completion can carry a contradiction.
fn agent_result_value() -> ConfidentValue {
    ConfidentValue::from_agent_result(
        [
            ("plan".to_string(), text_value("review completed")),
            (
                "confidence".to_string(),
                ConfidentValue::deterministic(Value::Number(0.9)),
            ),
            (
                "cost_usd".to_string(),
                ConfidentValue::deterministic(Value::Number(0.0)),
            ),
        ]
        .into_iter()
        .collect(),
    )
}

struct ScriptedDriver {
    events: Vec<SessionDriverEvent>,
}

#[async_trait]
impl SessionDriver for ScriptedDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for event in self.events.clone() {
            tx.send(event).unwrap();
        }
        drop(tx);
        Ok(SessionRuntimeHandle {
            external_session_id: Some("external-1".to_string()),
            process_id: Some(42),
            events: rx,
            controller: Arc::new(NoopSessionController),
        })
    }

    async fn resume(&self, _state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        Ok(None)
    }
}

#[tokio::test]
async fn session_expression_emits_progress_and_completion_hooks() {
    let src = r#"
task review
  gives Text
  do
    result = session "code-review" agent "fake" prompt "check this" on progress -> emit ReviewUpdate(it) on complete -> emit ReviewDone(it)
    give result

fn main
  say review()
"#;
    let program = parse_source(src);
    let tracer = Tracer::with_capture();
    let bus = EventBus::new_shared(None);
    let mut review_update_rx = bus
        .write()
        .await
        .subscribe("ReviewUpdate", "listener-a", None);
    let mut review_done_rx = bus
        .write()
        .await
        .subscribe("ReviewDone", "listener-b", None);

    let temp = tempfile::tempdir().unwrap();
    let session_mgr = Arc::new(
        SessionManager::new(default_session_dir(temp.path())).with_tracer(Some(tracer.clone())),
    );
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![
                SessionDriverEvent::Progress {
                    payload: text_value("working"),
                    cost_delta_usd: 0.4,
                },
                SessionDriverEvent::Completed {
                    result: text_value("final answer"),
                },
            ],
        }),
    );

    let executor = TaskExecutor::new(program, mock_registry(), Some(tracer.clone()))
        .with_event_bus(bus.clone())
        .with_session_manager(session_mgr);
    executor.run().await.unwrap();

    let outputs = executor.outputs();
    assert!(
        outputs.iter().any(|line| line.contains("final answer")),
        "expected final session text in output, got: {:?}",
        outputs
    );

    let progress = tokio::time::timeout(std::time::Duration::from_secs(2), review_update_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(progress.args[0].value.to_string(), "working");

    let done = tokio::time::timeout(std::time::Duration::from_secs(2), review_done_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.args[0].value.to_string(), "final answer");

    let events = tracer.captured_events();
    assert!(events.contains(&"session_spawned".to_string()));
    assert!(events.contains(&"session_progress".to_string()));
    assert!(events.contains(&"session_completed".to_string()));
}

#[tokio::test]
async fn session_expression_coerces_to_agent_result() {
    let src = r#"
task review
  gives AgentResult
  do
    result = session "code-review" agent "fake" prompt "check this" gives AgentResult
    give result

fn main
  result = review()
  say result.plan
  say "{result.cost_usd}"
"#;
    let program = parse_source(src);
    let temp = tempfile::tempdir().unwrap();
    let session_mgr = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: ConfidentValue::from_agent_result(
                    [
                        (
                            "plan".to_string(),
                            ConfidentValue::from_skill(
                                Value::Text("review completed".to_string()),
                                0.9,
                            ),
                        ),
                        (
                            "confidence".to_string(),
                            ConfidentValue::deterministic(Value::Number(0.9)),
                        ),
                        (
                            "cost_usd".to_string(),
                            ConfidentValue::deterministic(Value::Number(0.0)),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
            }],
        }),
    );

    let executor =
        TaskExecutor::new(program, mock_registry(), None).with_session_manager(session_mgr);
    executor.run().await.unwrap();

    let outputs = executor.outputs();
    assert!(
        outputs.iter().any(|line| line.contains("review completed")),
        "expected AgentResult plan in output, got: {:?}",
        outputs
    );
    assert!(
        outputs.iter().any(|line| line.contains("0")),
        "expected AgentResult cost output, got: {:?}",
        outputs
    );
}

// ── Issue #192: enriched events ────────────────────────────────────────────

#[tokio::test]
async fn progress_event_carries_timestamp_and_message() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
    let listener: SessionListener = Arc::new(move |event| {
        let _ = tx.send(event);
    });

    let temp = tempfile::tempdir().unwrap();
    let session_mgr = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![
                SessionDriverEvent::Progress {
                    payload: text_value("step 1 complete"),
                    cost_delta_usd: 0.1,
                },
                SessionDriverEvent::Completed {
                    result: text_value("done"),
                },
            ],
        }),
    );

    let _lid = session_mgr.add_listener(listener);
    let config = SessionConfig::new("test", "fake");
    let _ = session_mgr.run_to_completion(config, vec![]).await;

    let mut rx = rx;
    let mut found_progress = false;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Progress {
            timestamp, message, ..
        } = event
        {
            // timestamp should be recent (within last 10 seconds)
            let age = chrono::Utc::now() - timestamp;
            assert!(age.num_seconds() < 10, "timestamp too old: {:?}", timestamp);
            assert_eq!(message, Some("step 1 complete".to_string()));
            found_progress = true;
        }
    }
    assert!(found_progress, "expected at least one Progress event");
}

#[tokio::test]
async fn completion_event_carries_duration_and_final_status() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
    let listener: SessionListener = Arc::new(move |event| {
        let _ = tx.send(event);
    });

    let temp = tempfile::tempdir().unwrap();
    let session_mgr = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: text_value("all done"),
            }],
        }),
    );

    let _lid = session_mgr.add_listener(listener);
    let config = SessionConfig::new("test", "fake");
    let _ = session_mgr.run_to_completion(config, vec![]).await;

    let mut rx = rx;
    let mut found_completed = false;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::Completed {
            duration_secs,
            final_status,
            ..
        } = event
        {
            assert!(
                duration_secs >= 0.0,
                "expected non-negative duration, got {}",
                duration_secs
            );
            assert_eq!(
                final_status,
                forge::runtime::session_manager::SessionStatus::Done
            );
            found_completed = true;
        }
    }
    assert!(found_completed, "expected a Completed event");
}

// ── Issue #192: EventBus integration ───────────────────────────────────────

#[tokio::test]
async fn session_manager_publishes_progress_to_event_bus() {
    let bus = EventBus::new_shared(None);
    let mut progress_rx = bus
        .write()
        .await
        .subscribe("session.progress", "test-listener", None);
    let mut complete_rx = bus
        .write()
        .await
        .subscribe("session.complete", "test-listener", None);

    let temp = tempfile::tempdir().unwrap();
    let session_mgr =
        Arc::new(SessionManager::new(default_session_dir(temp.path())).with_event_bus(bus.clone()));
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![
                SessionDriverEvent::Progress {
                    payload: text_value("working on it"),
                    cost_delta_usd: 0.2,
                },
                SessionDriverEvent::Completed {
                    result: text_value("finished"),
                },
            ],
        }),
    );

    let config = SessionConfig::new("bus-test", "fake");
    let _ = session_mgr.run_to_completion(config, vec![]).await;

    // Verify progress event arrived on EventBus
    let progress = tokio::time::timeout(Duration::from_secs(2), progress_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(progress.event_name, "session.progress");
    assert_eq!(progress.source_agent, "session_manager");
    assert!(progress.fields.contains_key("session_id"));
    assert!(progress.fields.contains_key("timestamp"));

    // Verify completion event arrived on EventBus
    let complete = tokio::time::timeout(Duration::from_secs(2), complete_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(complete.event_name, "session.complete");
    assert!(complete.fields.contains_key("duration_secs"));
    assert!(complete.fields.contains_key("final_status"));
}

// ── Issue #192: polling ────────────────────────────────────────────────────

/// A driver that delays completion so we can observe poll events.
struct DelayedDriver {
    delay_ms: u64,
}

#[async_trait]
impl SessionDriver for DelayedDriver {
    async fn start(
        &self,
        _session_id: &str,
        _config: &SessionConfig,
    ) -> Result<SessionRuntimeHandle, String> {
        let delay_ms = self.delay_ms;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let _ = tx.send(SessionDriverEvent::Completed {
                result: ConfidentValue::deterministic(Value::Text("delayed done".to_string())),
            });
        });
        Ok(SessionRuntimeHandle {
            external_session_id: None,
            process_id: None,
            events: rx,
            controller: Arc::new(NoopSessionController),
        })
    }

    async fn resume(&self, _state: &SessionState) -> Result<Option<SessionRuntimeHandle>, String> {
        Ok(None)
    }
}

#[tokio::test]
async fn polling_emits_session_poll_events() {
    let bus = EventBus::new_shared(None);
    let mut poll_rx = bus
        .write()
        .await
        .subscribe("session.poll", "poll-listener", None);

    let temp = tempfile::tempdir().unwrap();
    let session_mgr =
        Arc::new(SessionManager::new(default_session_dir(temp.path())).with_event_bus(bus.clone()));
    session_mgr.register_driver("slow", Arc::new(DelayedDriver { delay_ms: 500 }));

    // Start polling at 50ms interval
    let _poll_handle = session_mgr.start_polling(Duration::from_millis(50));

    // Spawn a session that takes 500ms
    let config = SessionConfig::new("poll-test", "slow");
    let mgr_clone = session_mgr.clone();
    let session_handle =
        tokio::spawn(async move { mgr_clone.run_to_completion(config, vec![]).await });

    // Wait for at least one poll event
    let poll_event = tokio::time::timeout(Duration::from_secs(2), poll_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(poll_event.event_name, "session.poll");
    assert!(poll_event.fields.contains_key("session_id"));
    assert!(poll_event.fields.contains_key("status"));
    assert!(poll_event.fields.contains_key("cost_usd"));

    // Stop polling and wait for session to finish
    session_mgr.stop_polling();
    let _ = session_handle.await.unwrap();
}

// ── Issue #192: session.status() ───────────────────────────────────────────

#[tokio::test]
async fn session_status_returns_record_with_fields() {
    let src = r#"
task check
  gives Text
  do
    result = session "status-test" agent "fake" prompt "go"
    give result

fn main
  say check()
"#;
    let program = parse_source(src);
    let temp = tempfile::tempdir().unwrap();
    let session_mgr = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: text_value("done"),
            }],
        }),
    );

    let executor =
        TaskExecutor::new(program, mock_registry(), None).with_session_manager(session_mgr.clone());
    executor.run().await.unwrap();

    // After session completes, query status directly on the manager
    let sessions: Vec<_> = {
        // Find the session ID from persisted state
        let session_dir = default_session_dir(temp.path());
        std::fs::read_dir(&session_dir)
            .unwrap()
            .filter_map(|e| {
                let e = e.ok()?;
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".json") {
                    Some(name.trim_end_matches(".json").to_string())
                } else {
                    None
                }
            })
            .collect()
    };
    assert!(
        !sessions.is_empty(),
        "expected at least one persisted session"
    );

    let state = session_mgr.session_state(&sessions[0]).unwrap();
    assert_eq!(state.status.as_str(), "done");
    assert!(state.cost_usd >= 0.0);
}

#[tokio::test]
async fn session_status_expression_in_forge_code() {
    // Test that session.status("nonexistent") returns a fallback text
    let src = r#"
fn main
  status = session.status("no-such-session")
  say status
"#;
    let program = parse_source(src);
    let temp = tempfile::tempdir().unwrap();
    let session_mgr = Arc::new(SessionManager::new(default_session_dir(temp.path())));

    let executor =
        TaskExecutor::new(program, mock_registry(), None).with_session_manager(session_mgr);
    executor.run().await.unwrap();

    let outputs = executor.outputs();
    assert!(
        outputs.iter().any(|line| line.contains("unknown session")),
        "expected 'unknown session' fallback, got: {:?}",
        outputs
    );
}

// ── Issue #679: failure signals carry their origin instance ────────────────

/// A verification stage that always reports one high-severity contradiction,
/// so a completed session emits its warden signal. `coding_session()` would
/// instead validate from the process working directory (and run `cargo check`
/// in this repository), which the assertions here do not need.
struct AlwaysContradicted;

#[async_trait]
impl Validator for AlwaysContradicted {
    fn name(&self) -> &str {
        "always-contradicted"
    }

    async fn validate(&self, _ctx: &VerificationContext) -> StageResult {
        StageResult {
            evidence: Vec::new(),
            contradictions: vec![Contradiction {
                claim: Claim {
                    kind: ClaimKind::FilesChanged,
                    description: "the claimed files were not found".to_string(),
                    confidence: 0.9,
                    source: ConfidenceSource::Derived(0.9),
                },
                evidence: Evidence {
                    kind: EvidenceKind::FileExists,
                    description: "nonexistent_file.rs is missing".to_string(),
                    polarity: EvidencePolarity::Contradicts,
                    confidence: 0.9,
                },
                severity: ContradictionSeverity::High,
            }],
            fatal: false,
        }
    }
}

fn contradicted_engine() -> VerificationEngine {
    let mut engine = VerificationEngine::new();
    engine.add(Box::new(AlwaysContradicted));
    engine
}

fn contradicted_session_manager(dir: &std::path::Path) -> Arc<SessionManager> {
    Arc::new(
        SessionManager::new(default_session_dir(dir))
            .with_verification_engine(contradicted_engine()),
    )
}

/// The executor that evaluates a `session` expression inside an agent handler
/// holds that agent's scoped tracer, so the session's warden signal must name
/// the agent and carry its instance — not the adapter.
#[tokio::test]
async fn session_evaluated_by_executor_with_scoped_tracer_names_its_owner_as_origin() {
    let src = r#"
fn main
  result = session "code-review" agent "fake" prompt "check this" gives AgentResult
  say result.plan
"#;
    let program = parse_source(src);
    let temp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentSignal>(8);
    let session_mgr = contradicted_session_manager(temp.path());
    session_mgr.set_warden_signal(tx);
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: agent_result_value(),
            }],
        }),
    );

    let owner = AgentIdentity::new("worker");
    let tracer = Tracer::with_capture().scoped(owner.clone());
    let executor =
        TaskExecutor::new(program, mock_registry(), Some(tracer)).with_session_manager(session_mgr);
    executor.run().await.unwrap();

    let signal = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for the session's warden signal")
        .expect("channel closed");
    match signal {
        AgentSignal::From { origin, signal } => {
            assert_eq!(
                origin, owner.instance_id,
                "the session signal did not carry its owner's instance"
            );
            match *signal {
                AgentSignal::Contradiction { agent_name, .. } => assert_eq!(
                    agent_name, "worker",
                    "the session signal named the adapter, not the owning agent"
                ),
                other => panic!("expected a contradiction, got {other:?}"),
            }
        }
        other => panic!("expected an origin-tagged signal, got {other:?}"),
    }
}

/// Without a scoped tracer there is no owner: the session keeps naming the
/// adapter and sends its signal unwrapped, as before.
#[tokio::test]
async fn session_without_an_owner_keeps_its_unwrapped_signal() {
    let src = r#"
fn main
  result = session "code-review" agent "fake" prompt "check this" gives AgentResult
  say result.plan
"#;
    let program = parse_source(src);
    let temp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentSignal>(8);
    let session_mgr = contradicted_session_manager(temp.path());
    session_mgr.set_warden_signal(tx);
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: agent_result_value(),
            }],
        }),
    );

    let executor =
        TaskExecutor::new(program, mock_registry(), None).with_session_manager(session_mgr);
    executor.run().await.unwrap();

    let signal = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for the session's warden signal")
        .expect("channel closed");
    match signal {
        AgentSignal::Contradiction { agent_name, .. } => assert_eq!(agent_name, "fake"),
        other => panic!("expected an unwrapped contradiction, got {other:?}"),
    }
}

/// A session whose owning instance was replaced finishes later and must act on
/// nothing: the signal is queued, the supervisor drops it, and the replacement
/// keeps running with an untouched warden history.
#[tokio::test]
async fn session_completed_after_its_owner_was_replaced_acts_on_nothing() {
    let fixture = session_warden_fixture().await;

    // The owner this session names was already replaced: its instance id is not
    // the live one under "worker".
    let replaced = AgentIdentity::new("worker");
    let live = fixture.live_instance_id().await;
    assert_ne!(
        replaced.instance_id, live,
        "fixture: the replaced owner must differ from the live instance"
    );
    let config = SessionConfig::new("late-review", "fake");
    let state = fixture
        .sessions
        .run_to_completion_owned(config, vec![], Some(replaced))
        .await
        .expect("session completes");
    assert_eq!(state.status.as_str(), "done");
    assert!(
        state.contradiction_summary.is_some(),
        "fixture: the session must have produced its contradiction signal"
    );

    // Shutdown is queued behind the session's signal, so the supervisor
    // returning proves that signal was handled — and dropped.
    fixture.signals.send(AgentSignal::Shutdown).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), fixture.warden)
        .await
        .expect("the warden did not return")
        .expect("warden task join");
    assert!(result.is_ok(), "warden returned an error: {result:?}");

    assert_eq!(
        ward_actions(&fixture.tracer, "Contradiction"),
        0,
        "a replaced owner's session acted on the instance that inherited its name"
    );
    assert_eq!(
        started_count(&fixture.tracer, "worker"),
        1,
        "the replacement was restarted by a replaced owner's session"
    );
}

/// The control: the same session, started by the live instance, reaches the
/// supervisor with its origin and produces its `ward_action`.
#[tokio::test]
async fn session_from_the_live_owner_acts_on_its_instance() {
    let fixture = session_warden_fixture().await;

    let mut owner = AgentIdentity::new("worker");
    owner.instance_id = fixture.live_instance_id().await;
    let config = SessionConfig::new("review", "fake");
    fixture
        .sessions
        .run_to_completion_owned(config, vec![], Some(owner))
        .await
        .expect("session completes");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && started_count(&fixture.tracer, "worker") < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        ward_actions(&fixture.tracer, "Contradiction"),
        1,
        "the live owner's session never produced its ward_action"
    );
    assert_eq!(
        started_count(&fixture.tracer, "worker"),
        2,
        "the live owner's session did not restart its instance"
    );

    let _ = fixture.signals.send(AgentSignal::Shutdown).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), fixture.warden).await;
}

/// A live warden-managed `worker` plus a session manager whose contradiction
/// signal feeds the warden's own channel.
struct SessionWarden {
    _temp: tempfile::TempDir,
    sessions: Arc<SessionManager>,
    tracer: Tracer,
    registry: forge::runtime::instance_registry::SharedInstanceRegistry,
    signals: tokio::sync::mpsc::Sender<AgentSignal>,
    warden: tokio::task::JoinHandle<Result<(), forge::runtime::executor::RuntimeError>>,
}

impl SessionWarden {
    /// The instance id currently managed under "worker".
    async fn live_instance_id(&self) -> uuid::Uuid {
        self.registry
            .read()
            .await
            .find_by_name("worker")
            .first()
            .expect("the managed worker is registered")
            .instance_id
    }
}

async fn session_warden_fixture() -> SessionWarden {
    let program = parse_source(
        r#"
agent worker
  subscribe ping

warden boss
  manages [worker]
  on contradiction: restart, self
"#,
    );
    let warden_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Warden(decl) => Some(decl.clone()),
            _ => None,
        })
        .expect("fixture program declares a warden");
    let tracer = Tracer::with_capture();
    let mut runtime =
        WardedRuntime::new(warden_decl, &program, mock_registry(), Some(tracer.clone()));
    let temp = tempfile::tempdir().unwrap();
    let session_mgr = contradicted_session_manager(temp.path());
    session_mgr.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: agent_result_value(),
            }],
        }),
    );
    let registry = runtime.instance_registry().clone();
    let signals = runtime.signal_sender();
    session_mgr.set_warden_signal(signals.clone());
    runtime.spawn_all().await.unwrap();
    let warden = tokio::spawn(async move { runtime.run().await });
    SessionWarden {
        _temp: temp,
        sessions: session_mgr,
        tracer,
        registry,
        signals,
        warden,
    }
}

fn ward_actions(tracer: &Tracer, failure_type: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| {
            name == "ward_action" && v["failure_type"].as_str() == Some(failure_type)
        })
        .count()
}

fn started_count(tracer: &Tracer, agent: &str) -> usize {
    tracer
        .captured_log()
        .iter()
        .filter(|(name, v)| name == "AgentStarted" && v["agent"] == agent)
        .count()
}

// ── Issue #692: session owner without a tracer ──────────────────────────────

fn session_manager_with_contradiction(
    temp: &tempfile::TempDir,
    tx: tokio::sync::mpsc::Sender<AgentSignal>,
) -> Arc<SessionManager> {
    let manager = Arc::new(
        SessionManager::new(default_session_dir(temp.path()))
            .with_verification_engine(contradicted_engine()),
    );
    manager.set_warden_signal(tx);
    manager.register_driver(
        "fake",
        Arc::new(ScriptedDriver {
            events: vec![SessionDriverEvent::Completed {
                result: agent_result_value(),
            }],
        }),
    );
    manager
}

async fn recv_contradiction_owner(
    rx: &mut tokio::sync::mpsc::Receiver<AgentSignal>,
) -> (uuid::Uuid, String) {
    let signal = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for contradiction signal")
        .expect("signal channel closed");
    match signal {
        AgentSignal::From { origin, signal } => match *signal {
            AgentSignal::Contradiction { agent_name, .. } => (origin, agent_name),
            other => panic!("expected contradiction, got {other:?}"),
        },
        other => panic!("session signal had no owner origin: {other:?}"),
    }
}

/// An agent without a tracer still owns its session through the identity that
/// `AgentProcess` put in its executor.
#[tokio::test]
async fn agent_without_tracer_owns_its_session() {
    let program = parse_source(
        r#"
agent worker
  on go
    result = session "review" agent "fake" prompt "go" gives AgentResult
    say result.plan
"#,
    );
    let decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("worker agent");
    let temp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let manager = session_manager_with_contradiction(&temp, tx);
    let identity = AgentIdentity::new("worker");
    let agent = AgentProcess::new_with_identity(
        identity.clone(),
        decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    )
    .with_session_manager(manager);
    agent
        .dispatch("go", HashMap::new())
        .await
        .expect("handler completes");
    let (origin, agent_name) = recv_contradiction_owner(&mut rx).await;
    assert_eq!(origin, identity.instance_id);
    assert_eq!(agent_name, "worker");
}

/// A spawned child without a tracer owns its own session identity.
#[tokio::test]
async fn spawned_child_without_tracer_owns_its_session() {
    let program = parse_source(
        r#"
agent child
  subscribe Trigger
  on Trigger
    result = session "review" agent "fake" prompt "go" gives AgentResult
    say result.plan

agent parent
  on start
    spawn child as "c"
"#,
    );
    let parent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) if agent.name.node == "parent" => Some(agent.as_ref().clone()),
            _ => None,
        })
        .expect("parent agent");
    let temp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let manager = session_manager_with_contradiction(&temp, tx);
    let bus = EventBus::new_shared(None);
    let parent_identity = AgentIdentity::new("parent");
    let parent = AgentProcess::new_with_identity(
        parent_identity.clone(),
        parent_decl,
        None,
        mock_registry(),
        None,
        program,
        None,
        None,
        None,
    )
    .with_session_manager(manager)
    .with_event_bus(bus.clone())
    .await;
    parent
        .dispatch("start", HashMap::new())
        .await
        .expect("parent spawns child");
    bus.read()
        .await
        .publish(&forge::runtime::event_bus::EventPayload {
            event_name: "Trigger".to_string(),
            args: Vec::new(),
            source_agent: "test".to_string(),
            fields: HashMap::new(),
        });
    let (origin, agent_name) = recv_contradiction_owner(&mut rx).await;
    assert_ne!(
        origin, parent_identity.instance_id,
        "spawned child inherited the parent's identity"
    );
    assert_eq!(agent_name, "child");
}

/// A pool task worker without a tracer inherits the executor identity.
#[tokio::test]
async fn pool_task_worker_without_tracer_owns_its_session() {
    let program = parse_source(
        r#"
task Worker
  needs input: Text
  gives AgentResult
  do
    result = session "review" agent "fake" prompt "go" gives AgentResult
    give result

pool workers
  workers: Worker * 1
  strategy: all

fn main
  workers.send("go", "x")
"#,
    );
    let temp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let manager = session_manager_with_contradiction(&temp, tx);
    let identity = AgentIdentity::new("caller");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_identity(identity.clone())
        .with_session_manager(manager);
    executor.run().await.expect("run completes");
    let (origin, agent_name) = recv_contradiction_owner(&mut rx).await;
    assert_eq!(origin, identity.instance_id);
    assert_eq!(agent_name, "caller");
}

/// A pool agent worker without a tracer keeps its own fresh identity, not the
/// calling executor's.
#[tokio::test]
async fn pool_agent_worker_without_tracer_owns_its_own_session() {
    let program = parse_source(
        r#"
agent Worker
  on run
    result = session "review" agent "fake" prompt "go" gives AgentResult
    say result.plan

pool workers
  workers: Worker * 1
  strategy: all

fn main
  workers.send("run", "x")
"#,
    );
    let temp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let manager = session_manager_with_contradiction(&temp, tx);
    let caller = AgentIdentity::new("caller");
    let executor = TaskExecutor::new(program, mock_registry(), None)
        .with_identity(caller.clone())
        .with_session_manager(manager);
    executor.run().await.expect("run completes");
    let (origin, agent_name) = recv_contradiction_owner(&mut rx).await;
    assert_ne!(
        origin, caller.instance_id,
        "pool agent worker inherited the caller's identity"
    );
    assert_eq!(agent_name, "Worker");
}
