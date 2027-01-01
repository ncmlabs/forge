//! Worktree recreation acceptance test (#904): an old removal that is still
//! finishing must never touch a worktree recreated at the same path, and a
//! worktree recreated only after the old one is fully released removes its own
//! directory when its lease ends.

#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use forge::runtime::process_group;
use forge::runtime::sandbox::create_worktree;

const LIMIT: Duration = Duration::from_secs(15);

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recreating_a_worktree_keeps_the_old_removal_away() {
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
    std::env::set_current_dir(&root).expect("enter repo dir");

    let branch = "904-recreate";
    let worktree = create_worktree(branch)
        .await
        .expect("create the first worktree");
    let path = worktree.path().to_path_buf();

    // A process running in the worktree holds a reservation, so the old
    // removal cannot finish while the handle is gone.
    let mut command = tokio::process::Command::new("sh");
    command
        .args(["-c", "sleep 60"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.current_dir(&path);
    let mut holder = process_group::start(&mut command).expect("start the holder process");
    drop(worktree);

    // Remove the directory by hand and let the old registry entry stay behind
    // while its reservation is still held.
    std::fs::remove_dir_all(&path).expect("remove the worktree directory");
    run_git(&root, &["worktree", "prune"]);

    let attempt = tokio::time::timeout(LIMIT, create_worktree(branch))
        .await
        .expect("recreation attempt did not return");
    match attempt {
        Ok(_) => {
            panic!("a worktree with a live reservation must not be recreated over its old removal")
        }
        Err(error) => assert!(
            error.contains("already exists"),
            "the refusal must be a collision error: {error}"
        ),
    }

    // Once the holder is gone the old removal retries, clears the registry and
    // a fresh creation succeeds; its own lease removes its own directory.
    holder.kill();
    let _ = holder.wait().await.expect("reap the holder");
    let recreated = tokio::time::timeout(LIMIT, async {
        loop {
            match create_worktree(branch).await {
                Ok(worktree) => return worktree,
                Err(error) => {
                    assert!(
                        error.contains("already exists") || error.contains("being removed"),
                        "unexpected recreation failure: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    })
    .await
    .expect("recreation did not succeed after the holder exited");
    assert!(
        path.exists(),
        "the recreated worktree must exist at the same path"
    );
    drop(recreated);
    wait_for_async("the recreated worktree to be removed", || !path.exists()).await;
}
