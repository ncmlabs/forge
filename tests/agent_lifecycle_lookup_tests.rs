// `forge send` and `forge agent` resolve an agent's lifecycle through
// `compose::find_states` (#839): the block named by `lifecycle:`, never the
// first `states` block in the file.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const BLOCKS: [&str; 2] = [
    r#"states First
  a -> a

states Second
  x -> y
  y -> x
"#,
    r#"states Second
  x -> y
  y -> x

states First
  a -> a
"#,
];

const AGENT: &str = r#"
agent worker
  lifecycle: Second
  on go
    requires lifecycle == x on fail: give "refused"
    transition to y
    give "moved"
"#;

const NO_LIFECYCLE: &str = r#"states First
  a -> a

agent worker
  on go
    transition to a
    give "moved"
"#;

fn forge(dir: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .current_dir(dir)
        .args(args)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env("FORGE_STORAGE_ROOT", dir.join("storage"))
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_TRACE");
    if let Some(input) = stdin {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("failed to execute forge binary");
        child
            .stdin
            .as_mut()
            .expect("child stdin")
            .write_all(input.as_bytes())
            .expect("write child stdin");
        child
            .wait_with_output()
            .expect("failed to execute forge binary")
    } else {
        command.output().expect("failed to execute forge binary")
    }
}

fn write(dir: &Path, name: &str, source: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, source).expect("write program");
    path.to_string_lossy().into_owned()
}

#[test]
fn send_uses_lifecycle_states_block_in_both_orders() {
    for (index, blocks) in BLOCKS.iter().enumerate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = write(
            dir.path(),
            &format!("two_{index}.forge"),
            &format!("{blocks}{AGENT}"),
        );
        let output = forge(dir.path(), &["send", &program, "go"], None);
        assert_eq!(
            output.status.code(),
            Some(0),
            "send order {index} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("moved"),
            "send order {index} must print moved: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn agent_uses_lifecycle_states_block_in_both_orders() {
    for (index, blocks) in BLOCKS.iter().enumerate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = write(
            dir.path(),
            &format!("two_{index}.forge"),
            &format!("{blocks}{AGENT}"),
        );
        let output = forge(dir.path(), &["agent", &program], Some("go\nquit\n"));
        assert_eq!(
            output.status.code(),
            Some(0),
            "agent order {index} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("moved"),
            "agent order {index} must print moved: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn send_agent_without_lifecycle_gets_no_states() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = write(dir.path(), "no_lifecycle.forge", NO_LIFECYCLE);
    let output = forge(dir.path(), &["send", &program, "go"], None);
    assert_eq!(
        output.status.code(),
        Some(1),
        "send without lifecycle must fail the transition, stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("transition without lifecycle"),
        "send without lifecycle stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("moved"),
        "send without lifecycle must not run the first states block: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn agent_repl_without_lifecycle_gets_no_states() {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = write(dir.path(), "no_lifecycle.forge", NO_LIFECYCLE);
    let output = forge(dir.path(), &["agent", &program], Some("go\nquit\n"));
    assert_eq!(
        output.status.code(),
        Some(0),
        "agent REPL without lifecycle stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("transition without lifecycle"),
        "agent REPL without lifecycle stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("moved"),
        "agent REPL without lifecycle must not run the first states block: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}
