//! Worktree creation error and rollback acceptance tests (#913).

#![cfg(unix)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use forge::runtime::sandbox::{create_worktree, worktree_path};

const LIMIT: Duration = Duration::from_secs(10);
static ENV_LOCK: Mutex<()> = Mutex::new(());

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

fn init_repo(dir: &Path) {
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "forge-test@example.invalid"]);
    run_git(dir, &["config", "user.name", "forge test"]);
    std::fs::write(dir.join("seed.txt"), "seed").expect("seed file");
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "seed"]);
}

fn branch_exists(dir: &Path, branch: &str) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

async fn wait_for_async(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct EnvGuard {
    cwd: PathBuf,
    path: Option<OsString>,
}

impl EnvGuard {
    fn enter(dir: &Path, extra_path: Option<&Path>) -> Self {
        let cwd = std::env::current_dir().expect("current dir");
        let old_path = std::env::var_os("PATH");
        if let Some(extra) = extra_path {
            let mut path = OsString::from(extra);
            path.push(":");
            path.push(std::env::var_os("PATH").unwrap_or_default());
            std::env::set_var("PATH", path);
        }
        std::env::set_current_dir(dir).expect("enter repo dir");
        Self {
            cwd,
            path: extra_path.and(old_path),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            std::env::set_var("PATH", path);
        }
        let _ = std::env::set_current_dir(&self.cwd);
    }
}

#[test]
fn creation_with_a_branch_checked_out_elsewhere_names_that_worktree() {
    let _serial = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    init_repo(&root);
    let other_dir = tempfile::tempdir().expect("other temp dir");
    let other_root = std::fs::canonicalize(other_dir.path()).expect("canonical other dir");
    let other = other_root.join("other");
    let other_text = other.to_string_lossy().to_string();
    let branch = "913-checked-out";
    run_git(
        &root,
        &["worktree", "add", "-q", "-b", branch, "--", &other_text],
    );

    let _env = EnvGuard::enter(&root, None);
    let runtime = runtime();
    let error = runtime.block_on(async {
        create_worktree(branch)
            .await
            .expect_err("a branch checked out elsewhere must be refused")
    });
    assert!(
        error.contains("is already used by worktree"),
        "the refusal must keep git's first error: {error}"
    );
    assert!(
        error.contains(&other_text),
        "the refusal must name the other worktree: {error}"
    );
    assert!(
        !root.join(worktree_path(branch)).exists(),
        "the refused creation must remove its own directory"
    );
}

#[test]
fn creation_with_an_invalid_branch_name_keeps_git_error() {
    let _serial = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    init_repo(&root);
    let _env = EnvGuard::enter(&root, None);
    let runtime = runtime();
    let branch = "913..invalid";
    let error = runtime.block_on(async {
        create_worktree(branch)
            .await
            .expect_err("an invalid branch name must fail")
    });
    assert!(
        error.contains("not a valid branch name"),
        "the invalid name error must stay as before: {error}"
    );
    assert!(
        !root.join(worktree_path(branch)).exists(),
        "the failed creation must remove its own directory"
    );
    assert!(
        !branch_exists(&root, branch),
        "the failed creation must not leave a branch"
    );
}

#[test]
fn creation_accepts_a_branch_that_only_exists_on_a_remote() {
    let _serial = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    init_repo(&root);
    let origin_dir = tempfile::tempdir().expect("origin temp dir");
    let origin_root = std::fs::canonicalize(origin_dir.path()).expect("canonical origin dir");
    let origin = origin_root.join("origin.git");
    let origin_text = origin.to_string_lossy().to_string();
    run_git(&origin_root, &["init", "--bare", "-q", &origin_text]);
    run_git(&root, &["remote", "add", "origin", &origin_text]);
    let branch = "913-remote";
    let pushed = format!("HEAD:refs/heads/{branch}");
    run_git(&root, &["push", "-q", "origin", &pushed]);
    run_git(&root, &["fetch", "-q", "origin"]);
    assert!(
        !branch_exists(&root, branch),
        "the branch must exist only on the remote"
    );

    let _env = EnvGuard::enter(&root, None);
    let runtime = runtime();
    runtime.block_on(async {
        let handle = create_worktree(branch)
            .await
            .expect("a branch only on a remote must create its worktree");
        let path = handle.path().to_path_buf();
        assert!(
            path.join(".git").exists(),
            "the worktree must be created from the remote branch"
        );
        drop(handle);
        wait_for_async("worktree removal", || !path.exists()).await;
    });
    assert!(
        branch_exists(&root, branch),
        "the remote branch becomes a local branch as before"
    );
}

#[test]
fn failed_creation_with_git_lock_still_rolls_back() {
    let _serial = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    init_repo(&root);
    let branch = "913-locked-create";
    let worktree = root.join(worktree_path(branch));
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("create wrapper dir");
    let git = real_git();
    let script = bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"add\" ]; then\n\
               {git} \"$@\"\n\
               status=$?\n\
               if [ $status -eq 0 ]; then\n\
                 {git} worktree lock {worktree}\n\
               fi\n\
               exit 1\n\
             fi\n\
             exec {git} \"$@\"\n",
            git = shell_quote(Path::new(&git)),
            worktree = shell_quote(&worktree),
        ),
    )
    .expect("write git wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod git wrapper");

    let _env = EnvGuard::enter(&root, Some(&bin));
    let runtime = runtime();
    let error = runtime.block_on(async {
        create_worktree(branch)
            .await
            .expect_err("the failing add must be reported")
    });
    assert!(
        !worktree.exists(),
        "the failed creation must remove its locked directory: {error}"
    );
    assert!(
        !branch_exists(&root, branch),
        "the failed creation must remove the branch it made: {error}"
    );
    assert!(
        !error.contains("rollback failed"),
        "the rollback must clear git's lock and finish: {error}"
    );
}
