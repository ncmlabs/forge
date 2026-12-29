// #447 — no silent mock fallback. Config-level contract tests.
//
// Production entrypoints (run/serve/send/check) use
// `ForgeConfig::try_load_or_default()`: a missing config file with no
// explicit mock selection is a hard error, never a silent mock provider.
use forge::config::ForgeConfig;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Serialize env mutation across tests in this binary: config lookups touch
/// process-global state (env vars + cwd).
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const ISOLATED_ENV_VARS: [&str; 7] = [
    "FORGE_CONFIG",
    "FORGE_APP_CONFIG",
    "FORGE_MOCK",
    "FORGE_PROVIDER",
    "FORGE_BUDGET",
    "FORGE_STATIC_ROOT",
    "HOME",
];

struct IsolatedEnv {
    _lock: std::sync::MutexGuard<'static, ()>,
    old_cwd: std::path::PathBuf,
    _tmp: tempfile::TempDir,
    saved_env: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl IsolatedEnv {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_cwd = std::env::current_dir().unwrap();
        let saved_env: Vec<_> = ISOLATED_ENV_VARS
            .iter()
            .map(|&var| (var, std::env::var_os(var)))
            .collect();
        for var in ISOLATED_ENV_VARS {
            std::env::remove_var(var);
        }
        std::env::set_current_dir(tmp.path()).unwrap();
        // Never read the developer's ~/.forge/config.toml.
        std::env::set_var("HOME", tmp.path());
        IsolatedEnv {
            _lock: lock,
            old_cwd,
            _tmp: tmp,
            saved_env,
        }
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        for (var, value) in self.saved_env.drain(..) {
            match value {
                Some(value) => std::env::set_var(var, value),
                None => std::env::remove_var(var),
            }
        }
        let _ = std::env::set_current_dir(&self.old_cwd);
    }
}

/// Missing config + no explicit mock ⇒ hard error mentioning mock and the way out.
#[test]
fn missing_config_without_explicit_mock_is_hard_error() {
    let _env = IsolatedEnv::new();
    let result = ForgeConfig::try_load_or_default();
    assert!(
        result.is_err(),
        "missing config without explicit mock must hard-error, got default={:?}",
        result.ok().map(|c| c.llm.default)
    );
    let msg = result.err().unwrap().to_string();
    assert!(
        msg.contains("mock"),
        "error must explain the mock escape hatch: {msg}"
    );
    assert!(
        msg.contains("FORGE_MOCK") || msg.contains("FORGE_PROVIDER"),
        "error must name the explicit-selection env vars: {msg}"
    );
}

/// FORGE_MOCK=1 is an explicit mock selection: fallback allowed.
#[test]
fn missing_config_with_forge_mock_1_falls_back_explicitly() {
    let _env = IsolatedEnv::new();
    std::env::set_var("FORGE_MOCK", "1");
    let result = ForgeConfig::try_load_or_default();
    assert!(result.is_ok(), "{:?}", result.err());
    assert_eq!(result.unwrap().llm.default, "mock");
}

/// FORGE_PROVIDER=mock is the other explicit selection path.
#[test]
fn missing_config_with_forge_provider_mock_falls_back_explicitly() {
    let _env = IsolatedEnv::new();
    std::env::set_var("FORGE_PROVIDER", "mock");
    let result = ForgeConfig::try_load_or_default();
    assert!(result.is_ok(), "{:?}", result.err());
    assert_eq!(result.unwrap().llm.default, "mock");
}

/// A pinned FORGE_CONFIG that does not exist is a hard error in production.
#[test]
fn pinned_forge_config_missing_is_hard_error() {
    let _env = IsolatedEnv::new();
    std::env::set_var("FORGE_CONFIG", "/definitely/not/a/real/config.toml");
    let result = ForgeConfig::try_load_or_default();
    assert!(
        result.is_err(),
        "pinned-but-missing FORGE_CONFIG must hard-error; silent mock would mask a broken launch"
    );
}

/// A pinned config that exists but fails validation is surfaced, not swallowed.
#[test]
fn pinned_forge_config_broken_is_hard_error() {
    let _env = IsolatedEnv::new();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("bad.config.toml");
    std::fs::write(
        &path,
        "[llm]\ndefault = \"no-such-provider\"\n\n[providers.mock]\ntype = \"mock\"\n",
    )
    .unwrap();
    std::env::set_var("FORGE_CONFIG", path.display().to_string());
    let result = ForgeConfig::try_load_or_default();
    assert!(
        result.is_err(),
        "broken config must hard-error (bad default provider)"
    );
    let msg = result.err().unwrap().to_string();
    assert!(
        msg.contains("no-such-provider"),
        "error must name the offending provider: {msg}"
    );
}

/// A real config file loads normally — mock never involved.
#[test]
fn valid_config_loads_normally() {
    let _env = IsolatedEnv::new();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("forge.config.toml");
    std::fs::write(
        &path,
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n",
    )
    .unwrap();
    std::env::set_var("FORGE_CONFIG", path.display().to_string());
    let result = ForgeConfig::try_load_or_default();
    assert!(result.is_ok(), "{:?}", result.err());
    assert_eq!(result.unwrap().llm.default, "mock");
}

/// #625 — a pinned FORGE_CONFIG that cannot be loaded is an error in the
/// legacy ambient loader too, not a warning plus mock config.
#[test]
fn load_or_default_missing_pinned_forge_config_is_error() {
    let _env = IsolatedEnv::new();
    let missing = "/definitely/not/a/real/config.toml";
    std::env::set_var("FORGE_CONFIG", missing);
    let err =
        ForgeConfig::load_or_default().expect_err("missing FORGE_CONFIG must fail load_or_default");
    let msg = err.to_string();
    assert!(msg.contains(missing), "error must name the path: {msg}");
}

/// #625 — an invalid pinned config names its path through every loader.
#[test]
fn load_or_default_invalid_pinned_forge_config_names_path() {
    let _env = IsolatedEnv::new();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("broken.config.toml");
    std::fs::write(
        &path,
        "[llm]\ndefault = \"no-such-provider\"\n\n[providers.mock]\ntype = \"mock\"\n",
    )
    .unwrap();
    let path_str = path.display().to_string();
    std::env::set_var("FORGE_CONFIG", &path_str);
    let err =
        ForgeConfig::load_or_default().expect_err("invalid FORGE_CONFIG must fail load_or_default");
    let msg = err.to_string();
    assert!(msg.contains(&path_str), "error must name the path: {msg}");
    assert!(
        msg.contains("no-such-provider"),
        "error must keep the cause: {msg}"
    );
}

/// #625 — an empty FORGE_CONFIG is a missing path, as in
/// `try_load_or_default` before the fix, unless mock is explicitly selected.
#[test]
fn empty_forge_config_is_missing_unless_explicit_mock() {
    let _env = IsolatedEnv::new();
    std::env::set_var("FORGE_CONFIG", "");
    let err = ForgeConfig::try_load_or_default()
        .expect_err("empty FORGE_CONFIG must be treated as a missing path");
    assert!(
        err.to_string()
            .contains("FORGE_* config override points to a missing file"),
        "{err}"
    );

    std::env::set_var("FORGE_MOCK", "1");
    let config = ForgeConfig::try_load_or_default().expect("explicit mock permits empty override");
    assert_eq!(config.llm.default, "mock");
}

/// #447/#625 — explicit mock still permits a missing FORGE_CONFIG override.
#[test]
fn explicit_mock_allows_missing_forge_config_override() {
    for var in [("FORGE_MOCK", "1"), ("FORGE_PROVIDER", "mock")] {
        let _env = IsolatedEnv::new();
        std::env::set_var("FORGE_CONFIG", "/definitely/not/a/real/config.toml");
        std::env::set_var(var.0, var.1);
        let config = ForgeConfig::try_load_or_default()
            .unwrap_or_else(|e| panic!("{}={} must allow missing override: {e}", var.0, var.1));
        assert_eq!(config.llm.default, "mock");
    }
}

/// #447/#625 — explicit mock also covers a FORGE_CONFIG that exists but is
/// invalid, through both `try_load_or_default` and `load_or_default`.
#[test]
fn explicit_mock_covers_invalid_pinned_forge_config() {
    for var in [("FORGE_MOCK", "1"), ("FORGE_PROVIDER", "mock")] {
        let _env = IsolatedEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("broken.config.toml");
        std::fs::write(
            &path,
            "[llm]\ndefault = \"no-such-provider\"\n\n[providers.mock]\ntype = \"mock\"\n",
        )
        .unwrap();
        std::env::set_var("FORGE_CONFIG", path.display().to_string());
        std::env::set_var(var.0, var.1);
        let try_config = ForgeConfig::try_load_or_default()
            .unwrap_or_else(|e| panic!("try_load_or_default {}={} failed: {e}", var.0, var.1));
        assert_eq!(try_config.llm.default, "mock");
        let default_config = ForgeConfig::load_or_default()
            .unwrap_or_else(|e| panic!("load_or_default {}={} failed: {e}", var.0, var.1));
        assert_eq!(default_config.llm.default, "mock");
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_forge_config_does_not_fall_back_to_another_config() {
    use std::os::unix::ffi::OsStringExt;
    let dir = tempfile::tempdir().unwrap();
    let _env = IsolatedEnv::new();
    std::env::set_current_dir(dir.path()).unwrap();
    std::fs::write(
        dir.path().join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n",
    )
    .unwrap();
    let bad = std::ffi::OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xff]);
    std::env::set_var("FORGE_CONFIG", &bad);
    assert!(
        ForgeConfig::resolve_path().is_err(),
        "non-Unicode FORGE_CONFIG must not fall back to the discovered config"
    );
    assert!(
        ForgeConfig::load_or_default().is_err(),
        "non-Unicode FORGE_CONFIG must not fall back to the discovered config"
    );
}

const EMBEDDED_CONFIG: &str = r#"[llm]
default = "mock"

[llm.budget]
max_cost_usd = 1.0

[providers.mock]
type = "mock"
"#;

/// #625 — without FORGE_CONFIG the embedded config resolves as before.
#[test]
fn resolve_for_binary_uses_embedded_config_without_forge_config() {
    let _env = IsolatedEnv::new();
    let config =
        ForgeConfig::resolve_for_binary(Some(EMBEDDED_CONFIG)).expect("embedded config resolves");
    assert_eq!(config.llm.budget.as_ref().unwrap().max_cost_usd, Some(1.0));
}

/// #625 — a missing FORGE_CONFIG must not fall through to the embedded config.
#[test]
fn resolve_for_binary_missing_forge_config_is_error_not_embedded() {
    let _env = IsolatedEnv::new();
    let missing = "/definitely/not/a/real/config.toml";
    std::env::set_var("FORGE_CONFIG", missing);
    let err = ForgeConfig::resolve_for_binary(Some(EMBEDDED_CONFIG))
        .expect_err("missing FORGE_CONFIG must fail instead of using the embedded config");
    let msg = err.to_string();
    assert!(msg.contains(missing), "error must name the path: {msg}");
}

// ── #625 — CLI commands with a missing FORGE_CONFIG ────────────────────────

const CLI_PROGRAM: &str = r#"fn main
  say "hello"
"#;

fn forge_dir(dir: &Path, envs: &[(&str, &str)], args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_STATIC_ROOT");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd
}

fn write_cli_program(dir: &Path) -> &'static str {
    std::fs::write(dir.join("program.forge"), CLI_PROGRAM).expect("write program");
    "program.forge"
}

fn run_forge_with_stdin(dir: &Path, envs: &[(&str, &str)], args: &[&str], stdin: &str) -> Output {
    let mut child = forge_dir(dir, envs, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forge");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(stdin.as_bytes())
        .expect("write child stdin");
    child.wait_with_output().expect("wait for forge")
}

fn assert_no_storage(dir: &Path) {
    assert!(
        !dir.join(".forge-data").exists(),
        "missing FORGE_CONFIG must not create .forge-data"
    );
    assert!(
        !dir.join(".forge").exists(),
        "missing FORGE_CONFIG must not create .forge"
    );
}

/// #625 — `cost` fails before estimating when FORGE_CONFIG is missing, and
/// reports the usual JSON error envelope.
#[test]
fn cli_cost_missing_forge_config_json_fails() {
    let dir = tempfile::tempdir().unwrap();
    let program = write_cli_program(dir.path());
    let missing = dir.path().join("missing.config.toml");
    let missing_str = missing.display().to_string();
    let output = forge_dir(
        dir.path(),
        &[("FORGE_CONFIG", &missing_str)],
        &["cost", "--json", program],
    )
    .output()
    .expect("run forge cost");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("one JSON error envelope");
    assert_eq!(doc["status"], "error");
    assert_eq!(doc["command"], "cost");
    let msg = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains(&missing_str), "error must name path: {doc}");
    assert_no_storage(dir.path());
}

/// #625 — `store recover` fails before opening or rotating an existing store.
#[test]
fn cli_store_recover_missing_forge_config_fails() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join(".forge-data");
    std::fs::create_dir_all(&storage).unwrap();
    let broken = storage.join("broken.redb");
    std::fs::write(&broken, b"not a redb file").unwrap();
    let missing = dir.path().join("missing.config.toml");
    let missing_str = missing.display().to_string();
    let output = forge_dir(
        dir.path(),
        &[("FORGE_CONFIG", &missing_str)],
        &["store", "recover"],
    )
    .output()
    .expect("run forge store recover");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&missing_str),
        "error must name the path: {stderr}"
    );
    assert!(broken.exists(), "existing store must be untouched");
    assert_eq!(
        std::fs::read_dir(&storage).unwrap().count(),
        1,
        "missing FORGE_CONFIG must not rotate or create files"
    );
}

/// #625 — `wake register` fails before creating storage or storing the secret.
#[test]
fn cli_wake_register_missing_forge_config_fails() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.config.toml");
    let missing_str = missing.display().to_string();
    let output = run_forge_with_stdin(
        dir.path(),
        &[("FORGE_CONFIG", &missing_str)],
        &["wake", "register", "--agent", "a", "--trigger", "t"],
        "topsecret\n",
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&missing_str),
        "error must name the path: {stderr}"
    );
    assert_no_storage(dir.path());
}

/// #625 — `run --dry-run` fails instead of planning on the mock fallback.
#[test]
fn cli_dry_run_missing_forge_config_fails() {
    let dir = tempfile::tempdir().unwrap();
    let program = write_cli_program(dir.path());
    let missing = dir.path().join("missing.config.toml");
    let missing_str = missing.display().to_string();
    let output = forge_dir(
        dir.path(),
        &[("FORGE_CONFIG", &missing_str)],
        &["run", "--dry-run", program],
    )
    .output()
    .expect("run forge run --dry-run");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&missing_str),
        "error must name the path: {stderr}"
    );
    assert_no_storage(dir.path());
}

/// #625 — `serve` returns the config error instead of exiting silently.
#[test]
fn cli_serve_missing_forge_config_fails_with_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("server.forge"),
        "#! boundary: server\n\nendpoint health() -> Text\n  give \"ok\"\n",
    )
    .unwrap();
    let missing = dir.path().join("missing.config.toml");
    let missing_str = missing.display().to_string();
    let output = forge_dir(
        dir.path(),
        &[("FORGE_CONFIG", &missing_str)],
        &["serve", "server.forge"],
    )
    .output()
    .expect("run forge serve");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&missing_str),
        "error must name the path: {stderr}"
    );
    assert_no_storage(dir.path());
}

/// #625 — without FORGE_CONFIG the four ambient commands keep the historical
/// warning-plus-mock fallback.
#[test]
fn cli_ambient_fallback_without_forge_config_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let program = write_cli_program(dir.path());

    let cost = forge_dir(dir.path(), &[], &["cost", "--json", program])
        .output()
        .expect("run forge cost");
    assert!(
        cost.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cost.stderr)
    );
    let cost_doc: serde_json::Value = serde_json::from_slice(&cost.stdout).unwrap();
    assert_eq!(cost_doc["status"], "success");

    let dry_run = forge_dir(dir.path(), &[], &["run", "--dry-run", "--json", program])
        .output()
        .expect("run forge run --dry-run");
    assert!(
        dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_run_doc: serde_json::Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    assert_eq!(dry_run_doc["status"], "success");

    std::fs::create_dir_all(dir.path().join(".forge-data")).unwrap();
    let reclaim = forge_dir(dir.path(), &[], &["store", "recover", "--json"])
        .output()
        .expect("run forge store recover");
    assert!(
        reclaim.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&reclaim.stderr)
    );
    let reclaim_doc: serde_json::Value = serde_json::from_slice(&reclaim.stdout).unwrap();
    assert_eq!(reclaim_doc["status"], "success");

    let wake = forge_dir(dir.path(), &[], &["wake", "list", "--json"])
        .output()
        .expect("run forge wake list");
    assert!(
        wake.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&wake.stderr)
    );
    let wake_doc: serde_json::Value = serde_json::from_slice(&wake.stdout).unwrap();
    assert_eq!(wake_doc["status"], "success");
}
