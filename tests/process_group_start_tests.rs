//! Process start working-directory acceptance test (#904): a command keeps the
//! directory the caller gave. Without an active worktree nothing is resolved
//! or rewritten; with one, only the reservation uses the canonical path and a
//! directory the spawn cannot use is reported by the spawn itself.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use forge::runtime::process_group;
use forge::runtime::sandbox::create_worktree;

const LIMIT: Duration = Duration::from_secs(10);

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

async fn wait_for_async(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn exit_command(dir: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", "exit 0"]);
    command.current_dir(dir);
    command
}

fn assert_start_fails_without_resolution_error(mut command: tokio::process::Command, dir: &str) {
    match process_group::start(&mut command) {
        Ok(mut group) => {
            group.kill();
            panic!("a command whose working directory '{dir}' is unusable must not start");
        }
        Err(err) => {
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::NotFound,
                "the spawn must report the missing directory: {err}"
            );
            assert!(
                !err.to_string()
                    .contains("failed to resolve working directory"),
                "the start must not replace the spawn error with a resolution error: {err}"
            );
        }
    }
    assert_eq!(
        command.as_std().get_current_dir(),
        Some(Path::new(dir)),
        "the command must keep the working directory the caller gave"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_keep_the_working_directory_the_caller_gave() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    std::fs::create_dir_all(root.join("rel")).expect("create rel dir");
    std::env::set_current_dir(&root).expect("enter project dir");

    // Without an active worktree nothing is resolved or rewritten.
    let mut command = exit_command("rel");
    let mut group = process_group::start(&mut command).expect("start in relative dir");
    assert_eq!(command.as_std().get_current_dir(), Some(Path::new("rel")));
    assert!(group.wait().await.expect("wait").success());

    let command = exit_command("");
    assert_start_fails_without_resolution_error(command, "");

    let command = exit_command("missing");
    assert_start_fails_without_resolution_error(command, "missing");

    // With an active worktree the canonical path is used only for the
    // reservation; the command itself is still not rewritten.
    run_git(&root, &["init", "-q"]);
    run_git(
        &root,
        &["config", "user.email", "forge-test@example.invalid"],
    );
    run_git(&root, &["config", "user.name", "forge test"]);
    std::fs::write(root.join("seed.txt"), "seed").expect("seed file");
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-q", "-m", "seed"]);
    let worktree = create_worktree("904-start")
        .await
        .expect("create the worktree");
    let path = worktree.path().to_path_buf();

    let mut command = exit_command("rel");
    let mut group =
        process_group::start(&mut command).expect("start in relative dir with a worktree active");
    assert_eq!(command.as_std().get_current_dir(), Some(Path::new("rel")));
    assert!(group.wait().await.expect("wait").success());

    let command = exit_command("missing-rel");
    assert_start_fails_without_resolution_error(command, "missing-rel");

    let command = exit_command("");
    assert_start_fails_without_resolution_error(command, "");

    drop(worktree);
    wait_for_async("the worktree to be removed", || !path.exists()).await;
}
