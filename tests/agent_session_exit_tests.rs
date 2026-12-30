// Session processes started by spawned, system, pool and warden-restarted
// agents must stop when the program exits (#803). Each case runs the real
// `forge` binary in its own process, so the process-wide exit-stop list is
// never shared with another test.

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

async fn run_forge(
    root: &Path,
    bin: Option<&Path>,
    program: &str,
    envs: &[(&str, &str)],
) -> Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .arg("run")
        .arg(program)
        .current_dir(root)
        .kill_on_drop(true);
    if let Some(bin) = bin {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", bin.display()));
    }
    for key in [
        "FORGE_CONFIG",
        "FORGE_APP_CONFIG",
        "FORGE_PROVIDER",
        "FORGE_MOCK",
        "FORGE_BUDGET",
        "FORGE_OUTPUT",
        "FORGE_TRACE",
        "FORGE_STORAGE_ROOT",
        "FORGE_HANDLER_TIMEOUT_SECS",
    ] {
        command.env_remove(key);
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .unwrap_or_else(|_| panic!("forge run {program} timed out"))
        .unwrap_or_else(|e| panic!("failed to run forge: {e}"))
}

fn write_config(root: &Path) {
    fs::write(
        root.join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .unwrap();
}

#[cfg(unix)]
struct Case {
    root: tempfile::TempDir,
    bin: std::path::PathBuf,
    pids: std::path::PathBuf,
}

#[cfg(unix)]
impl Case {
    fn new(program_name: &str, source: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let pids = root.path().join("pids.txt");
        let script = format!(
            "#!/bin/sh\necho $$ >> '{}'\nexec sleep 600\n",
            pids.display()
        );
        let script_path = bin.join("slowagent");
        fs::write(&script_path, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        write_config(root.path());
        fs::write(root.path().join(program_name), source).unwrap();
        Self { root, bin, pids }
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn pids(&self, output: &Output) -> Vec<i32> {
        let text = fs::read_to_string(&self.pids).unwrap_or_else(|e| {
            panic!(
                "pid file missing: {e}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        let mut pids: Vec<i32> = text
            .lines()
            .map(|line| line.trim().parse().expect("pid is a number"))
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }
}

#[cfg(unix)]
struct PidGuard {
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl PidGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }
}

#[cfg(unix)]
impl Drop for PidGuard {
    fn drop(&mut self) {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        for pid in text
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(unix)]
async fn assert_all_gone(pids: &[i32]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let alive: Vec<i32> = pids
            .iter()
            .copied()
            .filter(|pid| unsafe { libc::kill(*pid, 0) } == 0)
            .collect();
        if alive.is_empty() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("session process(es) still running: {alive:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
const ISSUE_PROGRAM: &str = r#"agent runner
  on start
    result = try session "x" agent "slowagent" prompt "hi" or "failed"
    say "after"

flow two
  gives Text
  stage a
    spawn runner as "r"
    give "a"
  stage b
    w = command "sleep 2"
    if w.success
      say "slept"
    v = knowledge.open(id: "nope", max_tokens: 5)
    when v.sure -> give "b"
    else -> give "b"

fn main
  r = try two() or "flow failed"
  say r
"#;

#[cfg(unix)]
#[tokio::test]
async fn spawned_agent_session_stops_when_program_ends() {
    let case = Case::new("issue.forge", ISSUE_PROGRAM);
    let _guard = PidGuard::new(case.pids.clone());
    let output = run_forge(case.root(), Some(&case.bin), "issue.forge", &[]).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let pids = case.pids(&output);
    assert!(!pids.is_empty(), "the session process never started");
    assert_all_gone(&pids).await;
}

#[cfg(unix)]
const SYSTEM_TERMINAL_ERROR_PROGRAM: &str = r#"event Probe
  n: Number

agent runner
  on start
    result = try session "sys" agent "slowagent" prompt "hi" or "failed"

agent worker
  subscribe Probe
  on start
    emit Probe(n: 1)
  on Probe(n: Number)
    exec "i=0; while [ ! -f pids.txt ] && [ $i -lt 500 ]; do i=$((i+1)); sleep 0.01; done"
    x = 1 / 0

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 0 per 10s then escalate

system term
  use
    r: runner
    w: worker
"#;

#[cfg(unix)]
#[tokio::test]
async fn system_agent_session_stops_when_run_ends_with_terminal_error() {
    let case = Case::new("term.forge", SYSTEM_TERMINAL_ERROR_PROGRAM);
    let _guard = PidGuard::new(case.pids.clone());
    let output = run_forge(case.root(), Some(&case.bin), "term.forge", &[]).await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let pids = case.pids(&output);
    assert!(!pids.is_empty(), "the session process never started");
    assert_all_gone(&pids).await;
}

#[cfg(unix)]
const POOL_WORKER_PROGRAM: &str = r#"agent worker
  on work
    result = try session "pool" agent "slowagent" prompt "hi" or "failed"
    give result

pool team
  workers: worker * 1
  strategy: fastest
  timeout: 1s

fn main
  r = try team.send("work", "hi") or "pool failed"
  say r
"#;

#[cfg(unix)]
#[tokio::test]
async fn pool_worker_session_stops_when_program_ends() {
    let case = Case::new("pool.forge", POOL_WORKER_PROGRAM);
    let _guard = PidGuard::new(case.pids.clone());
    let output = run_forge(case.root(), Some(&case.bin), "pool.forge", &[]).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let pids = case.pids(&output);
    assert!(!pids.is_empty(), "the session process never started");
    assert_all_gone(&pids).await;
}

#[cfg(unix)]
const WARDEN_RESTART_PROGRAM: &str = r#"event Kickoff
  n: Number

agent worker
  subscribe Kickoff
  on start
    emit Kickoff(n: 1)
  on Kickoff(n: Number)
    result = try session "ward" agent "slowagent" prompt "hi" or "failed"

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 2 per 10s then escalate

system warded
  use
    w: worker
"#;

#[cfg(unix)]
#[tokio::test]
async fn warden_restarted_agent_sessions_stop_when_program_ends() {
    let case = Case::new("ward.forge", WARDEN_RESTART_PROGRAM);
    let _guard = PidGuard::new(case.pids.clone());
    let output = run_forge(
        case.root(),
        Some(&case.bin),
        "ward.forge",
        &[("FORGE_HANDLER_TIMEOUT_SECS", "1")],
    )
    .await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let pids = case.pids(&output);
    assert_eq!(
        pids.len(),
        2,
        "the restarted agent must have started a second session: {pids:?}"
    );
    assert_all_gone(&pids).await;
}

#[cfg(unix)]
const WOKEN_AGENT_PROGRAM: &str = r#"event Tick
  n: Number

event Hold
  n: Number

states Phase
  waiting -> ready
  ready -> done
  done -> waiting

agent worker
  lifecycle: Phase
  memory persistent
    note: Text
  schedule check
    when: every 1s
    mode: wake
    emit: Tick
    precision: high
  subscribe Tick
  on start
    requires lifecycle == waiting on fail: silent
    transition to ready
    retire
  on Tick(n: Number)
    result = try session "wake" agent "slowagent" prompt "hi" or "failed"

agent keeper
  timer wait: 3s
  subscribe Hold
  on start
    start wait
  on wait.expired
    retire

system woken
  use
    w: worker
    k: keeper
"#;

#[cfg(unix)]
#[tokio::test]
async fn woken_agent_sessions_stop_when_program_ends() {
    let case = Case::new("wake.forge", WOKEN_AGENT_PROGRAM);
    let _guard = PidGuard::new(case.pids.clone());
    let storage = case.root().join("storage");
    let output = run_forge(
        case.root(),
        Some(&case.bin),
        "wake.forge",
        &[
            ("FORGE_STORAGE_ROOT", storage.to_str().unwrap()),
            ("HOME", case.root().to_str().unwrap()),
            ("FORGE_HANDLER_TIMEOUT_SECS", "1"),
        ],
    )
    .await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let pids = case.pids(&output);
    assert!(!pids.is_empty(), "the woken agent's session never started");
    assert_all_gone(&pids).await;
}

#[tokio::test]
async fn program_without_a_session_creates_no_forge_data() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    fs::write(dir.path().join("plain.forge"), "fn main\n  say \"ok\"\n").unwrap();
    let output = run_forge(dir.path(), None, "plain.forge", &[]).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dir.path().join(".forge-data").exists(),
        "a program without a session must not create .forge-data"
    );
}
