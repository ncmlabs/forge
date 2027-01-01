//! #615 part 3: a fatal stored-state error while a serving system takes over
//! its initial agents ends `forge serve` and a generated server with exit code
//! 1 without reporting readiness; after start the server stays up.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use forge::build::BuildPipeline;
use forge::manifest::ProjectManifest;
use forge::runtime::storage::ForgeStorage;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

const SOURCE: &str = r#"#! boundary: server

use
  data.store

event Trigger
  n: Number

agent worker
  memory persistent
    note: Text
  webhook flip
    mode: wake
    emit: Trigger
  subscribe Trigger
  on Trigger(n: Number)
    result = text.to_number("not a number")
    say result

warden boss
  manages [worker]
  on crash: restart, self
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self

system start_storage
  use
    w: worker

endpoint corrupt() -> Text
  data.store("agent:worker:memory", "not json")
  emit Trigger(n: 1)
  give "ok"

endpoint health() -> Text
  give "ok"
"#;

const CORRUPT_KEY: &str = "agent:worker:memory";
const CORRUPT_VALUE: &str = "not json";

#[derive(Debug, Clone, Copy)]
enum Kind {
    ForgeServe,
    Generated,
}

impl Kind {
    fn command(self, dir: &Path, config: &Path, storage_root: &Path, port: u16) -> Command {
        let mut cmd = match self {
            Self::ForgeServe => {
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
                cmd.args([
                    "serve",
                    "server.forge",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                ]);
                cmd
            }
            Self::Generated => {
                let mut cmd = Command::new(generated_binary());
                cmd.args(["--host", "127.0.0.1", "--port", &port.to_string()]);
                cmd
            }
        };
        cmd.current_dir(dir)
            .env("HOME", dir)
            .env("FORGE_CONFIG", config)
            .env("FORGE_STORAGE_ROOT", storage_root)
            .env_remove("FORGE_APP_CONFIG")
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_PROVIDER")
            .env_remove("FORGE_TRACE")
            .env_remove("FORGE_BUDGET")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    fn state_file(self) -> &'static str {
        match self {
            Self::ForgeServe => "server.redb",
            Self::Generated => "store.redb",
        }
    }
}

/// One test at a time: both pick a free port that the other could take.
static SERVER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static GENERATED_BINARY: OnceLock<PathBuf> = OnceLock::new();

fn generated_binary() -> PathBuf {
    GENERATED_BINARY
        .get_or_init(|| {
            let dir = tempfile::tempdir().expect("tempdir for generated server");
            std::fs::write(dir.path().join("server.forge"), SOURCE)
                .expect("write generated source");
            std::fs::write(
                dir.path().join("forge.project.toml"),
                "[project]\nname = \"startstorage\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"server.forge\"\n",
            )
            .expect("write manifest");
            let manifest =
                ProjectManifest::load(&dir.path().join("forge.project.toml")).expect("load manifest");
            let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("forge-build-test");
            std::fs::create_dir_all(&target_dir).expect("create generated target dir");
            let old_target = std::env::var_os("CARGO_TARGET_DIR");
            std::env::set_var("CARGO_TARGET_DIR", &target_dir);
            let result = BuildPipeline::new(manifest, dir.path().to_path_buf())
                .release(false)
                .output_dir(Some(target_dir.join("server-start-storage-bins")))
                .build();
            match old_target {
                Some(value) => std::env::set_var("CARGO_TARGET_DIR", value),
                None => std::env::remove_var("CARGO_TARGET_DIR"),
            }
            result
                .expect("build generated server")
                .binary_path
        })
        .clone()
}

fn write_project(dir: &Path) -> PathBuf {
    std::fs::write(dir.join("server.forge"), SOURCE).expect("write server source");
    std::fs::write(
        dir.join("forge.project.toml"),
        "[project]\nname = \"startstorage\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"server.forge\"\n",
    )
    .expect("write manifest");
    let storage_root = dir.join("storage");
    let config = dir.join("forge.config.toml");
    std::fs::write(
        &config,
        format!(
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"{}\"\n",
            storage_root.to_string_lossy().replace('\\', "/")
        ),
    )
    .expect("write config");
    config
}

fn seed_corrupt(storage_root: &Path, file_name: &str) {
    std::fs::create_dir_all(storage_root).expect("create storage root");
    let storage =
        ForgeStorage::open(&storage_root.join(file_name)).expect("open storage to seed state");
    storage
        .store(CORRUPT_KEY, CORRUPT_VALUE)
        .expect("seed corrupt memory");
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

async fn rotate_secret(dir: &Path, config: &Path, storage_root: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["wake", "rotate", "--agent", "worker", "--trigger", "flip"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_CONFIG", config)
        .env("FORGE_STORAGE_ROOT", storage_root)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_BUDGET")
        .output()
        .await
        .expect("run forge wake rotate");
    assert!(
        output.status.success(),
        "forge wake rotate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("secret utf8")
        .trim()
        .to_string()
}

fn spawn_lines<R>(reader: R) -> mpsc::UnboundedReceiver<String>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

async fn wait_line(
    rx: &mut mpsc::UnboundedReceiver<String>,
    seen: &mut String,
    needle: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(line)) => {
                seen.push_str(&line);
                seen.push('\n');
                if line.contains(needle) {
                    return;
                }
            }
            Ok(None) => panic!("output ended before '{needle}'; seen:\n{seen}"),
            Err(_) => panic!("timed out waiting for '{needle}'; seen:\n{seen}"),
        }
    }
}

#[tokio::test]
async fn fatal_storage_error_at_start_exits_1_without_readiness() {
    let _guard = SERVER_LOCK.lock().await;
    for kind in [Kind::ForgeServe, Kind::Generated] {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = write_project(dir.path());
        let storage_root = dir.path().join("storage");
        seed_corrupt(&storage_root, kind.state_file());
        let port = free_port();
        let mut cmd = kind.command(dir.path(), &config, &storage_root, port);
        let child = cmd.spawn().expect("spawn server");
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap_or_else(|_| panic!("{kind:?} must exit after a fatal start storage error"))
            .expect("collect server output");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{kind:?} must exit 1; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let needle = format!("storage error for key '{CORRUPT_KEY}'");
        assert!(
            stderr.contains(&needle),
            "{kind:?} must name the key '{CORRUPT_KEY}': {stderr}"
        );
        let error_lines = stderr
            .lines()
            .filter(|line| line.starts_with("Error:") && line.contains(&needle))
            .count();
        assert_eq!(
            error_lines, 1,
            "{kind:?} must print the error once: {stderr}"
        );
        assert!(
            !stderr.contains("System runtime error"),
            "{kind:?} must not also log the system runtime error: {stderr}"
        );
        assert!(
            !stdout.contains("Listening on"),
            "{kind:?} must not report readiness before start completes: {stdout}"
        );
        std::net::TcpListener::bind(("127.0.0.1", port))
            .expect("no server process may be left listening");
        ForgeStorage::open(&storage_root.join(kind.state_file()))
            .expect("the storage lock must be released");
    }
}

#[tokio::test]
async fn fatal_storage_error_after_start_stops_system_and_keeps_server_up() {
    let _guard = SERVER_LOCK.lock().await;
    for kind in [Kind::ForgeServe, Kind::Generated] {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = write_project(dir.path());
        let storage_root = dir.path().join("storage");
        std::fs::create_dir_all(&storage_root).expect("create storage root");
        let wake_key = rotate_secret(dir.path(), &config, &storage_root).await;
        let port = free_port();
        let mut child = kind
            .command(dir.path(), &config, &storage_root, port)
            .spawn()
            .expect("spawn server");
        let stdout = child.stdout.take().expect("server stdout");
        let stderr = child.stderr.take().expect("server stderr");
        let mut stdout_lines = spawn_lines(stdout);
        let mut stderr_lines = spawn_lines(stderr);
        let mut stdout_seen = String::new();
        let mut stderr_seen = String::new();
        wait_line(
            &mut stdout_lines,
            &mut stdout_seen,
            "Listening on",
            Duration::from_secs(20),
        )
        .await;

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let corrupt = client
            .get(format!("http://127.0.0.1:{port}/corrupt"))
            .send()
            .await
            .expect("corrupt request");
        assert_eq!(
            corrupt.status(),
            200,
            "{kind:?} corrupt endpoint failed; stderr:\n{stderr_seen}"
        );
        assert_eq!(corrupt.text().await.expect("corrupt body"), "ok");
        let needle = format!("storage error for key '{CORRUPT_KEY}'");
        wait_line(
            &mut stderr_lines,
            &mut stderr_seen,
            &needle,
            Duration::from_secs(15),
        )
        .await;

        assert!(
            child.try_wait().expect("poll server").is_none(),
            "{kind:?} must stay up after its system stops; stderr:\n{stderr_seen}"
        );
        let health = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            .expect("health request");
        assert_eq!(health.status(), 200, "{kind:?} health failed");
        assert_eq!(health.text().await.expect("health body"), "ok");

        let body = br#"{"n":1}"#;
        let response = client
            .post(format!("http://127.0.0.1:{port}/wake/worker/flip"))
            .header("Content-Type", "application/json")
            .header(
                "X-Hub-Signature-256",
                format!("sha256={}", hmac_hex(&wake_key, body)),
            )
            .body(body.to_vec())
            .send()
            .await
            .expect("wake request");
        assert_eq!(
            response.status(),
            503,
            "{kind:?} must refuse wakes after the system stopped; stderr:\n{stderr_seen}"
        );
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}
