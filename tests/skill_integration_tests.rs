// FORGE skill bridge integration tests — issue #40
// Tests the full SKILL.md loading pipeline and exec-based skill execution.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use forge::llm::providers::mock::MockProvider;
use forge::llm::registry::ProviderRegistry;
use forge::llm::{
    CompletionRequest, CompletionResponse, LLMProvider, ProviderCapabilities, ProviderError,
    ToolCallRequest,
};
use forge::runtime::confidence::ConfidentValue;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::skill_executor::SkillExecutor;
use forge::runtime::skill_loader::SkillLoader;
use forge::runtime::skill_registry::SkillRegistry;
use forge::tracer::Tracer;
use forge::types::ConfidenceSource;
use tokio::sync::Barrier;

// ── Helpers ──────────────────────────────────────────────────────

fn parse_file(path: &str) -> forge::ast::Program {
    let source =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("could not read {}: {}", path, e));
    forge::parser::parse(&source).unwrap_or_else(|e| panic!("parse failed for {}: {:?}", path, e))
}

fn mock_registry(mock: MockProvider) -> Arc<ProviderRegistry> {
    let mut reg = ProviderRegistry::new("mock");
    reg.register("mock", Arc::new(mock));
    Arc::new(reg)
}

fn create_temp_skill(name: &str, description: &str, body: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    let mut file = std::fs::File::create(skill_dir.join("SKILL.md")).unwrap();
    write!(
        file,
        "---\nname: {}\ndescription: {}\nallowed-tools: Bash\n---\n\n{}",
        name, description, body
    )
    .unwrap();
    dir
}

/// Create a legacy (LLM-backed) skill whose `allowed-tools` gives the skill
/// executor a chosen tool set: `Read` yields no callable tools (simple
/// completion), `Bash` yields the `bash_exec` tool (agentic tool loop).
fn create_llm_skill(name: &str, allowed_tools: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    let tools: String = allowed_tools
        .iter()
        .map(|tool| format!("  - {tool}\n"))
        .collect();
    let mut file = std::fs::File::create(skill_dir.join("SKILL.md")).unwrap();
    write!(
        file,
        "---\nname: {name}\ndescription: LLM-backed test skill\ntimeout: 30\nallowed-tools:\n{tools}---\n\nDo the requested work.\n"
    )
    .unwrap();
    dir
}

fn registry_for_dir(dir: &tempfile::TempDir) -> Arc<std::sync::Mutex<SkillRegistry>> {
    let mut registry = SkillRegistry::new();
    for skill in SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]) {
        registry.register(skill);
    }
    Arc::new(std::sync::Mutex::new(registry))
}

/// Provider that holds every completion until both concurrent callers have
/// arrived, guaranteeing the two skill invocations overlap.
struct BarrierProvider {
    name: String,
    caps: ProviderCapabilities,
    barrier: Arc<Barrier>,
}

#[async_trait::async_trait]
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
        Ok(CompletionResponse {
            content: format!("done: {}", request.prompt),
            tool_calls: Vec::new(),
            tokens_in: 4,
            tokens_out: 2,
            latency_ms: 1,
            model_used: "barrier-model".to_string(),
            provider_name: self.name.clone(),
            cost_usd: 0.0,
            confidence: forge::llm::AnswerConfidence::measured(0.85),
        })
    }
}

fn create_typed_temp_skill(name: &str, body: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    let mut file = std::fs::File::create(skill_dir.join("SKILL.md")).unwrap();
    write!(
        file,
        "---\nname: {name}\ncapabilities:\n  - name: create_issue\n    inputs: [Text, Text, Text]\n    output: Text\n  - name: list_issues\n    inputs: [Text]\n    output: Text\nallowed-tools:\n  - Bash\n---\n\n{body}"
    )
    .unwrap();
    dir
}

// ── SKILL.md Loading Tests ──────────────────────────────────────

#[test]
fn skill_loader_parses_local_find_skills() {
    // Parse the real find-skills SKILL.md if it exists locally
    let home = match std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        Ok(h) => PathBuf::from(h),
        Err(_) => {
            eprintln!("Skipping: HOME/USERPROFILE not set");
            return;
        }
    };
    let skill_path = home.join(".claude/skills/find-skills/SKILL.md");
    if !skill_path.exists() {
        eprintln!("Skipping: ~/.claude/skills/find-skills/SKILL.md not found");
        return;
    }
    let skill = SkillLoader::parse_skill_md(&skill_path).unwrap();
    assert_eq!(skill.manifest.name, "find-skills");
    assert!(
        !skill.manifest.description.is_empty(),
        "description should not be empty"
    );
    assert!(
        !skill.instructions.is_empty(),
        "instructions body should not be empty"
    );
    assert!(
        skill.instructions.contains("npx skills"),
        "instructions should mention npx skills, got first 100 chars: {}",
        &skill.instructions[..100.min(skill.instructions.len())]
    );
}

#[test]
fn skill_loader_parses_repo_reference_cli_skills() {
    for (path, expected_name, expected_capabilities) in [
        ("skills/claude-code/SKILL.md", "claude", 4usize),
        ("skills/codex/SKILL.md", "codex", 4usize),
        ("skills/github/SKILL.md", "github", 15usize),
    ] {
        let skill = SkillLoader::parse_skill_md(Path::new(path)).unwrap();
        assert_eq!(skill.manifest.name, expected_name);
        assert_eq!(skill.manifest.capabilities.len(), expected_capabilities);
        assert!(
            skill.manifest.legacy_signature.is_none(),
            "typed reference skills should not expose legacy signatures"
        );
        assert!(
            !skill.manifest.allowed_tools.is_empty(),
            "reference skill should declare allowed tools"
        );
        assert!(
            skill.instructions.contains("Session Adapter Mapping"),
            "reference skill should document adapter mapping"
        );
        assert!(
            skill.instructions.contains("AgentResult Mapping"),
            "reference skill should document AgentResult mapping"
        );
    }
}

#[test]
fn write_forge_agent_skill_does_not_disturb_the_loader() {
    // #482: `skills/write-forge/SKILL.md` is an *agent* skill (Claude Code,
    // Codex) installed from this repo, not a FORGE runtime skill. A project
    // whose `skill_dirs` scans `skills/` must load it without a warning or an
    // error; like every capabilities-less SKILL.md it stays a legacy
    // Text -> Text skill (the same shape `skill.git_analysis` uses).
    let skill = SkillLoader::parse_skill_md(Path::new("skills/write-forge/SKILL.md"))
        .expect("skills/write-forge/SKILL.md must not break the FORGE loader");
    assert_eq!(skill.manifest.name, "write-forge");
    assert!(skill.manifest.capabilities.is_empty());
    assert!(skill.manifest.legacy_signature.is_some());
}

#[test]
fn skill_loader_discovers_skills_from_directory() {
    let dir = create_temp_skill(
        "test-echo",
        "Echo things back",
        "Run echo with the given argument.",
    );

    let skills = SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]);
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].manifest.name, "test-echo");
    assert_eq!(skills[0].manifest.description, "Echo things back");
    assert!(skills[0].instructions.contains("Run echo"));
}

#[test]
fn skill_loader_handles_missing_directory() {
    let skills = SkillLoader::load_from_dirs(&[PathBuf::from("/nonexistent/path/skills")]);
    assert!(skills.is_empty(), "should return empty for missing dir");
}

#[test]
fn skill_loader_discovers_multiple_skills() {
    let dir = tempfile::tempdir().unwrap();

    // Create two skill subdirectories
    for (name, desc) in &[("skill-a", "First skill"), ("skill-b", "Second skill")] {
        let skill_dir = dir.path().join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let mut file = std::fs::File::create(skill_dir.join("SKILL.md")).unwrap();
        write!(
            file,
            "---\nname: {}\ndescription: {}\n---\n\nInstructions for {}.",
            name, desc, name
        )
        .unwrap();
    }

    let skills = SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]);
    assert_eq!(skills.len(), 2);
    let names: Vec<&str> = skills.iter().map(|s| s.manifest.name.as_str()).collect();
    assert!(names.contains(&"skill-a"));
    assert!(names.contains(&"skill-b"));
}

#[test]
fn skill_loader_parses_github_skill() {
    let skill = SkillLoader::parse_skill_md(Path::new("skills/github/SKILL.md")).unwrap();
    assert_eq!(skill.manifest.name, "github");
    assert_eq!(skill.manifest.capabilities.len(), 15);
    assert!(
        skill.manifest.legacy_signature.is_none(),
        "typed skill should not have legacy signature"
    );
    assert_eq!(skill.manifest.timeout_secs, 120);
    assert!(
        skill
            .manifest
            .allowed_tools
            .iter()
            .any(|t| t.contains("gh")),
        "allowed-tools should reference gh"
    );
    let cap_names: Vec<&str> = skill
        .manifest
        .capabilities
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    for expected in [
        "create_issue",
        "create_labeled_issue",
        "list_issues",
        "list_prs",
        "create_branch",
        "create_pr",
        "update_pr",
        "get_pr_for_branch",
        "check_ci",
        "get_pr",
        "get_pr_reviews",
        "get_pr_diff",
        "merge_pr",
        "delete_branch",
        "close_issue",
    ] {
        assert!(
            cap_names.contains(&expected),
            "missing capability: {}",
            expected
        );
    }
}

#[test]
fn skill_loader_parses_slack_deterministic_executors() {
    let skill = SkillLoader::parse_skill_md(Path::new("skills/slack/SKILL.md")).unwrap();
    assert_eq!(skill.manifest.name, "slack");
    assert_eq!(skill.manifest.capabilities.len(), 13);

    let deterministic: Vec<&str> = skill
        .manifest
        .capabilities
        .iter()
        .filter(|cap| cap.executor.is_some())
        .map(|cap| cap.name.as_str())
        .collect();
    for expected in [
        "send_message",
        "reply_thread",
        "add_reaction",
        "read_history",
        "read_thread",
        "edit_message",
        "delete_message",
        "pin_message",
        "member_info",
    ] {
        assert!(
            deterministic.contains(&expected),
            "missing deterministic executor for {}",
            expected
        );
    }

    let detect_mentions = skill
        .manifest
        .capabilities
        .iter()
        .find(|cap| cap.name == "detect_mentions")
        .unwrap();
    assert!(
        detect_mentions.executor.is_none(),
        "composite capability should keep the agentic fallback"
    );
}

#[test]
fn github_skill_registers_all_capabilities() {
    let skill = SkillLoader::parse_skill_md(Path::new("skills/github/SKILL.md")).unwrap();
    let mut registry = SkillRegistry::new();
    registry.register(skill);

    let sigs = registry.capability_signatures();
    for cap in [
        "skill.github.create_issue",
        "skill.github.create_labeled_issue",
        "skill.github.list_issues",
        "skill.github.create_branch",
        "skill.github.create_pr",
        "skill.github.update_pr",
        "skill.github.get_pr_for_branch",
        "skill.github.check_ci",
        "skill.github.merge_pr",
        "skill.github.delete_branch",
        "skill.github.close_issue",
    ] {
        assert!(sigs.contains_key(cap), "missing signature for {}", cap);
    }
    assert!(
        !sigs.contains_key("skill.github"),
        "typed skill should not have legacy entry"
    );
}

// ── Skill Registry Tests ────────────────────────────────────────

#[test]
fn skill_registry_registers_and_retrieves() {
    let dir = create_temp_skill("my-skill", "Test skill", "Do something.");

    let skills = SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]);
    let mut registry = SkillRegistry::new();
    for skill in skills {
        registry.register(skill);
    }

    assert_eq!(registry.skill_count(), 1);
    let skill = registry.get("my-skill").unwrap();
    assert_eq!(skill.manifest.name, "my-skill");
}

#[test]
fn skill_registry_generates_capability_signatures() {
    let dir = create_temp_skill("echo-skill", "Echoes things", "Echo.");

    let skills = SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]);
    let mut registry = SkillRegistry::new();
    for skill in skills {
        registry.register(skill);
    }

    let sigs = registry.capability_signatures();
    assert!(
        sigs.contains_key("skill.echo-skill"),
        "should have skill.echo-skill capability, got: {:?}",
        sigs.keys().collect::<Vec<_>>()
    );
}

#[test]
fn skill_registry_generates_multi_capability_signatures() {
    let dir = create_typed_temp_skill("github", "Manage GitHub issues.");

    let skills = SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]);
    let mut registry = SkillRegistry::new();
    for skill in skills {
        registry.register(skill);
    }

    let sigs = registry.capability_signatures();
    assert!(sigs.contains_key("skill.github.create_issue"));
    assert!(sigs.contains_key("skill.github.list_issues"));
    assert!(!sigs.contains_key("skill.github"));
}

// ── Confidence Model Tests ──────────────────────────────────────

#[test]
fn exec_confidence_from_success() {
    let cv = ConfidentValue::from_exec(
        forge::runtime::confidence::Value::Text("output".to_string()),
        0.9,
    );
    assert!(cv.sure(), "exit 0 should produce sure result");
    assert_eq!(cv.confidence, Some(0.9));
    assert!(matches!(cv.source, ConfidenceSource::ExecResult(0.9)));
}

#[test]
fn exec_confidence_from_failure() {
    let cv = ConfidentValue::from_exec(
        forge::runtime::confidence::Value::Text("error".to_string()),
        0.3,
    );
    assert!(cv.unreliable(), "exit 1 should produce unreliable result");
    assert_eq!(cv.confidence, Some(0.3));
}

#[test]
fn skill_confidence_capped() {
    let cv = ConfidentValue::from_skill(
        forge::runtime::confidence::Value::Text("result".to_string()),
        1.0,
    );
    assert_eq!(
        cv.confidence,
        Some(0.99),
        "skill confidence should cap at 0.99"
    );
    assert!(matches!(cv.source, ConfidenceSource::SkillInvocation(_)));
}

// ── Runtime: exec-based skill finder ────────────────────────────

/// Deterministic stand-in for the live npx path (issue #469): exercises the
/// exact same `.forge` program shape (command with a raised timeout, pipe to
/// tail, sure/else dispatch, trace events) but against a local command with
/// no network dependency, so required CI never gates on the npm registry.
#[tokio::test]
async fn exec_runs_local_skills_find() {
    // Unix-only piping (tail).
    if cfg!(windows) {
        eprintln!("Skipping: not supported on Windows");
        return;
    }

    let source = r#"
task search_skills
  needs query: Text
  gives Text
  do
    result = command "echo 'skills.sh: react-toolkit (1.2k installs)'; echo 'skills.sh: react-forms (830 installs)'" timeout 30s
    when result.sure -> give result
    else -> give "search failed"

fn main
  say search_skills("react")
"#;

    let program = forge::parser::parse(source).expect("parse failed");
    let mock = MockProvider::new("mock").with_default("mock");
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, mock_registry(mock), Some(tracer.clone()));
    let result = executor.run().await;
    assert!(
        result.is_ok(),
        "local skills find should run: {:?}",
        result.err()
    );
    let outputs = executor.outputs();
    assert!(
        !outputs.is_empty(),
        "should produce output from local skills find"
    );
    let all_output = outputs.join("\n");
    assert!(
        all_output.contains("skills.sh") || all_output.contains("search failed"),
        "output should contain skill results or graceful failure, got: {}",
        all_output
    );

    // Verify trace events
    let events = tracer.captured_events();
    assert!(
        events.contains(&"command_call".to_string()),
        "should trace command_call"
    );
    assert!(
        events.contains(&"command_return".to_string()),
        "should trace command_return"
    );
}

/// Live variant of the above against the real `npx skills` CLI — kept for
/// manual smoke (`cargo test exec_runs_npx_skills_find -- --ignored`).
/// #[ignore]d from required CI: it performs a real network call to the npm
/// registry / skills.sh backend, whose latency is outside our control and
/// which made required CI flaky (3 consecutive 180s timeouts on unrelated
/// PRs, 2026-09-04 — issue #469).
#[tokio::test]
#[ignore] // Run with: cargo test exec_runs_npx_skills_find -- --ignored
async fn exec_runs_npx_skills_find() {
    // This test uses Unix-only piping (tail) and npx is too slow on Windows CI.
    if cfg!(windows) {
        eprintln!("Skipping: not supported on Windows");
        return;
    }

    // This test calls the real npx skills CLI — skip if not available
    let npx_check = std::process::Command::new("which")
        .arg("npx")
        .output()
        .ok()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if !npx_check {
        eprintln!("Skipping: npx not available");
        return;
    }

    // Use a command (not exec) so we can raise the timeout: `npx` cold-starts
    // by resolving/downloading the skills package on fresh CI runners, which
    // routinely exceeds the default 30s exec budget (observed 3x on
    // ubuntu/macos runners, 2026-09-01).
    let source = r#"
task search_skills
  needs query: Text
  gives Text
  do
    result = command "npx skills find \"{query}\" 2>&1 | tail -5" timeout 180s
    when result.sure -> give result
    else -> give "search failed"

fn main
  say search_skills("react")
"#;

    let program = forge::parser::parse(source).expect("parse failed");
    let mock = MockProvider::new("mock").with_default("mock");
    let tracer = Tracer::with_capture();
    let executor = TaskExecutor::new(program, mock_registry(mock), Some(tracer.clone()));
    let result = executor.run().await;
    assert!(
        result.is_ok(),
        "npx skills find should run: {:?}",
        result.err()
    );
    let outputs = executor.outputs();
    assert!(
        !outputs.is_empty(),
        "should produce output from npx skills find"
    );
    // The output should contain skills.sh links or install counts
    let all_output = outputs.join("\n");
    assert!(
        all_output.contains("skills.sh")
            || all_output.contains("installs")
            || all_output.contains("search failed"),
        "output should contain skill results or graceful failure, got: {}",
        all_output
    );

    // Verify trace events
    let events = tracer.captured_events();
    assert!(
        events.contains(&"command_call".to_string()),
        "should trace command_call"
    );
    assert!(
        events.contains(&"command_return".to_string()),
        "should trace command_return"
    );
}

// ── Runtime: exec-based agent with multiple commands ─────────────

#[tokio::test]
async fn exec_agent_runs_system_commands() {
    let source = r#"
task system_check
  gives Text
  do
    uname = exec "uname -s"
    when uname.sure -> give uname
    else -> give "unknown"

task file_listing
  needs dir: Text
  gives Text
  do
    listing = exec "ls {dir} | head -3"
    when listing.sure -> give listing
    else -> give "cannot list"

fn main
  say system_check()
  say file_listing(".")
"#;

    let program = forge::parser::parse(source).expect("parse failed");
    let mock = MockProvider::new("mock").with_default("mock");
    let executor = TaskExecutor::new(program, mock_registry(mock), None);
    let result = executor.run().await;
    assert!(
        result.is_ok(),
        "system commands should run: {:?}",
        result.err()
    );
    let outputs = executor.outputs();
    assert!(
        outputs.len() >= 2,
        "should have at least 2 outputs, got: {:?}",
        outputs
    );
    // uname should return Darwin, Linux, or similar
    assert!(
        outputs[0].contains("Darwin")
            || outputs[0].contains("Linux")
            || outputs[0].contains("MINGW")
            || outputs[0] == "unknown",
        "uname should return OS name, got: {}",
        outputs[0]
    );
}

// ── Project-level skill declarations (issue #163) ──────────────

#[test]
fn manifest_skills_resolved_from_project_dir() {
    let tmp = tempfile::tempdir().unwrap();
    // Create skills/myskill/SKILL.md
    let skill_dir = tmp.path().join("skills/myskill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: myskill\ndescription: Test\n---\nInstructions.",
    )
    .unwrap();

    let manifest = forge::manifest::ProjectManifest {
        project: forge::manifest::ProjectMeta {
            name: "test".into(),
            version: None,
            description: None,
        },
        build: None,
        config: None,
        skills: Some(std::collections::HashMap::from([(
            "myskill".into(),
            forge::manifest::SkillDeclaration {
                path: None,
                source: None,
            },
        )])),
        adapters: None,
    };

    let resolved = manifest.resolve_skills(tmp.path(), &[]).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].0, "myskill");

    // Load the resolved skill through SkillLoader
    let skill = SkillLoader::parse_skill_md(&resolved[0].1).unwrap();
    assert_eq!(skill.manifest.name, "myskill");
}

#[test]
fn manifest_skills_resolved_from_agents_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_dir = tmp.path().join(".agents/skills/agent-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: agent-skill\ndescription: Installed\n---\nDo stuff.",
    )
    .unwrap();

    let manifest = forge::manifest::ProjectManifest {
        project: forge::manifest::ProjectMeta {
            name: "test".into(),
            version: None,
            description: None,
        },
        build: None,
        config: None,
        skills: Some(std::collections::HashMap::from([(
            "agent-skill".into(),
            forge::manifest::SkillDeclaration {
                path: None,
                source: Some("org/agent-skill".into()),
            },
        )])),
        adapters: None,
    };

    let resolved = manifest.resolve_skills(tmp.path(), &[]).unwrap();
    assert_eq!(resolved.len(), 1);
    assert!(resolved[0].1.to_string_lossy().contains(".agents/skills"));
}

#[test]
fn manifest_skills_missing_gives_clear_error() {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = forge::manifest::ProjectManifest {
        project: forge::manifest::ProjectMeta {
            name: "test".into(),
            version: None,
            description: None,
        },
        build: None,
        config: None,
        skills: Some(std::collections::HashMap::from([(
            "nonexistent".into(),
            forge::manifest::SkillDeclaration {
                path: None,
                source: None,
            },
        )])),
        adapters: None,
    };

    let err = manifest.resolve_skills(tmp.path(), &[]).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("nonexistent"), "error should name the skill");
    assert!(
        msg.contains("declared in forge.project.toml but not found"),
        "error should mention manifest: {}",
        msg
    );
    assert!(
        msg.contains("searched:"),
        "error should list paths: {}",
        msg
    );
}

#[test]
fn manifest_skills_explicit_path_wins() {
    let tmp = tempfile::tempdir().unwrap();
    // Create skill at custom path AND at default location
    let custom = tmp.path().join("custom/myskill");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::write(
        custom.join("SKILL.md"),
        "---\nname: myskill\ndescription: Custom\n---\nCustom instructions.",
    )
    .unwrap();

    let default = tmp.path().join("skills/myskill");
    std::fs::create_dir_all(&default).unwrap();
    std::fs::write(
        default.join("SKILL.md"),
        "---\nname: myskill\ndescription: Default\n---\nDefault instructions.",
    )
    .unwrap();

    let manifest = forge::manifest::ProjectManifest {
        project: forge::manifest::ProjectMeta {
            name: "test".into(),
            version: None,
            description: None,
        },
        build: None,
        config: None,
        skills: Some(std::collections::HashMap::from([(
            "myskill".into(),
            forge::manifest::SkillDeclaration {
                path: Some("custom/myskill".into()),
                source: None,
            },
        )])),
        adapters: None,
    };

    let resolved = manifest.resolve_skills(tmp.path(), &[]).unwrap();
    assert_eq!(resolved.len(), 1);
    assert!(
        resolved[0].1.to_string_lossy().contains("custom/myskill"),
        "should use custom path, got: {}",
        resolved[0].1.display()
    );
}

#[test]
fn lock_file_verification_detects_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_path = tmp.path().join("SKILL.md");
    std::fs::write(&skill_path, "---\nname: test\n---\nOriginal content").unwrap();

    // Get the hash of the original content
    let original_hash = forge::skill_lock::SkillLockFile::hash_file(&skill_path).unwrap();

    // Modify the file
    std::fs::write(&skill_path, "---\nname: test\n---\nModified content").unwrap();

    let lock = forge::skill_lock::SkillLockFile {
        version: 1,
        skills: std::collections::HashMap::from([(
            "test".into(),
            forge::skill_lock::LockedSkill {
                source: None,
                source_type: None,
                computed_hash: original_hash,
            },
        )]),
    };

    let mismatched = lock.verify(&[("test".into(), skill_path)]);
    assert_eq!(mismatched, vec!["test"]);
}

#[test]
fn manifest_skills_loaded_into_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_dir = tmp.path().join("skills/echo-test");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: echo-test\ndescription: Echo\nallowed-tools: Bash\n---\nEcho things.",
    )
    .unwrap();

    let manifest = forge::manifest::ProjectManifest {
        project: forge::manifest::ProjectMeta {
            name: "test".into(),
            version: None,
            description: None,
        },
        build: None,
        config: None,
        skills: Some(std::collections::HashMap::from([(
            "echo-test".into(),
            forge::manifest::SkillDeclaration {
                path: None,
                source: None,
            },
        )])),
        adapters: None,
    };

    let resolved = manifest.resolve_skills(tmp.path(), &[]).unwrap();

    // Load into registry
    let mut registry = SkillRegistry::new();
    for (_, path) in &resolved {
        let skill = SkillLoader::parse_skill_md(path).unwrap();
        registry.register(skill);
    }

    assert_eq!(registry.skill_count(), 1);
    assert!(registry.get("echo-test").is_some());

    // Capability signatures should be generated
    let sigs = registry.capability_signatures();
    assert!(
        sigs.contains_key("skill.echo-test"),
        "should expose skill.echo-test capability"
    );
}

#[test]
fn use_skill_validated_at_compile_time() {
    // A program with `use skill.myskill` should pass validation when skill is registered
    let source = "use\n  skill.myskill\n\ntask greet\n  gives Text\n  do\n    give \"hello\"\n\nfn main\n  say greet()\n";
    let program = forge::parser::parse(source).unwrap();

    // Without skills: should fail
    let ctx_no_skills = forge::resolver::CheckContext::new("test.forge");
    let result_no_skills = ctx_no_skills.check(&program);
    assert!(
        result_no_skills.is_err(),
        "use skill.myskill should fail without skill registered"
    );

    // With skills: should pass
    let mut sigs = std::collections::HashMap::new();
    sigs.insert(
        "skill.myskill".into(),
        forge::types::CapabilitySignature {
            inputs: vec![forge::types::ForgeType::Text],
            output: forge::types::ForgeType::Text,
        },
    );
    let ctx_with_skills = forge::resolver::CheckContext::with_skills("test.forge", sigs);
    let result_with_skills = ctx_with_skills.check(&program);
    assert!(
        result_with_skills.is_ok(),
        "use skill.myskill should pass with skill registered: {:?}",
        result_with_skills.err()
    );
}

#[test]
fn use_skill_namespace_imports_all_typed_capabilities() {
    // `use skill.github` should pass when typed capabilities like
    // skill.github.create_issue, skill.github.list_issues exist
    let source = "use\n  skill.github\n\ntask run\n  gives Text\n  do\n    give skill.github.create_issue(\"repo\", \"title\", \"body\")\n";
    let program = forge::parser::parse(source).unwrap();

    let mut sigs = std::collections::HashMap::new();
    sigs.insert(
        "skill.github.create_issue".into(),
        forge::types::CapabilitySignature {
            inputs: vec![
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
            ],
            output: forge::types::ForgeType::Text,
        },
    );
    sigs.insert(
        "skill.github.list_issues".into(),
        forge::types::CapabilitySignature {
            inputs: vec![forge::types::ForgeType::Text, forge::types::ForgeType::Text],
            output: forge::types::ForgeType::Text,
        },
    );
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", sigs);
    assert!(
        ctx.check(&program).is_ok(),
        "use skill.github should pass when typed capabilities exist under that namespace"
    );
}

#[test]
fn use_typed_skill_capability_validated_at_compile_time() {
    let source = "use\n  skill.github.create_issue\n\ntask run\n  gives Text\n  do\n    give skill.github.create_issue(\"repo\", \"title\", \"body\")\n";
    let program = forge::parser::parse(source).unwrap();

    let mut sigs = std::collections::HashMap::new();
    sigs.insert(
        "skill.github.create_issue".into(),
        forge::types::CapabilitySignature {
            inputs: vec![
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
            ],
            output: forge::types::ForgeType::Text,
        },
    );
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", sigs);
    assert!(ctx.check(&program).is_ok());
}

#[test]
fn typed_skill_call_rejects_argument_count_mismatch() {
    let source = "use\n  skill.github.create_issue\n\ntask run\n  gives Text\n  do\n    give skill.github.create_issue(\"repo\", \"title\")\n";
    let program = forge::parser::parse(source).unwrap();

    let mut sigs = std::collections::HashMap::new();
    sigs.insert(
        "skill.github.create_issue".into(),
        forge::types::CapabilitySignature {
            inputs: vec![
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
            ],
            output: forge::types::ForgeType::Text,
        },
    );
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", sigs);
    let errs = ctx.check(&program).unwrap_err();
    assert!(errs.iter().any(|err| {
        matches!(
            err,
            forge::resolver::ResolveError::ArgumentCountMismatch { name, expected, actual, .. }
            if name == "skill.github.create_issue" && *expected == 3 && *actual == 2
        )
    }));
}

#[test]
fn typed_skill_call_rejects_argument_type_mismatch() {
    let source = "use\n  skill.github.create_issue\n\ntask run\n  needs title: Number\n  gives Text\n  do\n    give skill.github.create_issue(\"repo\", title, \"body\")\n";
    let program = forge::parser::parse(source).unwrap();

    let mut sigs = std::collections::HashMap::new();
    sigs.insert(
        "skill.github.create_issue".into(),
        forge::types::CapabilitySignature {
            inputs: vec![
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
            ],
            output: forge::types::ForgeType::Text,
        },
    );
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", sigs);
    let errs = ctx.check(&program).unwrap_err();
    assert!(errs.iter().any(|err| {
        matches!(
            err,
            forge::resolver::ResolveError::ArgumentTypeMismatch { name, expected, actual, .. }
            if name == "skill.github.create_issue" && expected == "Text" && actual == "Number"
        )
    }));
}

#[test]
fn typed_skill_loader_parses_capabilities() {
    let dir = create_typed_temp_skill("github", "Manage GitHub issues.");
    let skills = SkillLoader::load_from_dirs(&[dir.path().to_path_buf()]);
    assert_eq!(skills.len(), 1);
    let skill = &skills[0];
    assert_eq!(skill.manifest.capabilities.len(), 2);
    assert!(skill.manifest.legacy_signature.is_none());
    assert_eq!(skill.manifest.capabilities[0].name, "create_issue");
}

// ── #354: create_labeled_issue capability ──────────────────────

#[test]
fn create_labeled_issue_loads_with_four_text_inputs_and_command_executor() {
    let skill = SkillLoader::parse_skill_md(Path::new("skills/github/SKILL.md")).unwrap();
    let cap = skill
        .manifest
        .capabilities
        .iter()
        .find(|c| c.name == "create_labeled_issue")
        .expect("create_labeled_issue capability must be declared");
    assert_eq!(
        cap.signature.inputs.len(),
        4,
        "expected (repo, title, body, labels_csv)"
    );
    for (i, ty) in cap.signature.inputs.iter().enumerate() {
        assert!(
            matches!(ty, forge::types::ForgeType::Text),
            "input {} must be Text, got {:?}",
            i,
            ty
        );
    }
    assert!(
        matches!(cap.signature.output, forge::types::ForgeType::Text),
        "output must be Text"
    );
    let executor = cap
        .executor
        .as_ref()
        .expect("create_labeled_issue must have a deterministic command executor");
    assert!(
        matches!(
            executor.kind,
            forge::runtime::skill::SkillExecutorKind::Command
        ),
        "executor kind must be Command"
    );
    // argv must place the label CSV behind `--label` so `gh` sees one element.
    let joined = executor.argv.join(" ");
    assert!(
        joined.contains("--label") && joined.contains("{labels_csv}"),
        "argv must pipe labels_csv through --label, got: {:?}",
        executor.argv
    );
    // params must be ordered to match FORGE call sites: (repo, title, body, labels_csv).
    assert_eq!(
        executor.params,
        vec![
            "repo".to_string(),
            "title".to_string(),
            "body".to_string(),
            "labels_csv".to_string()
        ]
    );
}

#[test]
fn update_pr_loads_with_four_text_inputs_and_command_executor() {
    let skill = SkillLoader::parse_skill_md(Path::new("skills/github/SKILL.md")).unwrap();
    let cap = skill
        .manifest
        .capabilities
        .iter()
        .find(|c| c.name == "update_pr")
        .expect("update_pr capability must be declared");
    assert_eq!(
        cap.signature.inputs.len(),
        4,
        "expected (repo, selector, title, body)"
    );
    for (i, ty) in cap.signature.inputs.iter().enumerate() {
        assert!(
            matches!(ty, forge::types::ForgeType::Text),
            "input {} must be Text, got {:?}",
            i,
            ty
        );
    }
    assert!(
        matches!(cap.signature.output, forge::types::ForgeType::Text),
        "output must be Text"
    );
    let executor = cap
        .executor
        .as_ref()
        .expect("update_pr must have a deterministic command executor");
    assert!(
        matches!(
            executor.kind,
            forge::runtime::skill::SkillExecutorKind::Command
        ),
        "executor kind must be Command"
    );
    assert_eq!(
        executor.params,
        vec![
            "repo".to_string(),
            "selector".to_string(),
            "title".to_string(),
            "body".to_string()
        ]
    );
    let joined = executor.argv.join(" ");
    assert!(
        joined.contains("pr edit")
            && joined.contains("{selector}")
            && joined.contains("--body")
            && joined.contains("{body}"),
        "argv must repair PR title/body through gh pr edit, got: {:?}",
        executor.argv
    );
}

#[test]
fn create_labeled_issue_accepts_four_text_arguments() {
    let source = "use\n  skill.github.create_labeled_issue\n\ntask run\n  gives Text\n  do\n    give skill.github.create_labeled_issue(\"o/r\", \"title\", \"body\", \"a,b,c\")\n";
    let program = forge::parser::parse(source).unwrap();
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", labeled_issue_sig());
    let result = ctx.check(&program);
    assert!(
        result.is_ok(),
        "4-arg call should typecheck: {:?}",
        result.err()
    );
}

#[test]
fn create_labeled_issue_rejects_three_argument_call() {
    let source = "use\n  skill.github.create_labeled_issue\n\ntask run\n  gives Text\n  do\n    give skill.github.create_labeled_issue(\"o/r\", \"title\", \"body\")\n";
    let program = forge::parser::parse(source).unwrap();
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", labeled_issue_sig());
    let errs = ctx.check(&program).unwrap_err();
    assert!(
        errs.iter().any(|err| matches!(
            err,
            forge::resolver::ResolveError::ArgumentCountMismatch {
                name, expected, actual, ..
            } if name == "skill.github.create_labeled_issue" && *expected == 4 && *actual == 3
        )),
        "expected ArgumentCountMismatch(4, 3), got {:?}",
        errs
    );
}

#[test]
fn create_labeled_issue_rejects_non_text_labels_argument() {
    // Number in the 4th slot where Text (labels_csv) is required.
    let source = "use\n  skill.github.create_labeled_issue\n\ntask run\n  needs labels: Number\n  gives Text\n  do\n    give skill.github.create_labeled_issue(\"o/r\", \"title\", \"body\", labels)\n";
    let program = forge::parser::parse(source).unwrap();
    let ctx = forge::resolver::CheckContext::with_skills("test.forge", labeled_issue_sig());
    let errs = ctx.check(&program).unwrap_err();
    assert!(
        errs.iter().any(|err| matches!(
            err,
            forge::resolver::ResolveError::ArgumentTypeMismatch {
                name, expected, actual, ..
            } if name == "skill.github.create_labeled_issue" && expected == "Text" && actual == "Number"
        )),
        "expected ArgumentTypeMismatch(Text, Number), got {:?}",
        errs
    );
}

fn labeled_issue_sig() -> std::collections::HashMap<String, forge::types::CapabilitySignature> {
    let mut sigs = std::collections::HashMap::new();
    sigs.insert(
        "skill.github.create_labeled_issue".into(),
        forge::types::CapabilitySignature {
            inputs: vec![
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
                forge::types::ForgeType::Text,
            ],
            output: forge::types::ForgeType::Text,
        },
    );
    sigs
}

// ── Full pipeline: skill_finder.forge example ───────────────────

#[tokio::test]
async fn skill_finder_example_validates() {
    let program = parse_file("tests/fixtures/command/skill_finder.forge");
    let filename = "skill_finder.forge";
    let diags = forge::checker::check_all(&program, filename);
    let errs: Vec<_> = diags
        .iter()
        .filter(|d| matches!(d.kind, forge::diagnostic::DiagnosticKind::Error))
        .collect();
    assert!(
        errs.is_empty(),
        "skill_finder.forge should have no checker errors: {:?}",
        errs.iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

// ── #375: skill errors route through when/else instead of crashing ──────

/// Regression for #375: a `skill.*` method that returns `SkillError` must not
/// crash the handler. Instead, the runtime wraps the failure as a
/// zero-confidence `ConfidentValue` so `when sure / else` can route it — the
/// same contract `reason` and `classify` already honor.
#[tokio::test]
async fn skill_error_routes_through_else_instead_of_crashing_handler() {
    use forge::runtime::skill::{
        LoadedSkill, SkillCapability, SkillCapabilityExecutor, SkillExecutorKind, SkillManifest,
    };
    use forge::runtime::skill_executor::SkillExecutor;
    use forge::runtime::skill_registry::SkillRegistry;
    use std::sync::{Arc, Mutex};

    // A capability whose Command executor shells out to `false` — guaranteed
    // non-zero exit ⇒ SkillError::ExecutionFailed. This mirrors the real
    // failure mode described in the issue (`skill.github.check_ci` returning
    // `success: false` on a rate-limited branch with no CI).
    let capability = SkillCapability {
        name: "always_fails".to_string(),
        signature: forge::types::CapabilitySignature {
            inputs: vec![forge::types::ForgeType::Text],
            output: forge::types::ForgeType::Text,
        },
        executor: Some(SkillCapabilityExecutor {
            params: vec!["ignored".to_string()],
            kind: SkillExecutorKind::Command,
            argv: vec!["false".to_string()],
            result: None,
        }),
    };
    let skill = LoadedSkill {
        manifest: SkillManifest {
            name: "testsk".to_string(),
            description: "fixture skill whose only capability always fails".to_string(),
            capabilities: vec![capability],
            legacy_signature: None,
            default_confidence: 0.9,
            timeout_secs: 5,
            allowed_tools: Vec::new(),
        },
        instructions: String::new(),
        path: std::path::PathBuf::from("/tmp/testsk-375"),
    };
    let mut registry = SkillRegistry::new();
    registry.register(skill);
    let shared_registry = Arc::new(Mutex::new(registry));

    let mock = MockProvider::new("mock").with_default("mock");
    let providers = mock_registry(mock);
    let skill_executor = Arc::new(SkillExecutor::new(providers.clone(), shared_registry));

    let source = r#"task run_bad
  gives Text
  do
    result = skill.testsk.always_fails("ignored")
    when result.sure -> give "SHOULD_NOT_REACH"
    else -> give "ROUTED_THROUGH_ELSE"

fn main
  say run_bad()
"#;
    let program = forge::parser::parse(source).expect("program should parse");

    let executor = TaskExecutor::new(program, providers, None).with_skill_executor(skill_executor);
    let result = executor.run().await;

    // Before #375 fix: the handler crashed with FlowError("skill.testsk.always_fails: ...")
    // and `executor.run()` returned Err(...). After the fix, skill failures are
    // demoted to low-confidence values so the handler keeps running.
    assert!(
        result.is_ok(),
        "skill failure must not crash the handler (#375): {:?}",
        result.err()
    );

    let outputs = executor.outputs();
    assert!(
        outputs.iter().any(|o| o.contains("ROUTED_THROUGH_ELSE")),
        "skill failure should route through else branch, got: {:?}",
        outputs
    );
    assert!(
        !outputs.iter().any(|o| o.contains("SHOULD_NOT_REACH")),
        "sure branch must not fire when skill failed, got: {:?}",
        outputs
    );
}

// ── Trace identity: skills inherit the calling agent (#682) ────────────────

fn build_agent_system(
    source: &str,
    providers: Arc<ProviderRegistry>,
    skill_executor: Arc<SkillExecutor>,
    tracer: &Tracer,
) -> forge::runtime::system::SystemRuntime {
    let program = forge::parser::parse(source).expect("program should parse");
    TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_skill_executor(skill_executor)
        .build_system_runtime()
        .expect("system should build")
        .expect("program should declare a system")
}

fn llm_frames(tracer: &Tracer) -> Vec<(String, serde_json::Value)> {
    tracer
        .captured_log()
        .into_iter()
        .filter(|(name, _)| name == "llm_request" || name == "llm_response")
        .collect()
}

#[tokio::test]
async fn agent_skill_llm_frames_carry_the_calling_agent_identity() {
    let skill_dir = create_llm_skill("echo", &["Read"]);
    let providers = mock_registry(MockProvider::new("mock").with_default("skill result"));
    let skill_executor = Arc::new(SkillExecutor::new(
        providers.clone(),
        registry_for_dir(&skill_dir),
    ));
    let tracer = Tracer::with_capture();
    let runtime = build_agent_system(
        r#"
use
  skill.echo.invoke

agent worker
  on start
    result = skill.echo.invoke("hello")
    say result

system s
  use
    w: worker
"#,
        providers,
        skill_executor,
        &tracer,
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system should finish")
        .expect("system should succeed");

    let frames = llm_frames(&tracer);
    assert_eq!(
        frames.len(),
        2,
        "one simple completion emits a request and a response: {frames:?}"
    );
    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 1, "expected one agent bucket");
    let agent = &snapshot.by_agent[0];
    for (name, frame) in &frames {
        assert_eq!(
            frame["instance_id"],
            agent.identity.instance_id.to_string(),
            "{name} must carry the calling agent's instance_id: {frame}"
        );
        assert_eq!(
            frame["attempt"], agent.identity.attempt,
            "{name} must carry the calling agent's attempt: {frame}"
        );
        assert_eq!(frame["agent"], "worker");
    }
    assert_eq!(agent.bucket.llm_calls, 1);
    assert_eq!(
        snapshot.outside_agent.llm_calls, 0,
        "an agent's skill call must not be counted outside the agent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_agents_keep_their_own_skill_attribution() {
    let skill_dir = create_llm_skill("shared", &["Read"]);
    let barrier = Arc::new(Barrier::new(2));
    let mut registry = ProviderRegistry::new("mock");
    registry.register(
        "mock",
        Arc::new(BarrierProvider {
            name: "mock".to_string(),
            caps: ProviderCapabilities::default(),
            barrier,
        }),
    );
    let providers = Arc::new(registry);
    let skill_executor = Arc::new(SkillExecutor::new(
        providers.clone(),
        registry_for_dir(&skill_dir),
    ));
    let tracer = Tracer::with_capture();
    let runtime = build_agent_system(
        r#"
use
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
        skill_executor,
        &tracer,
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("both concurrent skill calls should complete without deadlock")
        .expect("system should succeed");

    let log = tracer.captured_log();
    let requests: std::collections::HashMap<String, serde_json::Value> = log
        .iter()
        .filter(|(name, _)| name == "llm_request")
        .map(|(_, frame)| {
            (
                frame["request_id"].as_str().unwrap().to_string(),
                frame.clone(),
            )
        })
        .collect();
    let responses: Vec<&serde_json::Value> = log
        .iter()
        .filter(|(name, _)| name == "llm_response")
        .map(|(_, frame)| frame)
        .collect();
    assert_eq!(requests.len(), 2, "both agents must request the skill LLM");
    assert_eq!(responses.len(), 2, "every request must have a response");

    let mut request_instances = Vec::new();
    for request in requests.values() {
        request_instances.push(request["instance_id"].as_str().unwrap().to_string());
    }
    request_instances.sort();
    request_instances.dedup();
    assert_eq!(
        request_instances.len(),
        2,
        "the two agents must be distinct instances"
    );

    for response in &responses {
        let request_id = response["request_id"].as_str().unwrap();
        let request = requests
            .get(request_id)
            .unwrap_or_else(|| panic!("response for unknown request {request_id}: {response}"));
        assert_eq!(
            response["instance_id"], request["instance_id"],
            "response must carry the identity of the agent that made request {request_id}"
        );
        assert_eq!(response["agent"], request["agent"]);
        assert_eq!(response["attempt"], request["attempt"]);
    }

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 2);
    for agent in &snapshot.by_agent {
        assert_eq!(
            agent.bucket.llm_calls, 1,
            "each agent bucket must count its own skill call"
        );
    }
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}

#[tokio::test]
async fn skill_from_main_has_no_identity_and_counts_outside_agent() {
    let skill_dir = create_llm_skill("echo", &["Read"]);
    let providers = mock_registry(MockProvider::new("mock").with_default("from main"));
    let skill_executor = Arc::new(SkillExecutor::new(
        providers.clone(),
        registry_for_dir(&skill_dir),
    ));
    let tracer = Tracer::with_capture();
    let program = forge::parser::parse(
        r#"
use
  skill.echo.invoke

fn main
  result = skill.echo.invoke("hello")
  say result
"#,
    )
    .expect("program should parse");
    let executor = TaskExecutor::new(program, providers, Some(tracer.clone()))
        .with_skill_executor(skill_executor)
        .with_stdout_echo(false);

    executor.run().await.expect("main should succeed");

    let frames = llm_frames(&tracer);
    assert_eq!(frames.len(), 2);
    for (name, frame) in &frames {
        assert!(
            frame.get("instance_id").is_none(),
            "{name} outside an agent must not carry instance_id: {frame}"
        );
        assert!(
            frame.get("attempt").is_none(),
            "{name} outside an agent must not carry attempt: {frame}"
        );
    }
    let snapshot = tracer.stats().snapshot();
    assert!(snapshot.by_agent.is_empty());
    assert_eq!(snapshot.outside_agent.llm_calls, 1);
}

#[tokio::test]
async fn agent_tool_loop_skill_attributes_every_turn() {
    let skill_dir = create_llm_skill("loopy", &["Bash"]);
    let bash_tool_call = ToolCallRequest {
        id: "call_1".to_string(),
        name: "bash_exec".to_string(),
        arguments: serde_json::json!({"command": "echo hi"}),
    };
    let mock = MockProvider::new("mock")
        .with_responses_sequence(vec![
            String::new(),
            String::new(),
            "final answer".to_string(),
        ])
        .with_tool_call_sequence(vec![vec![bash_tool_call.clone()], vec![bash_tool_call]]);
    let providers = mock_registry(mock);
    let skill_executor = Arc::new(SkillExecutor::new(
        providers.clone(),
        registry_for_dir(&skill_dir),
    ));
    let tracer = Tracer::with_capture();
    let runtime = build_agent_system(
        r#"
use
  skill.loopy.invoke

agent worker
  on start
    result = skill.loopy.invoke("go")
    say result

system s
  use
    w: worker
"#,
        providers,
        skill_executor,
        &tracer,
    );

    tokio::time::timeout(Duration::from_secs(5), runtime.start())
        .await
        .expect("system should finish")
        .expect("system should succeed");

    let frames = llm_frames(&tracer);
    let requests = frames
        .iter()
        .filter(|(name, _)| name == "llm_request")
        .count();
    let responses = frames
        .iter()
        .filter(|(name, _)| name == "llm_response")
        .count();
    assert_eq!(requests, 3, "two tool turns plus the final turn");
    assert_eq!(responses, 3);

    let snapshot = tracer.stats().snapshot();
    assert_eq!(snapshot.by_agent.len(), 1);
    let agent = &snapshot.by_agent[0];
    for (name, frame) in &frames {
        assert_eq!(
            frame["instance_id"],
            agent.identity.instance_id.to_string(),
            "{name} must carry the agent identity on every tool-loop turn: {frame}"
        );
        assert_eq!(frame["attempt"], agent.identity.attempt);
    }
    assert_eq!(agent.bucket.llm_calls, 3);
    assert_eq!(snapshot.outside_agent.llm_calls, 0);
}
