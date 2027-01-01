//! Issue #903: a server whose storage cannot be opened must not start without it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use forge::build::BuildPipeline;
use forge::manifest::ProjectManifest;
use forge::runtime::storage::ForgeStorage;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::Instant;

const SOURCE: &str = r#"#! boundary: server

endpoint health() -> Text
  give "ok"
"#;

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
enum Kind {
    ForgeServe,
    Generated,
}

impl Kind {
    fn state_file(self) -> &'static str {
        match self {
            Self::ForgeServe => "server.redb",
            Self::Generated => "store.redb",
        }
    }
}

/// One test at a time: every test picks a free port and starts servers.
static SERVER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Built once for generated-server cases in this test process.
static GENERATED_BINARY: OnceLock<PathBuf> = OnceLock::new();

fn generated_binary() -> PathBuf {
    GENERATED_BINARY
        .get_or_init(|| {
            let dir = tempfile::tempdir().expect("tempdir for generated server");
            std::fs::write(dir.path().join("server.forge"), SOURCE)
                .expect("write generated source");
            std::fs::write(
                dir.path().join("forge.project.toml"),
                "[project]\nname = \"servestorage\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"server.forge\"\n",
            )
            .expect("write generated manifest");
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
                .output_dir(Some(target_dir.join("server-serve-storage-bins")))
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

fn write_project(dir: &Path, storage_root: Option<&Path>) -> PathBuf {
    std::fs::write(dir.join("server.forge"), SOURCE).expect("write server source");
    let mut config = String::from(
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    );
    if let Some(root) = storage_root {
        config.push_str(&format!(
            "\n[storage]\nroot = \"{}\"\n",
            root.to_string_lossy().replace('\\', "/")
        ));
    }
    let config_path = dir.join("forge.config.toml");
    std::fs::write(&config_path, config).expect("write config");
    config_path
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    listener.local_addr().unwrap().port()
}

fn server_command(
    kind: Kind,
    dir: &Path,
    config: &Path,
    port: u16,
    env_root: Option<&Path>,
) -> Command {
    let mut cmd = match kind {
        Kind::ForgeServe => {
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
        Kind::Generated => {
            let mut cmd = Command::new(generated_binary());
            cmd.args(["--host", "127.0.0.1", "--port", &port.to_string()]);
            cmd
        }
    };
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_CONFIG", config)
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_HANDLER_TIMEOUT_SECS")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(root) = env_root {
        cmd.env("FORGE_STORAGE_ROOT", root);
    }
    cmd
}

async fn wait_ready(child: &mut Child, port: u16, label: &str) {
    let deadline = Instant::now() + READY_TIMEOUT;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    loop {
        if let Some(status) = child.try_wait().expect("poll server") {
            let mut stderr = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr).await;
            }
            panic!("{label}: server exited before answering HTTP: {status}; stderr:\n{stderr}");
        }
        if client
            .get(format!("http://127.0.0.1:{port}/__forge_probe"))
            .send()
            .await
            .is_ok()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label}: timed out waiting for server on port {port}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_fatal(
    case: &str,
    kind: Kind,
    mut cmd: Command,
    root: &Path,
    expected_detail: &str,
    port: u16,
) {
    let child = cmd.spawn().expect("spawn server");
    let output = tokio::time::timeout(OPEN_TIMEOUT, child.wait_with_output())
        .await
        .unwrap_or_else(|_| {
            panic!("{case} ({kind:?}): server stayed running after its storage failed to open")
        })
        .expect("collect server output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{case} ({kind:?}) must exit 1; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let error_lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("Error:"))
        .collect();
    assert_eq!(
        error_lines.len(),
        1,
        "{case} ({kind:?}) must print one Error line; stderr:\n{stderr}"
    );
    // TOML configs write Windows paths with `/`; compare root spellings
    // across both separator styles.
    let normalize = |s: &str| s.replace('\\', "/");
    let root_text = normalize(&root.display().to_string());
    let error_line = normalize(error_lines[0]);
    assert!(
        error_line.contains(&root_text),
        "{case} ({kind:?}) error must name the root '{root_text}': {}",
        error_lines[0]
    );
    assert!(
        error_lines[0].contains(expected_detail),
        "{case} ({kind:?}) error must mention '{expected_detail}': {}",
        error_lines[0]
    );
    assert!(
        !stderr.contains("Warning: could not open"),
        "{case} ({kind:?}) must not start without storage; stderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("Listening on"),
        "{case} ({kind:?}) must not report readiness; stdout:\n{stdout}"
    );
    std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("no server process may be left listening");
}

/// Configure ForgeServe through `[storage] root` and a generated server through
/// `FORGE_STORAGE_ROOT`, so both configuration routes are exercised.
fn configured_command(kind: Kind, dir: &Path, root: &Path, port: u16) -> Command {
    match kind {
        Kind::ForgeServe => {
            let config = write_project(dir, Some(root));
            server_command(kind, dir, &config, port, None)
        }
        Kind::Generated => {
            let config = write_project(dir, None);
            server_command(kind, dir, &config, port, Some(root))
        }
    }
}

#[tokio::test]
async fn configured_root_in_use_stops_servers_before_listening() {
    let _guard = SERVER_LOCK.lock().await;

    for kind in [Kind::ForgeServe, Kind::Generated] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("storage");
        std::fs::create_dir_all(&root).expect("create storage root");
        let _holder = ForgeStorage::open(&root.join(kind.state_file())).expect("hold store lock");
        let port = free_port();
        let cmd = configured_command(kind, dir.path(), &root, port);
        assert_fatal(
            "root in use",
            kind,
            cmd,
            &root,
            "in use by another forge process",
            port,
        )
        .await;
    }

    // The wake-secret store is opened too: a lock on it is just as fatal.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("storage");
    std::fs::create_dir_all(&root).expect("create storage root");
    let _holder =
        ForgeStorage::open(&root.join(ForgeStorage::WAKE_SECRETS_DB)).expect("hold wake lock");
    let port = free_port();
    let cmd = configured_command(Kind::ForgeServe, dir.path(), &root, port);
    assert_fatal(
        "wake store in use",
        Kind::ForgeServe,
        cmd,
        &root,
        "in use by another forge process",
        port,
    )
    .await;
    ForgeStorage::open(&root.join("server.redb")).expect("the data store lock must be released");
}

#[tokio::test]
async fn damaged_store_stops_servers_before_listening() {
    let _guard = SERVER_LOCK.lock().await;

    for kind in [Kind::ForgeServe, Kind::Generated] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("storage");
        std::fs::create_dir_all(&root).expect("create storage root");
        std::fs::write(root.join(kind.state_file()), b"this is not a redb database")
            .expect("write damaged store");
        let port = free_port();
        let cmd = configured_command(kind, dir.path(), &root, port);
        assert_fatal(
            "damaged configured store",
            kind,
            cmd,
            &root,
            "not a redb database",
            port,
        )
        .await;
    }

    // A damaged wake-secret store is fatal even when the data store opens.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("storage");
    std::fs::create_dir_all(&root).expect("create storage root");
    std::fs::write(
        root.join(ForgeStorage::WAKE_SECRETS_DB),
        b"this is not a redb database",
    )
    .expect("write damaged wake store");
    let port = free_port();
    let cmd = configured_command(Kind::ForgeServe, dir.path(), &root, port);
    assert_fatal(
        "damaged wake store",
        Kind::ForgeServe,
        cmd,
        &root,
        "wake storage root",
        port,
    )
    .await;

    // With nothing configured, the legacy default store still counts as an
    // existing store when its file is there and cannot be opened.
    for kind in [Kind::ForgeServe, Kind::Generated] {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = write_project(dir.path(), None);
        let default_root = dir.path().join(".forge-data");
        std::fs::create_dir_all(&default_root).expect("create default storage root");
        std::fs::write(
            default_root.join(kind.state_file()),
            b"this is not a redb database",
        )
        .expect("write damaged default store");
        let port = free_port();
        let cmd = server_command(kind, dir.path(), &config, port, None);
        assert_fatal(
            "damaged existing default store",
            kind,
            cmd,
            Path::new(".forge-data"),
            "not a redb database",
            port,
        )
        .await;
    }
}

#[cfg(unix)]
struct ReadOnlyDir {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl ReadOnlyDir {
    fn new(path: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .expect("stat directory")
            .permissions()
            .mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555))
            .expect("make directory read-only");
        Self {
            path: path.to_path_buf(),
            mode,
        }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_directory_only_skips_storage_when_unconfigured() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!(
            "skipping read-only storage test: running as root bypasses directory permissions"
        );
        return;
    }
    let _guard = SERVER_LOCK.lock().await;

    // Control: nothing configured and the default directory cannot be created,
    // or exists without a store and is read-only: both servers start without
    // storage and keep the warning.
    for (kind, existing) in [
        (Kind::ForgeServe, false),
        (Kind::Generated, false),
        (Kind::ForgeServe, true),
        (Kind::Generated, true),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = write_project(dir.path(), None);
        let data = dir.path().join(".forge-data");
        if existing {
            std::fs::create_dir(&data).expect("create default storage directory");
        }
        let _restore = ReadOnlyDir::new(if existing { &data } else { dir.path() });
        let port = free_port();
        let mut cmd = server_command(kind, dir.path(), &config, port, None);
        let mut child = cmd.spawn().expect("spawn server");
        wait_ready(&mut child, port, &format!("{kind:?} read-only control")).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let health = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            .expect("health request");
        assert_eq!(
            health.status(),
            200,
            "{kind:?} must still start without storage in a read-only directory"
        );
        assert_eq!(health.text().await.expect("health text"), "ok");
        assert_eq!(
            data.exists(),
            existing,
            "{kind:?} must not create the default storage directory"
        );
        child.start_kill().expect("stop control server");
        let output = tokio::time::timeout(OPEN_TIMEOUT, child.wait_with_output())
            .await
            .expect("control server must stop")
            .expect("collect control output");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Warning: could not open storage"),
            "{kind:?} must keep the storage warning; stderr:\n{stderr}"
        );
        if matches!(kind, Kind::ForgeServe) {
            assert!(
                stderr.contains("Warning: could not open wake storage"),
                "forge serve must keep the wake storage warning; stderr:\n{stderr}"
            );
        }
        assert!(
            !stderr.lines().any(|line| line.starts_with("Error:")),
            "{kind:?} must not fail when unconfigured storage is unavailable; stderr:\n{stderr}"
        );
    }

    // A configured root that cannot be created is fatal for both servers.
    for kind in [Kind::ForgeServe, Kind::Generated] {
        let dir = tempfile::tempdir().expect("tempdir");
        let readonly_parent = tempfile::tempdir().expect("read-only parent");
        let root = readonly_parent.path().join("storage");
        let port = free_port();
        let cmd = configured_command(kind, dir.path(), &root, port);
        let _restore = ReadOnlyDir::new(readonly_parent.path());
        assert_fatal(
            "configured uncreatable root",
            kind,
            cmd,
            &root,
            "failed to open storage root",
            port,
        )
        .await;
    }
}
