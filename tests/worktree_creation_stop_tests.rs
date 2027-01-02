//! Worktree creation stop acceptance test (#904): a creation in progress is
//! tracked cleanup of the run owner, so a program stop waits for it and for
//! the removal of a result the stopped run dropped.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::executor::{stop_program_work, RunFuture, TaskExecutor};
use forge::runtime::instance_registry::{InstanceRegistry, SharedInstanceRegistry};
use forge::runtime::sandbox::worktree_path;
use forge::runtime::task_owner::RunOwner;

const LIMIT: Duration = Duration::from_secs(15);

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn real_git() -> String {
    let path = std::env::var_os("PATH").expect("PATH must be set");
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return candidate.display().to_string();
        }
    }
    panic!("git must be on PATH");
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn parse_program(src: &str) -> forge::ast::Program {
    forge::parser::parse(src).expect("test source must parse")
}

fn mock_providers() -> Arc<ProviderRegistry> {
    Arc::new(
        ProviderRegistry::from_config(ForgeConfig::default_mock_config())
            .expect("mock provider registry"),
    )
}

fn empty_registry() -> SharedInstanceRegistry {
    Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()))
}

async fn wait_for_file(what: &str, path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_waits_for_a_worktree_creation_and_removes_its_result() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    run_git(&root, &["init", "-q"]);
    run_git(
        &root,
        &["config", "user.email", "forge-test@example.invalid"],
    );
    run_git(&root, &["config", "user.name", "forge test"]);
    std::fs::write(root.join("seed.txt"), "seed").expect("seed file");
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-q", "-m", "seed"]);

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("create wrapper dir");
    let git = real_git();
    let slow = root.join("add-slow");
    let started = root.join("add-started");
    let release = root.join("add-release");
    let done = root.join("add-done");
    let script = bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"add\" ] && [ -e {slow} ]; then\n\
               : > {started}\n\
               while [ ! -e {release} ]; do sleep 0.01; done\n\
               {git} \"$@\" || exit $?\n\
               : > {done}\n\
               exit 0\n\
             fi\n\
             exec {git} \"$@\"\n",
            slow = shell_quote(&slow),
            started = shell_quote(&started),
            release = shell_quote(&release),
            done = shell_quote(&done),
            git = shell_quote(Path::new(&git)),
        ),
    )
    .expect("write git wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod git wrapper");

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(&old_path);
    std::env::set_var("PATH", path);
    std::env::set_current_dir(&root).expect("enter repo dir");
    std::fs::write(&slow, "slow").expect("enable slow add");

    let branch = "904-stop-create";
    let worktree = root.join(worktree_path(branch));
    let source = format!(
        r#"agent child
  on start
    say "child"

fn main
  spawn child as "c"
    isolate worktree "{branch}"
"#
    );
    let owner = RunOwner::new();
    let registry = empty_registry();
    let (executor, stop) = TaskExecutor::new(parse_program(&source), mock_providers(), None)
        .with_stdout_echo(false)
        .with_run_owner(owner.clone())
        .with_instance_registry(registry.clone())
        .prepare_run();
    let mut run: Option<RunFuture<'static>> = Some(Box::pin(async move {
        let _ = executor.run().await;
        Ok(())
    }));

    tokio::select! {
        biased;
        result = run.as_mut().unwrap() => panic!("run ended before creation started: {result:?}"),
        _ = wait_for_file("git worktree add to start", &started) => {}
    }
    let mut stop_task = tokio::spawn(async move {
        let clean = stop_program_work(&stop, LIMIT, &mut run).await;
        (clean, run.is_none())
    });
    let early = tokio::time::timeout(Duration::from_millis(500), &mut stop_task).await;
    let stop_waited = early.is_err();
    if stop_waited {
        assert_eq!(
            owner.cleanup_running(),
            1,
            "a worktree creation in progress must be tracked cleanup on the run owner"
        );
    }

    // Release the wrapper so the stopped run's creation result is dropped and
    // removed while the stop still waits on the owner.
    std::fs::write(&release, "go").expect("release git wrapper");
    wait_for_file("git worktree add to finish", &done).await;

    let (clean, run_consumed) = match early {
        Ok(joined) => joined.expect("stop task panicked"),
        Err(_) => tokio::time::timeout(LIMIT, stop_task)
            .await
            .expect("stop did not return after the creation finished")
            .expect("stop task panicked"),
    };
    assert!(
        stop_waited,
        "the stop must wait for the tracked worktree creation"
    );
    assert!(clean, "the stop must end cleanly within its limit");
    assert!(run_consumed, "the stop must consume the run future");
    assert_eq!(
        owner.cleanup_running(),
        0,
        "the owner must have no cleanup left"
    );
    assert_eq!(owner.running(), 0, "the owner must have no task left");
    assert!(
        !worktree.exists(),
        "the worktree created for the stopped run must be removed before the stop returns"
    );
}
