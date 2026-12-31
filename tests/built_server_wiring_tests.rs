// Generated server binary test (#789): a server built with `forge build` must
// route a correlated event and accept a signed wake webhook, then stop cleanly.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use forge::build::BuildPipeline;
use forge::manifest::ProjectManifest;
use forge::runtime::storage::ForgeStorage;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

const SOURCE: &str = r#"#! boundary: server

event Inbound
  thread_ts: Text
  text: Text

event Reply
  thread_ts: Text
  text: Text

event Pinged
  value: Text

agent worker
  memory persistent
    thread_ts: Text
  correlate on Inbound.thread_ts
    mode: wake
    emit: Reply
  on Reply(thread_ts: Text, text: Text)
    say "reply:{thread_ts}:{text}"

agent hooker
  webhook ping
    mode: wake
    emit: Pinged
  on Pinged(value: Text)
    say "webhook:{value}"

system built_wiring
  use
    w: worker
    h: hooker

endpoint trigger() -> Text
  emit Inbound(thread_ts: "T1", text: "hello")
  give "ok"

pure f
  needs n: Number
  gives Number
  do
    if n == 0
      give 0
    give 1 + f(n - 1)

endpoint boom() -> Text
  x = f(100000)
  give "never"

endpoint ping() -> Text
  give "pong"
"#;

fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

/// Wait until the server answers an HTTP request, not merely accepts a TCP
/// connection: a connection can succeed against another test's server that
/// inherited the `free_port` probe, or against the backlog before the accept
/// loop runs. Any HTTP response (including the fallback 404 for this probe
/// path) proves the server is answering. A child that exits early is
/// reported with its stderr instead of being waited on.
async fn wait_for_http_answer(child: &mut Child, port: u16, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = AsyncReadExt::read_to_string(&mut err, &mut stderr).await;
                }
                panic!(
                    "forge serve exited before answering an HTTP request on port {port}: {status}; stderr: {stderr}"
                );
            }
            if reqwest::get(format!("http://127.0.0.1:{port}/__forge_probe"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for forge serve to answer an HTTP request");
}

struct EnvGuard {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvGuard {
    fn set_path(key: &'static str, value: &Path) -> Self {
        let old = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

struct ServerProcess {
    child: Option<Child>,
}

impl ServerProcess {
    async fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

async fn wait_for_line(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut seen = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                seen.push_str(&line);
                seen.push('\n');
                if line.contains(needle) {
                    return line;
                }
            }
            Ok(Ok(None)) => {
                panic!("server stdout ended before '{needle}'; seen:\n{seen}");
            }
            Ok(Err(e)) => panic!("read server stdout: {e}; seen:\n{seen}"),
            Err(_) => panic!("timed out waiting for '{needle}'; seen:\n{seen}"),
        }
    }
}

fn write_project(dir: &Path) -> (PathBuf, PathBuf) {
    let program = dir.join("server.forge");
    std::fs::write(&program, SOURCE).expect("write server source");
    std::fs::write(
        dir.join("forge.project.toml"),
        r#"[project]
name = "wiredserver"
version = "0.1.0"

[build]
entry = "server.forge"
"#,
    )
    .expect("write manifest");

    let storage_root = dir.join("storage");
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        format!(
            r#"[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"

[storage]
root = "{}"
"#,
            shell_path(&storage_root)
        ),
    )
    .expect("write config");

    (program, config)
}

fn server_command(binary: &Path, dir: &Path, config: &Path, port: u16) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_CONFIG", config)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
    cmd
}

#[tokio::test]
async fn built_server_routes_correlated_event_and_signed_webhook() {
    let dir = TempDir::new().expect("tempdir");
    let (_program, config_path) = write_project(dir.path());

    let manifest_path = dir.path().join("forge.project.toml");
    let manifest = ProjectManifest::load(&manifest_path).expect("load manifest");
    let bin_dir = dir.path().join("bin");
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("forge-build-test");
    std::fs::create_dir_all(&target_dir).expect("create build target directory");
    let _target_guard = EnvGuard::set_path("CARGO_TARGET_DIR", &target_dir);
    let built = BuildPipeline::new(manifest, dir.path().to_path_buf())
        .release(false)
        .output_dir(Some(bin_dir))
        .build()
        .expect("build server binary");

    // Store the wake secret the same way an operator does; the built server
    // must find it in the storage it opens.
    let mut rotate = Command::new(env!("CARGO_BIN_EXE_forge"));
    rotate
        .args(["wake", "rotate", "--agent", "hooker", "--trigger", "ping"])
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("FORGE_CONFIG", &config_path)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
    let rotated = rotate.output().await.expect("run forge wake rotate");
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

    // Seed the thread correlation row in the same store the server opens.
    {
        let storage = ForgeStorage::open(&dir.path().join("storage").join("store.redb"))
            .expect("open storage for seed");
        storage
            .upsert_correlation("worker", "thread_ts", "T1", "worker")
            .expect("seed correlation row");
    }

    let port = free_port();
    let mut child = server_command(&built.binary_path, dir.path(), &config_path, port)
        .spawn()
        .expect("spawn built server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();

    wait_for_line(&mut lines, "Listening on", Duration::from_secs(15)).await;
    // Wait for an HTTP answer while stderr is still attached, so an early
    // exit is reported with it; only then drain stderr in the background.
    wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    let mut stderr = child.stderr.take().expect("server stderr");
    let mut process = ServerProcess { child: Some(child) };
    // Drain stderr while the server runs; a full pipe would block it.
    let stderr_task = tokio::spawn(async move {
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err).await;
        err
    });

    let base = format!("http://127.0.0.1:{port}");
    let response = reqwest::get(format!("{base}/trigger"))
        .await
        .expect("correlated event request");
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    wait_for_line(&mut lines, "reply:T1:hello", Duration::from_secs(15)).await;

    let boom = reqwest::get(format!("{base}/boom"))
        .await
        .expect("recursion request");
    assert_eq!(boom.status(), 500);
    let boom_body = boom.text().await.unwrap();
    assert!(
        boom_body.contains("call depth limit")
            && boom_body.contains("'f'")
            && boom_body.contains("at server.forge: line ")
            && boom_body.contains(", column "),
        "generated server depth error: {boom_body}"
    );
    let ping = reqwest::get(format!("{base}/ping"))
        .await
        .expect("request after recursion");
    assert_eq!(ping.status(), 200);
    assert_eq!(ping.text().await.unwrap(), "pong");

    let body = br#"{"value":"hello"}"#;
    let signature = format!("sha256={}", hmac_hex(&secret, body));
    let response = reqwest::Client::new()
        .post(format!("{base}/wake/hooker/ping"))
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("webhook request");
    assert_eq!(
        response.status(),
        202,
        "signed webhook must be accepted: {}",
        response.text().await.unwrap_or_default()
    );
    wait_for_line(&mut lines, "webhook:hello", Duration::from_secs(15)).await;

    process.stop().await;
    let err = stderr_task.await.expect("stderr reader task");
    assert!(
        !err.contains("System runtime error"),
        "built server reported a system runtime error: {err}"
    );
}
