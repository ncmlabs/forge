// Shared harness for the run-ownership owner test files. Each test binary
// includes this file with `#[path = "owner_harness.rs"]`; the helpers are
// identical across the three suites, so they live once here.

use std::sync::Arc;

use forge::ast::{AgentDecl, Program, SystemDecl, TopLevel};
use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::storage::{ForgeStorage, SharedStorage};
use forge::runtime::warded::AgentBlueprint;
use forge::tracer::Tracer;

pub fn parse_program(src: &str) -> Program {
    forge::parser::parse(src).expect("test source must parse")
}

pub fn agent_decl(program: &Program, name: &str) -> AgentDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) if a.name.node == name => Some(a.as_ref().clone()),
            _ => None,
        })
        .expect("source must declare the agent")
}

pub fn system_decl(program: &Program) -> SystemDecl {
    program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::System(s) => Some(s.clone()),
            _ => None,
        })
        .expect("source must declare a system")
}

pub fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

pub fn blueprint_from(
    program: &Program,
    agent: &str,
    providers: Arc<ProviderRegistry>,
    tracer: &Tracer,
) -> AgentBlueprint {
    AgentBlueprint {
        decl: agent_decl(program, agent),
        states: None,
        program: program.clone(),
        registry: providers,
        tracer: Some(tracer.clone()),
        skill_executor: None,
        source: None,
    }
}

pub fn temp_storage() -> (tempfile::TempDir, SharedStorage) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = ForgeStorage::open(&dir.path().join("owner.redb")).expect("open storage");
    (dir, Arc::new(storage))
}
