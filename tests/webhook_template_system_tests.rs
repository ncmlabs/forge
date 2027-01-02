//! Issue #776: wake blocks only run under a `system`; the webhook-bot template
//! binds its agent, and servers warn once per unused agent wake block kind.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;

const WARN_SOURCE: &str = r#"#! boundary: server

event Triggered
  value: Text

event Inbound
  id: Text
  value: Text

agent orphan
  schedule beat
    when: every 1h
    mode: wake
    emit: Triggered
  webhook hook
    mode: wake
    emit: Triggered
  on Triggered(value: Text)
    say "orphan:{value}"

agent matcher
  memory persistent
    id: Text
  correlate on Inbound.id
    mode: wake
    emit: Triggered
  on Triggered(value: Text)
    say "matcher:{value}"

endpoint health() -> Text
  give "ok"
"#;

const BROKEN_SYSTEM_SOURCE: &str = r#"#! boundary: server

event Triggered
  value: Text

agent orphan
  schedule beat
    when: every 1h
    mode: wake
    emit: Triggered
  webhook hook
    mode: wake
    emit: Triggered
  on Triggered(value: Text)
    say "orphan:{value}"

system broken
  use
    x: missing

endpoint health() -> Text
  give "ok"
"#;

fn forge_command(cwd: &Path, storage_root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(cwd)
        .env("HOME", cwd)
        .env("FORGE_STORAGE_ROOT", storage_root)
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_BUDGET")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY");
    cmd
}

fn serve_command(project: &Path, storage_root: &Path, port: u16) -> Command {
    let mut cmd = forge_command(project, storage_root);
    cmd.args([
        "serve",
        "main.forge",
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    cmd
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

struct RunningServer {
    child: Child,
    stdout: tokio::io::Lines<BufReader<ChildStdout>>,
    stderr_rx: mpsc::UnboundedReceiver<String>,
    stderr_task: tokio::task::JoinHandle<String>,
}

impl RunningServer {
    async fn start(mut cmd: Command) -> Self {
        let mut child = cmd.spawn().expect("spawn forge serve");
        let stdout = child.stdout.take().expect("server stdout");
        let stderr = child.stderr.take().expect("server stderr");
        let (stderr_tx, stderr_rx) = mpsc::unbounded_channel();
        let stderr_task = tokio::spawn(async move {
            let mut text = String::new();
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                text.push_str(&line);
                text.push('\n');
                let _ = stderr_tx.send(line);
            }
            text
        });
        Self {
            child,
            stdout: BufReader::new(stdout).lines(),
            stderr_rx,
            stderr_task,
        }
    }

    async fn wait_stdout(&mut self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut seen = String::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.stdout.next_line()).await {
                Ok(Ok(Some(line))) => {
                    seen.push_str(&line);
                    seen.push('\n');
                    if line.contains(needle) {
                        return line;
                    }
                }
                Ok(Ok(None)) => panic!("server stdout ended before '{needle}'; seen:\n{seen}"),
                Ok(Err(e)) => panic!("read server stdout: {e}; seen:\n{seen}"),
                Err(_) => panic!("timed out waiting for '{needle}'; seen:\n{seen}"),
            }
        }
    }

    async fn wait_stderr(&mut self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut seen = String::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.stderr_rx.recv()).await {
                Ok(Some(line)) => {
                    seen.push_str(&line);
                    seen.push('\n');
                    if line.contains(needle) {
                        return line;
                    }
                }
                Ok(None) => panic!("server stderr ended before '{needle}'; seen:\n{seen}"),
                Err(_) => panic!("timed out waiting for stderr '{needle}'; seen:\n{seen}"),
            }
        }
    }

    async fn wait_ready(&mut self, port: u16, ready_stderr: Option<&str>) {
        self.wait_stdout("Listening on", Duration::from_secs(15))
            .await;
        // Wait for an HTTP answer, not merely a connection: a connection can
        // succeed against another test's server that inherited the
        // `free_port` probe, or against the backlog before the accept loop
        // runs. Any HTTP response (including the fallback 404 for this
        // probe path) proves the server is answering.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = self.child.try_wait().expect("poll server") {
                    let mut stderr = String::new();
                    while let Ok(line) = self.stderr_rx.try_recv() {
                        stderr.push_str(&line);
                        stderr.push('\n');
                    }
                    panic!(
                        "server exited before answering an HTTP request on port {port}: {status:?}; stderr:\n{stderr}"
                    );
                }
                if reqwest::get(format!("http://127.0.0.1:{port}/__forge_probe"))
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for server to answer an HTTP request");
        if let Some(needle) = ready_stderr {
            self.wait_stderr(needle, Duration::from_secs(15)).await;
        }
    }

    async fn stop(mut self) -> String {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        self.stderr_task.await.expect("stderr reader task")
    }
}

fn write_warn_project(dir: &Path, source: &str) {
    std::fs::create_dir_all(dir).expect("create project dir");
    std::fs::write(dir.join("main.forge"), source).expect("write program");
    std::fs::write(
        dir.join("forge.config.toml"),
        r#"[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"
"#,
    )
    .expect("write config");
}

#[tokio::test]
async fn scaffolded_webhook_template_serves_signed_wake_and_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage_root = dir.path().join("storage");
    let project = dir.path().join("demo");

    let init = forge_command(dir.path(), &storage_root)
        .args(["init", "demo", "--template", "webhook-bot"])
        .output()
        .await
        .expect("forge init");
    assert!(
        init.status.success(),
        "forge init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let main = project.join("main.forge");
    // A checkout on Windows can give the template CRLF line ends.
    let expected = std::fs::read_to_string(project.join("expected.txt"))
        .expect("read expected")
        .replace("\r\n", "\n");
    let run = forge_command(&project, &storage_root)
        .args(["run".as_ref(), main.as_os_str()])
        .output()
        .await
        .expect("forge run");
    assert!(
        run.status.success(),
        "forge run failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "webhook-bot: POST /webhook/inbound or POST /wake/triage_bot/inbound\nclassified sample as unclassified\n",
        "fn main must remain the entry point of the template (fresh mock answer is off-list -> 0.0 -> else)"
    );
    assert!(
        expected.contains("classified sample as mock response"),
        "the template's old fixture keeps its old branch"
    );

    let rotated = forge_command(&project, &storage_root)
        .args([
            "wake",
            "rotate",
            "--agent",
            "triage_bot",
            "--trigger",
            "inbound",
        ])
        .output()
        .await
        .expect("forge wake rotate");
    assert!(
        rotated.status.success(),
        "forge wake rotate failed: {}",
        String::from_utf8_lossy(&rotated.stderr)
    );
    let secret = String::from_utf8(rotated.stdout)
        .expect("secret utf8")
        .trim()
        .to_string();
    assert!(!secret.is_empty(), "forge wake rotate printed no secret");

    let port = free_port();
    let mut server = RunningServer::start(serve_command(&project, &storage_root, port)).await;
    server.wait_ready(port, Some("spawned 1 agent(s)")).await;

    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let body = br#"{"payload":"the parser crashes when I nest flows"}"#;

    let wrong = format!("sha256={}", hmac_hex("not-the-secret", body));
    let refused = client
        .post(format!("{base}/wake/triage_bot/inbound"))
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", wrong)
        .body(body.to_vec())
        .send()
        .await
        .expect("wrong-signature request");
    assert_eq!(
        refused.status().as_u16(),
        401,
        "a wrong signature must be refused"
    );

    let signature = format!("sha256={}", hmac_hex(&secret, body));
    let accepted = client
        .post(format!("{base}/wake/triage_bot/inbound"))
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("signed wake request");
    assert_eq!(
        accepted.status().as_u16(),
        202,
        "signed wake must be accepted: {}",
        accepted.text().await.unwrap_or_default()
    );
    server
        .wait_stdout(
            "classified payload as unclassified",
            Duration::from_secs(15),
        )
        .await;

    let endpoint_body = br#"{"payload":"the parser crashes when I nest flows"}"#;
    let endpoint = client
        .post(format!("{base}/webhook/inbound"))
        .header("Content-Type", "application/json")
        .body(endpoint_body.to_vec())
        .send()
        .await
        .expect("endpoint request");
    assert_eq!(endpoint.status().as_u16(), 200);
    assert_eq!(endpoint.text().await.unwrap(), "accepted");
    server
        .wait_stdout(
            "classified payload as unclassified",
            Duration::from_secs(15),
        )
        .await;

    let stderr = server.stop().await;
    assert!(
        !stderr.contains("System runtime error"),
        "template server reported a system runtime error: {stderr}"
    );
    assert!(
        !stderr.contains("no running system lists"),
        "the template system uses triage_bot: {stderr}"
    );
}

#[tokio::test]
async fn server_warns_once_per_agent_and_block_kind_without_system() {
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().join("warnproj");
    let storage_root = dir.path().join("storage");
    write_warn_project(&project, WARN_SOURCE);

    let port = free_port();
    let mut server = RunningServer::start(serve_command(&project, &storage_root, port)).await;
    server.wait_ready(port, None).await;
    let stderr = server.stop().await;

    let warnings: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("no running system lists"))
        .collect();
    assert_eq!(
        warnings.len(),
        3,
        "expected one warning per agent and block kind: {stderr}"
    );
    for (agent, kind) in [
        ("orphan", "webhook"),
        ("orphan", "schedule"),
        ("matcher", "correlate"),
    ] {
        let expected =
            format!("warning: the `{kind}` block of agent '{agent}' has no effect: no running system lists the agent under `use`");
        assert_eq!(
            warnings.iter().filter(|line| **line == expected).count(),
            1,
            "missing or duplicated warning for {agent}/{kind}: {stderr}"
        );
    }
}

#[tokio::test]
async fn invalid_system_prints_only_the_build_error_without_unused_warnings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().join("brokenproj");
    let storage_root = dir.path().join("storage");
    write_warn_project(&project, BROKEN_SYSTEM_SOURCE);

    let port = free_port();
    let mut server = RunningServer::start(serve_command(&project, &storage_root, port)).await;
    server.wait_ready(port, None).await;
    let stderr = server.stop().await;

    assert!(
        stderr.contains("Warning: failed to build system runtime:")
            && stderr.contains("references unknown agent 'missing'"),
        "expected the system build error: {stderr}"
    );
    assert!(
        !stderr.contains("no running system lists"),
        "an invalid system must not add unused-agent warnings: {stderr}"
    );
}
