// #892: cost estimates count skill calls the way the runtime runs them.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use forge::config::ForgeConfig;
use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::skill_executor::SkillExecutor;
use forge::runtime::skill_loader::SkillLoader;
use forge::runtime::skill_registry::SkillRegistry;
use forge::tracer::Tracer;

const DETERMINISTIC_SKILL: &str = r#"---
name: local
description: Deterministic echo.
capabilities:
  - name: echo
    inputs: [Text]
    output: Text
    params: [text]
    executor:
      kind: command
      argv: [printf, "%s", "{text}"]
---
Echo the input without a model.
"#;

const MODEL_SKILL: &str = r#"---
name: assistant
description: Model-backed skill.
capabilities:
  - name: ask
    inputs: [Text]
    output: Text
---
Answer the question with a model.
"#;

fn write_skills(root: &Path) {
    for (name, content) in [("local", DETERMINISTIC_SKILL), ("assistant", MODEL_SKILL)] {
        let dir = root.join("skills").join(name);
        std::fs::create_dir_all(&dir).expect("create skill dir");
        std::fs::write(dir.join("SKILL.md"), content).expect("write skill");
    }
}

fn registry_for(root: &Path) -> SkillRegistry {
    let mut registry = SkillRegistry::new();
    for skill in SkillLoader::load_from_dirs(&[root.join("skills")]) {
        registry.register(skill);
    }
    registry
}

const BOTH_SKILLS: &str = r#"use
  skill.local.echo
  skill.assistant.ask

fn main
  echoed = skill.local.echo("hi")
  when echoed.sure -> say echoed
  else -> say "local uncertain"
  answer = skill.assistant.ask("hello")
  when answer.sure -> say answer
  else -> say "answer uncertain"
"#;

#[tokio::test]
async fn deterministic_and_model_skill_estimates_match_the_mock_trace() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_skills(dir.path());
    let program = forge::parser::parse(BOTH_SKILLS).expect("parse program");
    let registry = registry_for(dir.path());
    let estimate = forge::cost_estimator::estimate(
        &program,
        &ForgeConfig::default_mock_config(),
        Some(&registry),
    );

    assert_eq!(
        estimate
            .operations
            .iter()
            .map(|op| op.kind)
            .collect::<Vec<_>>(),
        vec!["skill"],
        "only the model-run skill is an operation: {estimate:?}"
    );
    assert_eq!(
        estimate
            .effects
            .iter()
            .map(|effect| effect.kind)
            .collect::<Vec<_>>(),
        vec!["skill"],
        "the deterministic skill is an effect: {estimate:?}"
    );
    assert_eq!(
        (estimate.total_tokens_in, estimate.total_tokens_out),
        (estimate.operations[0].estimated_tokens_in, 1000),
        "a deterministic skill has zero tokens"
    );

    let providers = Arc::new({
        let mut registry = ProviderRegistry::new("mock");
        registry.register("mock", Arc::new(MockProvider::new("mock")));
        registry
    });
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, providers.clone(), Some(tracer.clone()))
        .with_skill_executor(Arc::new(SkillExecutor::new(
            providers,
            Arc::new(std::sync::Mutex::new(registry)),
        )))
        .with_stdout_echo(false);
    executor.run().await.expect("program should run");

    let requests = tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "llm_request")
        .count();
    assert_eq!(
        requests,
        estimate.operations.len(),
        "estimated model operations must match the trace's llm_request events"
    );
}

#[test]
fn skill_call_in_a_loop_is_multiplied_like_reason() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_skills(dir.path());
    let source = r#"use
  skill.assistant.ask

fn main
  for item in ["a", "b"]
    answer = skill.assistant.ask(item)
    when answer.sure -> say answer
    else -> say "uncertain"
"#;
    let program = forge::parser::parse(source).expect("parse program");
    let registry = registry_for(dir.path());
    let estimate = forge::cost_estimator::estimate(
        &program,
        &ForgeConfig::default_mock_config(),
        Some(&registry),
    );
    assert_eq!(estimate.operations.len(), 1);
    assert_eq!(
        estimate.operations[0].estimated_tokens_out,
        5 * 1000,
        "loop multiplier applies to a skill call like reason"
    );
    assert_eq!(
        estimate.total_tokens_out,
        estimate.operations[0].estimated_tokens_out
    );
}

#[test]
fn local_variable_named_skill_is_not_a_skill_call() {
    let program = forge::parser::parse("fn main\n  skill = \"local\"\n  say skill.foo()\n")
        .expect("parse program");
    let estimate =
        forge::cost_estimator::estimate(&program, &ForgeConfig::default_mock_config(), None);
    assert!(estimate.operations.is_empty(), "{estimate:?}");
    assert!(estimate.effects.is_empty(), "{estimate:?}");
}

fn forge(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(root)
        .args(args)
        .env("HOME", root)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .expect("run forge")
}

#[test]
fn cost_and_dry_run_report_the_same_skill_plan_in_text_and_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_skills(dir.path());
    let skill_dirs = dir
        .path()
        .join("skills")
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let config = format!(
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n\n[skills]\nskill_dirs = [\"{}\"]\n",
        skill_dirs
    );
    std::fs::write(dir.path().join("forge.config.toml"), config).expect("write config");
    std::fs::write(dir.path().join("skills.forge"), BOTH_SKILLS).expect("write program");

    let cost_json = forge(dir.path(), &["cost", "--json", "skills.forge"]);
    assert!(cost_json.status.success(), "{cost_json:?}");
    let dry_json = forge(dir.path(), &["run", "--dry-run", "--json", "skills.forge"]);
    assert!(dry_json.status.success(), "{dry_json:?}");
    let cost_doc: serde_json::Value =
        serde_json::from_slice(&cost_json.stdout).expect("cost JSON envelope");
    let dry_doc: serde_json::Value =
        serde_json::from_slice(&dry_json.stdout).expect("dry-run JSON envelope");
    for key in [
        "operations",
        "effects",
        "total_tokens_in",
        "total_tokens_out",
        "estimated_cost_usd",
    ] {
        assert_eq!(
            cost_doc["data"][key], dry_doc["data"][key],
            "cost and dry-run `{key}` must match: {cost_doc} vs {dry_doc}"
        );
    }

    let cost_text = forge(dir.path(), &["cost", "skills.forge"]);
    assert!(cost_text.status.success(), "{cost_text:?}");
    let dry_text = forge(dir.path(), &["run", "--dry-run", "skills.forge"]);
    assert!(dry_text.status.success(), "{dry_text:?}");
    let cost_out = String::from_utf8_lossy(&cost_text.stdout);
    let dry_out = String::from_utf8_lossy(&dry_text.stdout);
    assert!(
        dry_out.starts_with(cost_out.as_ref()),
        "dry run's cost table must match cost output:\ncost:\n{cost_out}\ndry:\n{dry_out}"
    );
    assert!(
        cost_out.contains("skill"),
        "cost table names the skill: {cost_out}"
    );
    assert!(
        dry_out.contains("Effects:") && dry_out.contains("skill  fn main"),
        "dry run lists the deterministic skill effect: {dry_out}"
    );
}

/// Long instructions, called often in nested loops, exceed a 32-bit count.
#[test]
fn large_estimates_do_not_overflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_skills(dir.path());
    let mut registry = SkillRegistry::new();
    for mut skill in SkillLoader::load_from_dirs(&[dir.path().join("skills")]) {
        skill.instructions = "x".repeat(4_000_000);
        registry.register(skill);
    }
    let source = format!(
        "fn main\n  for a in [1]\n    for b in [1]\n{}",
        "      say skill.assistant.ask(\"q\")\n".repeat(200)
    );
    let program = forge::parser::parse(&source).expect("parse nested loops");
    let estimate = forge::cost_estimator::estimate(
        &program,
        &ForgeConfig::default_mock_config(),
        Some(&registry),
    );
    assert!(
        estimate.total_tokens_in > 25 * 200 * 1_000_000,
        "{}",
        estimate.total_tokens_in
    );
}
