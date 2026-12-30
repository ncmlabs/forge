// proc.exit (#747): real `forge` binary behavior on run, JSON output,
// cleanup, and serving requests.

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

fn write_config(root: &Path) {
    fs::write(
        root.join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .unwrap();
}

fn write_program(root: &Path, name: &str, source: &str) {
    fs::write(root.join(name), source).unwrap();
}

async fn run_forge(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command.args(args).current_dir(root).kill_on_drop(true);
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
        .unwrap_or_else(|_| panic!("forge {:?} timed out", args))
        .unwrap_or_else(|e| panic!("failed to run forge: {e}"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        text(&output.stdout),
        text(&output.stderr)
    );
}

#[tokio::test]
async fn fn_main_proc_exit_ends_with_code_and_no_error_text() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "exit.forge",
        "fn main\n  say \"before\"\n  proc.exit(7)\n  say \"after\"\n",
    );

    let output = run_forge(dir.path(), &["run", "exit.forge"], &[]).await;

    assert_exit(&output, 7);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(stdout.lines().any(|line| line == "before"), "{stdout}");
    assert!(
        !stdout.contains("after"),
        "say after proc.exit ran: {stdout}"
    );
    assert!(
        !stderr.contains("runtime error") && !stderr.contains("proc.exit"),
        "proc.exit must not be reported as an error: {stderr}"
    );
}

#[tokio::test]
async fn try_or_does_not_catch_proc_exit() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "try.forge",
        r#"task inner
  gives Text
  do
    say "in task"
    proc.exit(7)
    give "ok"

fn main
  r = try inner() or "caught"
  say r
"#,
    );

    let output = run_forge(dir.path(), &["run", "try.forge"], &[]).await;

    assert_exit(&output, 7);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("in task"), "{stdout}");
    assert!(
        !stdout.contains("caught"),
        "try/or caught proc.exit: {stdout}"
    );
}

#[tokio::test]
async fn pool_worker_proc_exit_ends_run_and_skips_fallback() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "pool.forge",
        r#"agent worker
  on work
    say "worker"
    proc.exit(7)

task backup
  gives Text
  do
    say "fallback ran"
    give "fallback value"

pool team
  workers: worker * 1
  strategy: fastest
  timeout: 10s
  fallback: backup

fn main
  r = try team.send("work", "x") or "pool failed"
  say r
"#,
    );

    let output = run_forge(dir.path(), &["run", "pool.forge"], &[]).await;

    assert_exit(&output, 7);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("worker"), "{stdout}");
    assert!(
        !stdout.contains("fallback ran") && !stdout.contains("pool failed"),
        "pool fallback or try/or handled proc.exit: {stdout}"
    );
}

#[tokio::test]
async fn spawned_agent_proc_exit_ends_run_with_code() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "spawn.forge",
        r#"agent worker
  on start
    say "spawned"
    proc.exit(7)

fn main
  spawn worker as "w"
  say "main"
"#,
    );

    let output = run_forge(dir.path(), &["run", "spawn.forge"], &[]).await;

    assert_exit(&output, 7);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(stdout.contains("spawned"), "{stdout}");
    assert!(
        !stderr.contains("runtime error") && !stderr.contains("proc.exit"),
        "{stderr}"
    );
}

#[tokio::test]
async fn system_agent_proc_exit_ends_system_with_code() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "system.forge",
        r#"agent worker
  on start
    say "agent-start"
    proc.exit(7)

system demo
  use
    w: worker
"#,
    );

    let output = run_forge(dir.path(), &["run", "system.forge"], &[]).await;

    assert_exit(&output, 7);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(stdout.contains("agent-start"), "{stdout}");
    assert!(
        !stderr.contains("unsupervised agent") && !stderr.contains("runtime error"),
        "system treated proc.exit as an agent failure: {stderr}"
    );
}

#[tokio::test]
async fn warded_system_agent_proc_exit_does_not_restart_or_escalate() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "warded.forge",
        r#"agent worker
  on start
    say "agent-start"
    proc.exit(7)

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 2 per 10s then escalate

system demo
  use
    w: worker
"#,
    );

    let output = run_forge(dir.path(), &["run", "--json", "warded.forge"], &[]).await;

    assert_exit(&output, 7);
    let stderr = text(&output.stderr);
    for needle in [
        "[warden]",
        "escalat",
        "restart",
        "signal",
        "CIRCUIT BREAKER",
        "runtime error",
        "unsupervised agent",
    ] {
        assert!(
            !stderr.contains(needle),
            "warden handled proc.exit ({needle}): {stderr}"
        );
    }
    let doc: serde_json::Value =
        serde_json::from_str(text(&output.stdout).trim()).expect("json envelope");
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["error"]["message"], "proc.exit(7)");
    assert_eq!(
        doc["data"]["summary"]["warden_events"], 0,
        "no warden action may be traced: {}",
        doc["data"]["summary"]
    );
    let outputs = doc["data"]["output"].as_array().expect("output array");
    assert_eq!(
        outputs
            .iter()
            .filter(|line| line.as_str() == Some("agent-start"))
            .count(),
        1,
        "the agent must not be restarted: {outputs:?}"
    );
}

#[tokio::test]
async fn json_envelope_proc_exit_zero_is_success() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "zero.forge",
        "fn main\n  say \"zero\"\n  proc.exit(0)\n",
    );

    let output = run_forge(dir.path(), &["run", "--json", "zero.forge"], &[]).await;

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    let doc: serde_json::Value =
        serde_json::from_str(text(&output.stdout).trim()).expect("json envelope");
    assert_eq!(doc["status"], "success");
    assert_eq!(doc["data"]["output"], serde_json::json!(["zero"]));
    assert!(doc["error"].is_null());
}

#[tokio::test]
async fn json_envelope_proc_exit_nonzero_is_error_with_output_so_far() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "seven.forge",
        "fn main\n  say \"before\"\n  proc.exit(7)\n  say \"after\"\n",
    );

    let output = run_forge(dir.path(), &["run", "--json", "seven.forge"], &[]).await;

    assert_exit(&output, 7);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    let doc: serde_json::Value =
        serde_json::from_str(text(&output.stdout).trim()).expect("json envelope");
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["data"]["output"], serde_json::json!(["before"]));
    assert_eq!(doc["error"]["message"], "proc.exit(7)");
}

#[cfg(unix)]
struct TempCase {
    root: tempfile::TempDir,
    bin: std::path::PathBuf,
    pids: std::path::PathBuf,
    bg_pid: std::path::PathBuf,
}

#[cfg(unix)]
impl TempCase {
    fn new(program_name: &str, source: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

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
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();

        let bg_pid = root.path().join("bg.pid");
        fs::write(
            root.path().join("bgrunner.sh"),
            format!("echo $$ > '{}'\nexec sleep 600\n", bg_pid.display()),
        )
        .unwrap();

        write_config(root.path());
        write_program(root.path(), program_name, source);
        Self {
            root,
            bin,
            pids,
            bg_pid,
        }
    }
}

#[cfg(unix)]
struct PidGuard {
    paths: Vec<std::path::PathBuf>,
}

#[cfg(unix)]
impl PidGuard {
    fn new(paths: Vec<std::path::PathBuf>) -> Self {
        Self { paths }
    }
}

#[cfg(unix)]
impl Drop for PidGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            let Ok(text) = fs::read_to_string(path) else {
                continue;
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
            panic!("process(es) still running: {alive:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
fn read_pids(path: &Path, output: &Output) -> Vec<i32> {
    let contents = fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "pid file {} missing: {e}\nstdout: {}\nstderr: {}",
            path.display(),
            text(&output.stdout),
            text(&output.stderr)
        )
    });
    let mut pids: Vec<i32> = contents
        .lines()
        .map(|line| line.trim().parse().expect("pid is a number"))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(unix)]
#[tokio::test]
async fn proc_exit_stops_open_session_and_background_command() {
    let case = TempCase::new(
        "cleanup.forge",
        r#"agent session_holder
  on start
    result = try session "x" agent "slowagent" prompt "hi" or "failed"

agent exiter
  on start
    handle = command "sh bgrunner.sh" background true
    exec "i=0; while [ ! -f pids.txt ] || [ ! -f bg.pid ]; do i=$((i+1)); [ $i -ge 500 ] && exit 1; sleep 0.01; done"
    say "exiting"
    proc.exit(7)

system demo
  use
    s: session_holder
    e: exiter
"#,
    );
    let _guard = PidGuard::new(vec![case.pids.clone(), case.bg_pid.clone()]);
    let path_env = format!(
        "{}:{}",
        case.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = run_forge(
        case.root.path(),
        &["run", "cleanup.forge"],
        &[("PATH", &path_env)],
    )
    .await;

    assert_exit(&output, 7);
    assert!(
        text(&output.stdout).contains("exiting"),
        "{}",
        text(&output.stdout)
    );
    let session_pids = read_pids(&case.pids, &output);
    let bg_pids = read_pids(&case.bg_pid, &output);
    assert!(!session_pids.is_empty(), "session never started");
    assert!(!bg_pids.is_empty(), "background command never started");
    assert_all_gone(&session_pids).await;
    assert_all_gone(&bg_pids).await;
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

async fn wait_for_http(child: &mut tokio::process::Child, port: u16) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("forge serve exited before listening: {status}");
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge serve did not accept connections");
}

#[tokio::test]
async fn serve_request_proc_exit_fails_naming_proc_exit_and_server_stays_up() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    write_program(
        dir.path(),
        "server.forge",
        r#"#! boundary: server

endpoint die() -> Text
  proc.exit(7)

endpoint health() -> Text
  give "ok"
"#,
    );

    let port = free_port();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_forge"))
        .arg("serve")
        .arg("server.forge")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .current_dir(dir.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn forge serve");
    wait_for_http(&mut child, port).await;

    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/die"))
        .send()
        .await
        .expect("die request");
    assert_eq!(response.status(), 500);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("proc.exit"),
        "request error must name proc.exit: {body}"
    );

    let health = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");
    assert!(
        child.try_wait().expect("poll server").is_none(),
        "the server must stay alive after proc.exit in a request"
    );

    let _ = child.kill().await;
    let _ = child.wait().await;
}
