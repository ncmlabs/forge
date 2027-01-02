// Generated server binary test (#789): a server built with `forge build` must
// route a correlated event and accept a signed wake webhook, then stop cleanly.

mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use forge::build::BuildPipeline;
use forge::manifest::ProjectManifest;
use forge::runtime::storage::ForgeStorage;
use tempfile::TempDir;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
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

static BUILD_LOCK: Mutex<()> = Mutex::new(());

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

async fn wait_for_line<R: AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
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
    let built = {
        let _lock = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _target_guard = EnvGuard::set_path("CARGO_TARGET_DIR", &target_dir);
        BuildPipeline::new(manifest, dir.path().to_path_buf())
            .release(false)
            .output_dir(Some(bin_dir))
            .build()
            .expect("build server binary")
    };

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
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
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

const SERVE_WAKE_SOURCE: &str = r#"#! boundary: server

use
  llm.reason

event Init
  n: Number

event Flip
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(n: Number)
    result = reason "wake budget call"
    say result
    retire

agent starter
  on start
    emit Init(n: 1)

system built_serve_wake
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;

#[tokio::test]
async fn built_server_keeps_consuming_wakes_after_agents_ended() {
    let dir = TempDir::new().expect("tempdir");
    let program = dir.path().join("server.forge");
    std::fs::write(&program, SERVE_WAKE_SOURCE).expect("write server source");
    std::fs::write(
        dir.path().join("forge.project.toml"),
        r#"[project]
name = "servewake"
version = "0.1.0"

[build]
entry = "server.forge"
"#,
    )
    .expect("write manifest");

    let storage_root = dir.path().join("storage");
    let config_path = dir.path().join("forge.config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = 0.001
alert_at_pct = 100

[providers.mock]
type = "mock"
model = "mock-model"

[providers.mock.capabilities]
cost_per_1k_input = 1.0
cost_per_1k_output = 1.0

[storage]
root = "{}"
"#,
            shell_path(&storage_root)
        ),
    )
    .expect("write config");

    let manifest =
        ProjectManifest::load(&dir.path().join("forge.project.toml")).expect("load manifest");
    let bin_dir = dir.path().join("bin");
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("forge-build-test");
    std::fs::create_dir_all(&target_dir).expect("create build target directory");
    let built = {
        let _lock = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _target_guard = EnvGuard::set_path("CARGO_TARGET_DIR", &target_dir);
        BuildPipeline::new(manifest, dir.path().to_path_buf())
            .release(false)
            .output_dir(Some(bin_dir))
            .build()
            .expect("build server binary")
    };

    std::fs::create_dir_all(&storage_root).expect("storage root");
    {
        let storage =
            ForgeStorage::open(&storage_root.join("store.redb")).expect("open storage for seed");
        storage
            .upsert_wake_secret("worker", "flip", "test-secret")
            .expect("seed wake secret");
    }

    let port = free_port();
    let mut child = server_command(&built.binary_path, dir.path(), &config_path, port)
        .spawn()
        .expect("spawn built server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut stdout_lines = BufReader::new(stdout).lines();
    wait_for_line(&mut stdout_lines, "Listening on", Duration::from_secs(15)).await;
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;

    let stderr = child.stderr.take().expect("server stderr");
    let mut stderr_lines = BufReader::new(stderr).lines();
    wait_for_line(
        &mut stderr_lines,
        "all agents exited",
        Duration::from_secs(15),
    )
    .await;
    let mut process = ServerProcess { child: Some(child) };

    let base = format!("http://127.0.0.1:{port}");
    let body = br#"{"n":1}"#;
    let signature = format!("sha256={}", hmac_hex("test-secret", body));
    let response = reqwest::Client::new()
        .post(format!("{base}/wake/worker/flip"))
        .header("Content-Type", "application/json")
        .header("X-Hub-Signature-256", signature)
        .body(body.to_vec())
        .send()
        .await
        .expect("webhook wake request");
    assert_eq!(
        response.status(),
        202,
        "signed wake must be accepted after agents ended: {}",
        response.text().await.unwrap_or_default()
    );
    wait_for_line(
        &mut stderr_lines,
        "System runtime error: budget exceeded",
        Duration::from_secs(10),
    )
    .await;

    let health = reqwest::Client::new()
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");
    assert!(
        process
            .child
            .as_mut()
            .expect("server child")
            .try_wait()
            .expect("check server")
            .is_none(),
        "built server must stay up after a woken budget error"
    );
    process.stop().await;
}

const FULL_SOURCE: &str = r#"#! boundary: server

use
  data.store
  data.get
  data.embed
  data.search

event Pinged
  value: Text

agent hooker
  knowledge store: "knowledge"
  webhook ping
    mode: wake
    emit: Pinged
  on Pinged(value: Text)
    say "webhook:{value}"

system built_full
  use
    h: hooker

endpoint embed() -> Text
  id = data.embed("hello world")
  give id

task semantic_search_text
  gives Text
  do
    results = data.search("hello world", 3)
    items = []
    for r in results
      items = items + ["{r.id}: {r.content}"]
    give items.join("\n")

endpoint semantic_search() -> Text
  give semantic_search_text()

endpoint page(slug: Text) -> Text
  give data.get("page:{slug}")
"#;

/// A page name with a quote, and the same in a query. Windows allows no `"` in
/// a file name.
const QUOTED_SLUG: &str = if cfg!(windows) { "qu'ote" } else { "qu\"ote" };
const QUOTED_QUERY: &str = if cfg!(windows) {
    "qu%27ote"
} else {
    "qu%22ote"
};

fn write_full_project(dir: &Path) -> PathBuf {
    std::fs::write(dir.join("server.forge"), FULL_SOURCE).expect("write server source");
    std::fs::write(
        dir.join("forge.project.toml"),
        r#"[project]
name = "builtfull"
version = "0.1.0"

[build]
entry = "server.forge"
"#,
    )
    .expect("write manifest");
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        r#"[llm]
default = "mock"

[providers.mock]
type = "mock"
model = "mock-model"

[embeddings]
provider = "mock"
dimensions = 4
"#,
    )
    .expect("write config");
    let content = dir.join("content");
    std::fs::create_dir_all(content.join("guides")).expect("create guides");
    std::fs::create_dir_all(content.join("reference")).expect("create reference");
    std::fs::write(content.join("alpha.md"), "Alpha content\n").expect("write alpha");
    std::fs::write(content.join("guides/beta.md"), "Beta from guides\n").expect("write beta");
    std::fs::write(content.join("reference/beta.md"), "Beta from reference\n")
        .expect("write duplicate beta");
    std::fs::write(
        content.join(format!("guides/{QUOTED_SLUG}.md")),
        "Quoted page\n",
    )
    .expect("write quoted slug");
    config
}

fn clean_env(cmd: &mut Command, dir: &Path, config: Option<&Path>) {
    cmd.current_dir(dir).env("HOME", dir);
    match config {
        Some(config) => cmd.env("FORGE_CONFIG", config),
        None => cmd.env_remove("FORGE_CONFIG"),
    };
    for key in [
        "FORGE_APP_CONFIG",
        "FORGE_OUTPUT",
        "FORGE_PROVIDER",
        "FORGE_TRACE",
        "FORGE_STORAGE_ROOT",
        "FORGE_BUDGET",
        "FORGE_MOCK",
    ] {
        cmd.env_remove(key);
    }
}

fn forge_cmd(dir: &Path, config: Option<&Path>, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args);
    clean_env(&mut cmd, dir, config);
    cmd
}

fn write_skill(dir: &Path, name: &str, capability: &str) {
    let skill = dir.join("skills").join(name);
    std::fs::create_dir_all(&skill).expect("create skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        format!(
            "---\nname: {name}\ndescription: Test skill.\ncapabilities:\n  - name: {capability}\n    inputs: [Text]\n    output: Text\n---\n\nReturn the input.\n"
        ),
    )
    .expect("write SKILL.md");
}

#[tokio::test]
async fn built_server_has_embeddings_content_wake_secrets_and_knowledge_store() {
    let dir = TempDir::new().expect("tempdir");
    let config_path = write_full_project(dir.path());

    let manifest_path = dir.path().join("forge.project.toml");
    let manifest = ProjectManifest::load(&manifest_path).expect("load manifest");
    let bin_dir = dir.path().join("bin");
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("forge-build-test");
    std::fs::create_dir_all(&target_dir).expect("create build target directory");
    let built = {
        let _lock = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _target_guard = EnvGuard::set_path("CARGO_TARGET_DIR", &target_dir);
        BuildPipeline::new(manifest, dir.path().to_path_buf())
            .release(false)
            .output_dir(Some(bin_dir))
            .build()
            .expect("build server binary")
    };

    let mut rotate = forge_cmd(
        dir.path(),
        Some(&config_path),
        &["wake", "rotate", "--agent", "hooker", "--trigger", "ping"],
    );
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
    assert!(
        dir.path().join(".forge-data/store.redb").is_file(),
        "wake rotate must write the canonical wake store"
    );

    let port = free_port();
    let mut child = server_command(&built.binary_path, dir.path(), &config_path, port)
        .spawn()
        .expect("spawn built server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();
    wait_for_line(&mut lines, "Listening on", Duration::from_secs(15)).await;
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    let mut stderr = child.stderr.take().expect("server stderr");
    let mut process = ServerProcess { child: Some(child) };
    let stderr_task = tokio::spawn(async move {
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err).await;
        err
    });

    let base = format!("http://127.0.0.1:{port}");

    let embed = reqwest::get(format!("{base}/embed"))
        .await
        .expect("embed request");
    assert_eq!(embed.status(), 200);
    let embed_body = embed.text().await.unwrap();
    assert!(
        embed_body.starts_with("emb_"),
        "data.embed should use the mock embedding provider: {embed_body}"
    );
    let search = reqwest::get(format!("{base}/semantic_search"))
        .await
        .expect("search request");
    assert_eq!(search.status(), 200);
    let search_body = search.text().await.unwrap();
    assert!(
        search_body.contains("hello world") && search_body.starts_with("emb_"),
        "data.search should find the embedded page: {search_body}"
    );
    assert!(
        dir.path().join("knowledge/vectors.json").is_file(),
        "the built server's vector index must live in its storage root"
    );

    let alpha = reqwest::get(format!("{base}/page?slug=alpha"))
        .await
        .expect("alpha page");
    assert_eq!(alpha.text().await.unwrap(), "Alpha content\n");
    let beta = reqwest::get(format!("{base}/page?slug=beta"))
        .await
        .expect("beta page");
    assert_eq!(
        beta.text().await.unwrap(),
        "Beta from reference\n",
        "duplicate slugs must resolve in deterministic path order"
    );
    let quoted = reqwest::get(format!("{base}/page?slug={QUOTED_QUERY}"))
        .await
        .expect("quoted slug page");
    assert_eq!(quoted.text().await.unwrap(), "Quoted page\n");

    assert!(
        dir.path().join("knowledge/store.redb").is_file(),
        "runtime data storage stays at the resolved storage root"
    );
    assert!(
        dir.path().join(".forge-data/store.redb").is_file(),
        "wake secrets stay at the wake rotate location"
    );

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
        "signed webhook must use the secret written by forge wake rotate: {}",
        response.text().await.unwrap_or_default()
    );
    wait_for_line(&mut lines, "webhook:hello", Duration::from_secs(15)).await;

    process.stop().await;
    let err = stderr_task.await.expect("stderr reader task");
    assert!(
        !err.contains("System runtime error"),
        "built server reported a system runtime error: {err}"
    );
    assert!(
        err.contains("Seeded 4 content pages"),
        "built server must seed packed content at startup: {err}"
    );
}

#[tokio::test]
async fn forge_serve_keeps_its_content_embeddings_and_wake_behavior() {
    let dir = TempDir::new().expect("tempdir");
    let config_path = write_full_project(dir.path());

    let mut rotate = forge_cmd(
        dir.path(),
        Some(&config_path),
        &["wake", "rotate", "--agent", "hooker", "--trigger", "ping"],
    );
    let rotated = rotate.output().await.expect("run forge wake rotate");
    assert!(rotated.status.success());
    let secret = String::from_utf8(rotated.stdout)
        .expect("secret utf8")
        .trim()
        .to_string();

    let port = free_port();
    let mut serve = forge_cmd(
        dir.path(),
        Some(&config_path),
        &[
            "serve",
            "server.forge",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ],
    );
    let mut child = serve
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn forge serve");
    let stdout = child.stdout.take().expect("serve stdout");
    let mut lines = BufReader::new(stdout).lines();
    wait_for_line(&mut lines, "Listening on", Duration::from_secs(15)).await;
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    let mut stderr = child.stderr.take().expect("serve stderr");
    let mut process = ServerProcess { child: Some(child) };
    let stderr_task = tokio::spawn(async move {
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err).await;
        err
    });

    let base = format!("http://127.0.0.1:{port}");
    let alpha = reqwest::get(format!("{base}/page?slug=alpha"))
        .await
        .expect("alpha page");
    assert_eq!(alpha.text().await.unwrap(), "Alpha content\n");
    let beta = reqwest::get(format!("{base}/page?slug=beta"))
        .await
        .expect("beta page");
    assert_eq!(beta.text().await.unwrap(), "Beta from reference\n");
    let quoted = reqwest::get(format!("{base}/page?slug={QUOTED_QUERY}"))
        .await
        .expect("quoted slug page");
    assert_eq!(quoted.text().await.unwrap(), "Quoted page\n");

    let embed = reqwest::get(format!("{base}/embed"))
        .await
        .expect("embed request");
    assert_eq!(embed.status(), 200);
    assert!(embed.text().await.unwrap().starts_with("emb_"));
    assert!(
        dir.path().join(".forge-data/vectors.json").is_file(),
        "forge serve keeps its vector index next to the served file"
    );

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
    assert_eq!(response.status(), 202);

    process.stop().await;
    let err = stderr_task.await.expect("stderr reader task");
    assert!(
        !err.contains("System runtime error"),
        "forge serve reported a system runtime error: {err}"
    );
}

#[tokio::test]
async fn build_refuses_skills_for_executable_agent_and_server_before_cargo() {
    let dir = TempDir::new().expect("tempdir");
    write_skill(dir.path(), "demo", "run");
    let config = dir.path().join("forge.config.toml");
    std::fs::write(
        &config,
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n\n[skills]\nskill_dirs = [\"skills\"]\n",
    )
    .expect("write config");
    let cases = [
        (
            "executable.forge",
            "use\n  skill.demo.run\n\nfn main\n  result = try skill.demo.run(\"x\") or \"uncertain\"\n  say result\n",
        ),
        (
            "agent.forge",
            "use\n  skill.demo.run\n\nagent worker\n  on start(who: Text)\n    result = skill.demo.run(who)\n    when result.sure -> say result\n    else -> say \"uncertain\"\n",
        ),
        (
            "server.forge",
            "#! boundary: server\n\nuse\n  skill.demo.run\n\nendpoint run() -> Text\n  result = try skill.demo.run(\"x\") or \"uncertain\"\n  give result\n",
        ),
    ];
    for (file, source) in cases {
        std::fs::write(dir.path().join(file), source).expect("write source");
        let check = forge_cmd(dir.path(), Some(&config), &["check", file])
            .output()
            .await
            .expect("run forge check");
        assert!(
            check.status.success(),
            "check should accept the skill in {file}: {}",
            String::from_utf8_lossy(&check.stderr)
        );
        let target = dir.path().join(format!("target-{file}"));
        let out = dir.path().join(format!("out-{file}"));
        let mut build = forge_cmd(dir.path(), Some(&config), &["build", file]);
        build.arg("-o").arg(&out).env("CARGO_TARGET_DIR", &target);
        let output = build.output().await.expect("run forge build");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{file} build must fail: {stderr}");
        assert!(
            stderr.contains("E172") && stderr.contains("skill.demo.run"),
            "{file} build must name the skill with E172: {stderr}"
        );
        assert!(
            !stderr.contains("E010"),
            "{file} build must not report E010 for a resolved skill: {stderr}"
        );
        assert!(
            stderr.contains(file) && stderr.contains("forge run") && stderr.contains("forge serve"),
            "{file} build must name the place and what to do: {stderr}"
        );
        assert!(!out.exists(), "{file} must not produce a binary");
        assert!(
            !target.exists(),
            "{file} build must stop before starting cargo: {stderr}"
        );
    }
}

#[tokio::test]
async fn manifest_skill_build_reports_e172_not_e010() {
    let dir = TempDir::new().expect("tempdir");
    let skill = dir.path().join(".agents/skills/repo_check");
    std::fs::create_dir_all(&skill).expect("create manifest skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: repo_check\ndescription: Check a repo.\ncapabilities:\n  - name: analyze\n    inputs: [Text]\n    output: Text\n---\n\nAnalyze the input.\n",
    )
    .expect("write manifest SKILL.md");
    std::fs::write(
        dir.path().join("forge.project.toml"),
        "[project]\nname = \"manifest_skill\"\n\n[build]\nentry = \"main.forge\"\n\n[skills]\nrepo_check = {}\n",
    )
    .expect("write manifest");
    std::fs::write(
        dir.path().join("main.forge"),
        "use\n  skill.repo_check.analyze\n\nagent checker\n  on start(who: Text)\n    result = skill.repo_check.analyze(who)\n    when result.sure -> say result\n    else -> say \"uncertain\"\n",
    )
    .expect("write main source");

    let check = forge_cmd(
        dir.path(),
        None,
        &["check", "--manifest", "forge.project.toml"],
    )
    .output()
    .await
    .expect("run forge check --manifest");
    assert!(
        check.status.success(),
        "forge check --manifest must accept the declared skill: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    let target = dir.path().join("target");
    let mut build = forge_cmd(
        dir.path(),
        None,
        &["build", "--manifest", "forge.project.toml"],
    );
    build.env("CARGO_TARGET_DIR", &target);
    let output = build.output().await.expect("run forge build");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "manifest skill build must fail: {stderr}"
    );
    assert!(
        stderr.contains("E172") && stderr.contains("skill.repo_check.analyze"),
        "manifest skill build must name the skill with E172: {stderr}"
    );
    assert!(
        !stderr.contains("E010"),
        "manifest skill build must not report E010: {stderr}"
    );
    assert!(
        stderr.contains("main.forge")
            && stderr.contains("forge run")
            && stderr.contains("forge serve"),
        "manifest skill build must name the place and what to do: {stderr}"
    );
    assert!(
        !target.exists(),
        "manifest skill build must stop before starting cargo: {stderr}"
    );
}

fn build_server_binary(dir: &Path, manifest_path: &Path) -> PathBuf {
    let manifest = ProjectManifest::load(manifest_path).expect("load manifest");
    let bin_dir = dir.join("bin");
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("forge-build-test");
    std::fs::create_dir_all(&target_dir).expect("create build target directory");
    let _lock = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _target_guard = EnvGuard::set_path("CARGO_TARGET_DIR", &target_dir);
    BuildPipeline::new(manifest, dir.to_path_buf())
        .release(false)
        .output_dir(Some(bin_dir))
        .build()
        .expect("build server binary")
        .binary_path
}

fn diagnostic_block<'a>(stderr: &'a str, code: &str) -> &'a str {
    let marker = format!("[{code}]");
    let start = stderr
        .find(&marker)
        .unwrap_or_else(|| panic!("missing {code} in stderr:\n{stderr}"));
    let rest = &stderr[start + marker.len()..];
    let end = rest.find("\n[E").map(|i| i + 1).unwrap_or(rest.len());
    &rest[..end]
}

#[tokio::test]
async fn use_only_skill_build_reports_e172_not_e010() {
    let dir = TempDir::new().expect("tempdir");
    let skill = dir.path().join(".agents/skills/repo_check");
    std::fs::create_dir_all(&skill).expect("create manifest skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: repo_check\ndescription: Check a repo.\ncapabilities:\n  - name: analyze\n    inputs: [Text]\n    output: Text\n---\n\nAnalyze the input.\n",
    )
    .expect("write manifest SKILL.md");
    std::fs::write(
        dir.path().join("forge.project.toml"),
        "[project]\nname = \"use_only_skill\"\n\n[build]\nentry = \"main.forge\"\n\n[skills]\nrepo_check = {}\n",
    )
    .expect("write manifest");
    std::fs::write(
        dir.path().join("main.forge"),
        "use\n  skill.repo_check\n\nfn main\n  say \"ok\"\n",
    )
    .expect("write main source");

    let check = forge_cmd(
        dir.path(),
        None,
        &["check", "--manifest", "forge.project.toml"],
    )
    .output()
    .await
    .expect("run forge check --manifest");
    assert!(
        check.status.success(),
        "forge check --manifest must accept the declared skill entry: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    let target = dir.path().join("target");
    let mut build = forge_cmd(
        dir.path(),
        None,
        &["build", "--manifest", "forge.project.toml"],
    );
    build.env("CARGO_TARGET_DIR", &target);
    let output = build.output().await.expect("run forge build");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "use-only skill build must fail: {stderr}"
    );
    let block = diagnostic_block(&stderr, "E172");
    assert!(
        block.contains("skill.repo_check")
            && block.contains("main.forge:2")
            && block.contains("forge run")
            && block.contains("forge serve"),
        "E172 must name the skill, its place and what to do: {stderr}"
    );
    assert!(
        !stderr.contains("[E010]"),
        "use-only skill build must not report E010: {stderr}"
    );
    assert!(
        !target.exists(),
        "use-only skill build must stop before starting cargo: {stderr}"
    );
}

#[tokio::test]
async fn build_shows_skill_and_ordinary_errors_from_several_sources() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join("forge.project.toml"),
        "[project]\nname = \"multi_error\"\n\n[build]\nentry = \"main.forge\"\nsources = [\"helper.forge\"]\n",
    )
    .expect("write manifest");
    std::fs::write(dir.path().join("main.forge"), "fn main\n  say missing()\n")
        .expect("write main source");
    std::fs::write(
        dir.path().join("helper.forge"),
        "use\n  skill.demo.run\n\ntask helper\n  gives Text\n  do\n    x = skill.demo.run(\"x\")\n    give x\n",
    )
    .expect("write helper source");

    let target = dir.path().join("target");
    let mut build = forge_cmd(
        dir.path(),
        None,
        &["build", "--manifest", "forge.project.toml"],
    );
    build.env("CARGO_TARGET_DIR", &target);
    let output = build.output().await.expect("run forge build");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "multi-source build with errors must fail: {stderr}"
    );
    let ordinary = diagnostic_block(&stderr, "E160");
    assert!(
        ordinary.contains("missing") && ordinary.contains("main.forge:2"),
        "ordinary error must name its own file: {stderr}"
    );
    let skill = diagnostic_block(&stderr, "E172");
    assert!(
        skill.contains("skill.demo.run") && skill.contains("helper.forge:"),
        "skill error must name its own file: {stderr}"
    );
    assert!(
        !stderr.contains("[E010]"),
        "build must not report E010 for the skill: {stderr}"
    );
    assert!(
        !target.exists(),
        "build must stop before starting cargo: {stderr}"
    );
}

fn write_subfolder_project(dir: &Path) -> PathBuf {
    let app = dir.join("app");
    std::fs::create_dir_all(app.join("content")).expect("create entry content dir");
    std::fs::write(
        app.join("server.forge"),
        "#! boundary: server\n\nuse\n  data.get\n\nendpoint page(slug: Text) -> Text\n  give data.get(\"page:{slug}\")\n",
    )
    .expect("write server source");
    std::fs::write(
        dir.join("forge.project.toml"),
        "[project]\nname = \"subcontent\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"app/server.forge\"\n",
    )
    .expect("write manifest");
    let root_content = dir.join("content");
    std::fs::create_dir_all(&root_content).expect("create root content dir");
    std::fs::write(root_content.join("alpha.md"), "Root content\n").expect("write root content");
    std::fs::write(app.join("content/alpha.md"), "Subfolder content\n")
        .expect("write subfolder content");
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        format!(
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"{}\"\n",
            shell_path(&dir.join("storage"))
        ),
    )
    .expect("write config");
    config
}

#[tokio::test]
async fn built_server_reads_content_next_to_entry_file_in_subfolder() {
    let dir = TempDir::new().expect("tempdir");
    let config_path = write_subfolder_project(dir.path());
    let binary = build_server_binary(dir.path(), &dir.path().join("forge.project.toml"));

    let port = free_port();
    let mut child = server_command(&binary, dir.path(), &config_path, port)
        .spawn()
        .expect("spawn built server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();
    wait_for_line(&mut lines, "Listening on", Duration::from_secs(15)).await;
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    let mut process = ServerProcess { child: Some(child) };

    let base = format!("http://127.0.0.1:{port}");
    let page = reqwest::get(format!("{base}/page?slug=alpha"))
        .await
        .expect("alpha page");
    assert_eq!(page.text().await.unwrap(), "Subfolder content\n");

    process.stop().await;
}

#[tokio::test]
async fn built_server_reset_clears_damaged_vector_index_before_opening_it() {
    let dir = TempDir::new().expect("tempdir");
    let config_path = write_full_project(dir.path());
    let binary = build_server_binary(dir.path(), &dir.path().join("forge.project.toml"));

    let vectors = dir.path().join("knowledge/vectors.json");
    std::fs::create_dir_all(vectors.parent().unwrap()).expect("create knowledge dir");
    std::fs::write(&vectors, "{ damaged").expect("write damaged vector index");

    let port = free_port();
    let mut cmd = server_command(&binary, dir.path(), &config_path, port);
    cmd.arg("--reset");
    let mut child = cmd.spawn().expect("spawn built server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = BufReader::new(stdout).lines();
    wait_for_line(&mut lines, "Listening on", Duration::from_secs(15)).await;
    common::wait_for_http_answer(&mut child, port, Duration::from_secs(5)).await;
    let mut stderr = child.stderr.take().expect("server stderr");
    let mut process = ServerProcess { child: Some(child) };
    let stderr_task = tokio::spawn(async move {
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err).await;
        err
    });

    let base = format!("http://127.0.0.1:{port}");
    let embed = reqwest::get(format!("{base}/embed"))
        .await
        .expect("embed request");
    assert_eq!(embed.status(), 200);
    assert!(embed.text().await.unwrap().starts_with("emb_"));

    process.stop().await;
    let err = stderr_task.await.expect("stderr reader task");
    assert!(
        err.contains("Reset: cleared persisted state at") && err.contains("vectors.json"),
        "reset must name the vector index file: {err}"
    );
}
