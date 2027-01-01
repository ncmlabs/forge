// #880: an agent that fails on every start restarts at most 10 times in
// 5 seconds through the real binary. The crash fires before `say`, so
// restarts are counted from the trace: one `AgentStarted` per start,
// the first of which is the initial start.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::Duration;

const ALWAYS_FAILING: &str = r#"agent worker
  on start
    requires 1 == 2 on fail: crash
    say "done"

warden supervisor
  manages [worker]
  on crash: restart, self

system jobs
  use
    worker: worker
"#;

fn starts_in(seconds: u64) -> usize {
    let dir = tempfile::tempdir().expect("tempdir");
    let program = dir.path().join("always_failing.forge");
    std::fs::write(&program, ALWAYS_FAILING).expect("write program");
    let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["run", program.to_str().expect("program path")])
        .current_dir(dir.path())
        .env("FORGE_MOCK", "1")
        .env("FORGE_TRACE", "1")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_CONFIG")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forge binary");
    std::thread::sleep(Duration::from_secs(seconds));
    child.kill().expect("kill forge binary");
    let _ = child.wait();
    let mut trace = String::new();
    child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut trace)
        .expect("read trace");
    trace.matches(r#""event":"AgentStarted""#).count()
}

#[test]
fn always_failing_agent_restarts_at_most_ten_times_in_five_seconds() {
    let starts = starts_in(5);
    // The initial start plus at most 10 restarts.
    assert!(
        starts >= 2,
        "expected at least one restart, got {starts} starts"
    );
    assert!(
        starts <= 11,
        "expected at most 10 restarts in 5 seconds, got {starts} starts"
    );
}
