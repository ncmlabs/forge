#![cfg(unix)]

// A session without `gives AgentResult` returns the agent answer as text (#779).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::adapter_loader::{
    AdapterConfig, OutputFormat, ProgressConfig, PromptDelivery, ResultMappingConfig,
};
use forge::runtime::executor::TaskExecutor;
use forge::runtime::session_adapter::ConfigDrivenDriver;
use forge::runtime::session_manager::{default_session_dir, SessionManager};

const RESULT_JSON: &str =
    r#"{"subtype":"success","result":"done","session_id":"x1","total_cost_usd":0.1}"#;

fn adapter() -> AdapterConfig {
    AdapterConfig {
        name: "standin".to_string(),
        description: String::new(),
        command: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), format!("printf '%s\\n' '{RESULT_JSON}'")],
        prompt_delivery: PromptDelivery::Stdin,
        output_format: OutputFormat::Json,
        flags: HashMap::new(),
        resume: None,
        permissions: None,
        result_mapping: ResultMappingConfig {
            plan: Some("result".to_string()),
            patch_summary: None,
            files_changed: None,
            cost_usd: Some("total_cost_usd".to_string()),
            session_id: Some("session_id".to_string()),
            confidence_default: 0.85,
            metadata: HashMap::new(),
        },
        progress: Some(ProgressConfig {
            event_field: "type".to_string(),
            progress_types: Vec::new(),
            result_type: Some("result".to_string()),
            success_field: Some("subtype".to_string()),
            success_value: Some("success".to_string()),
        }),
        path: PathBuf::from("test/ADAPTER.toml"),
    }
}

async fn run_program(source: &str) -> Vec<String> {
    let program = forge::parser::parse(source).expect("parse failed");
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(MockProvider::new("mock").with_default("mock")),
    );
    let temp = tempfile::tempdir().unwrap();
    let manager = Arc::new(SessionManager::new(default_session_dir(temp.path())));
    manager.register_driver("standin", Arc::new(ConfigDrivenDriver::new(adapter())));
    let executor =
        TaskExecutor::new(program, Arc::new(registry), None).with_session_manager(manager);
    executor.run().await.expect("program should run");
    executor.outputs()
}

#[tokio::test]
async fn session_without_gives_agent_result_returns_plan_text_from_real_adapter() {
    let outputs = run_program(
        r#"
task ask
  gives Text
  do
    r = session "a" agent "standin" prompt "hi"
    when r.sure -> give "answer: {r}"
    else -> give "unsure: {r}"

fn main
  x = ask()
  say x
"#,
    )
    .await;
    assert_eq!(outputs, vec!["answer: done"]);
}

#[tokio::test]
async fn session_with_gives_agent_result_keeps_the_agent_result_from_real_adapter() {
    let outputs = run_program(
        r#"
task ask
  gives AgentResult
  do
    r = session "a" agent "standin" prompt "hi" gives AgentResult
    when r.sure -> give r
    else -> give r

fn main
  x = ask()
  say x.plan
  say "{x.confidence}"
"#,
    )
    .await;
    assert_eq!(outputs.len(), 2, "outputs: {outputs:?}");
    assert_eq!(outputs[0], "done");
    let confidence: f64 = outputs[1].parse().expect("confidence is a number");
    assert!(
        (confidence - 0.85).abs() < 1e-5,
        "confidence should stay 0.85, got {confidence}"
    );
}
