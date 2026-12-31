// Server startup knowledge-store tests (#721): real `forge serve` processes.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use forge::runtime::knowledge_store::KnowledgeStore;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn store_json(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).join("knowledge.json")
}

fn seed_store(path: &Path, content: &str) {
    let mut store = KnowledgeStore::new_scoped(&shell_path(path), None, None, None).unwrap();
    store.learn_direct(content).unwrap();
}

fn write_program(dir: &Path, name: &str, source: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, source).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    path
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

fn serve_command(dir: &Path, program: &Path, port: u16) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.arg("serve")
        .arg(program)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET");
    cmd
}

async fn read_stderr(child: &mut Child) -> String {
    let Some(stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = String::new();
    let _ = BufReader::new(stderr).read_to_string(&mut buf).await;
    buf
}

async fn wait_for_listening(dir: &Path, program: &Path, port: u16) -> Child {
    let mut child = serve_command(dir, program, port)
        .spawn()
        .expect("spawn forge serve");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();
    let listening = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("read server stdout")
                .unwrap_or_default();
            if line.starts_with("Listening on") {
                break true;
            }
            if line.is_empty() {
                break false;
            }
        }
    })
    .await
    .unwrap_or(false);
    if !listening {
        drop(lines);
        let _ = child.kill().await;
        let _ = child.wait().await;
        let stderr = read_stderr(&mut child).await;
        panic!("forge serve exited before listening; stderr: {stderr}");
    }
    wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    child
}

async fn stop_serve(mut child: Child) -> String {
    let _ = child.kill().await;
    let _ = child.wait().await;
    read_stderr(&mut child).await
}

async fn serve_failure(dir: &Path, program: &Path, port: u16) -> (Option<i32>, String, String) {
    let mut child = serve_command(dir, program, port)
        .spawn()
        .expect("spawn forge serve");
    let status = match tokio::time::timeout(Duration::from_secs(15), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => panic!("wait for forge serve: {e}"),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let stderr = read_stderr(&mut child).await;
            panic!("forge serve did not exit before listen timeout; stderr: {stderr}");
        }
    };
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout).await;
    }
    let stderr = read_stderr(&mut child).await;
    (status.code(), stdout, stderr)
}

#[tokio::test]
async fn damaged_second_store_exits_nonzero_without_listening() {
    let dir = TempDir::new().unwrap();
    let first = shell_path(&dir.path().join("first"));
    let second = shell_path(&dir.path().join("second"));
    let second_json = store_json(dir.path(), "second");
    std::fs::create_dir_all(second_json.parent().unwrap()).unwrap();
    std::fs::write(&second_json, b"{not valid json").unwrap();
    let before = std::fs::read(&second_json).unwrap();
    let content_dir = dir.path().join("content");
    std::fs::create_dir_all(&content_dir).unwrap();
    std::fs::write(content_dir.join("hello.md"), "# Hello\n").unwrap();

    let source = r#"#! boundary: server

agent first
  knowledge store: "$FIRST"
  on start
    say "SYSTEM-START-MARKER must not appear"
  on ping
    say "first"

agent second
  knowledge store: "$SECOND"
  on ping
    say "second"

endpoint ping() -> Text
  give "pong"

system live
  use
    f: first
"#
    .replace("$FIRST", &first)
    .replace("$SECOND", &second);
    let program = write_program(dir.path(), "damaged.forge", &source);
    let port = free_port();

    let (code, stdout, stderr) = serve_failure(dir.path(), &program, port).await;
    assert!(
        code.is_some_and(|c| c != 0),
        "damaged store must exit non-zero, got {code:?}; stderr: {stderr}"
    );
    assert!(
        stderr.contains(&second),
        "stderr must name the damaged store {second}: {stderr}"
    );
    assert!(
        !stdout.contains("Listening on"),
        "server must not listen on a damaged store: {stdout}"
    );
    assert!(
        !stdout.contains("SYSTEM-START-MARKER") && !stderr.contains("SYSTEM-START-MARKER"),
        "the system agent must not start on a damaged store"
    );
    for storage_file in ["server.redb", "store.redb"] {
        assert!(
            !dir.path().join(".forge-data").join(storage_file).exists(),
            "a refused start must not create storage file {storage_file}"
        );
    }
    assert_eq!(
        std::fs::read(&second_json).unwrap(),
        before,
        "damaged store file must be unchanged"
    );
}

#[tokio::test]
async fn conflicting_store_limits_exit_nonzero_without_listening() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("shared"));
    let source = r#"#! boundary: server

agent first
  knowledge store: "$STORE"
    max_entries: 10
  on ping
    say "first"

agent second
  knowledge store: "$STORE"
    max_entries: 20
  on ping
    say "second"

endpoint ping() -> Text
  give "pong"
"#
    .replace("$STORE", &store);
    let program = write_program(dir.path(), "conflict.forge", &source);
    let port = free_port();

    let (code, stdout, stderr) = serve_failure(dir.path(), &program, port).await;
    assert!(
        code.is_some_and(|c| c != 0),
        "conflicting limits must exit non-zero, got {code:?}; stderr: {stderr}"
    );
    assert!(
        stderr.contains(&store) && stderr.contains("max_entries"),
        "stderr must name the store and conflicting limit: {stderr}"
    );
    assert!(
        !stdout.contains("Listening on"),
        "server must not listen with conflicting limits: {stdout}"
    );
}

#[tokio::test]
async fn distinct_stores_name_the_first_and_endpoint_recall_reads_it() {
    let dir = TempDir::new().unwrap();
    let first_path = dir.path().join("first");
    let second_path = dir.path().join("second");
    seed_store(&first_path, "FIRST-STORE-MARKER endpoint fact");
    seed_store(&second_path, "SECOND-STORE-MARKER endpoint fact");
    let first = shell_path(&first_path);
    let second = shell_path(&second_path);
    let source = r#"#! boundary: server

agent first
  knowledge store: "$FIRST"
  on ping
    say "first"

agent second
  knowledge store: "$SECOND"
  on ping
    say "second"

task lookup_answer
  gives Text
  do
    prior = recall "STORE-MARKER endpoint fact"
    when prior.sure -> give prior
    when prior.unsure -> give "partial: {prior}"
    else -> give "no memory"

endpoint lookup() -> Text
  give lookup_answer()
"#
    .replace("$FIRST", &first)
    .replace("$SECOND", &second);
    let program = write_program(dir.path(), "distinct.forge", &source);
    let port = free_port();

    let child = wait_for_listening(dir.path(), &program, port).await;
    let response = reqwest::get(format!("http://127.0.0.1:{port}/lookup"))
        .await
        .expect("lookup request");
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("FIRST-STORE-MARKER"),
        "endpoint recall must read the first store: {body}"
    );
    assert!(
        !body.contains("SECOND-STORE-MARKER"),
        "endpoint recall must not read the second store: {body}"
    );

    let stderr = stop_serve(child).await;
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("Endpoint recall and mastery use knowledge store"))
        .collect();
    assert_eq!(lines.len(), 1, "expected one startup line: {stderr}");
    assert!(
        lines[0].contains(&first),
        "startup line must name the first store {first}: {}",
        lines[0]
    );
}

#[tokio::test]
async fn one_store_declared_by_two_agents_prints_no_endpoint_store_line() {
    let dir = TempDir::new().unwrap();
    let store = shell_path(&dir.path().join("shared"));
    let source = r#"#! boundary: server

agent first
  knowledge store: "$STORE"
  on ping
    say "first"

agent second
  knowledge store: "$STORE"
  on ping
    say "second"

endpoint ping() -> Text
  give "pong"
"#
    .replace("$STORE", &store);
    let program = write_program(dir.path(), "shared.forge", &source);
    let port = free_port();

    let child = wait_for_listening(dir.path(), &program, port).await;
    let stderr = stop_serve(child).await;
    assert!(
        !stderr.contains("Endpoint recall and mastery use knowledge store"),
        "one shared store must not print the endpoint-store line: {stderr}"
    );
}
