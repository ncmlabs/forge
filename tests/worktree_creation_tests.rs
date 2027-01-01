//! Worktree creation acceptance tests (#904): a worktree being created is one
//! operation; nothing starts in it before it is complete, a cancelled creator
//! leaves no worktree behind, and a failed creation removes only what it made.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use forge::runtime::process_group;
use forge::runtime::sandbox;

const LIMIT: Duration = Duration::from_secs(10);

async fn wait_for_async(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "go");
    }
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

#[test]
fn creating_worktree_blocks_starts_cancelled_creation_cleans_up_and_failed_add_rolls_back() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical repo dir");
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
    let started = root.join("add-started");
    let release = root.join("add-release");
    let done = root.join("add-done");
    let slow = root.join("add-slow");
    let fail_add = root.join("add-fail");
    let fail_after_add = root.join("add-fail-after");
    let script = bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"add\" ]; then\n\
               if [ -e {fail_add} ]; then exit 1; fi\n\
               if [ -e {slow} ]; then\n\
                 : > {started}\n\
                 while [ ! -e {release} ]; do sleep 0.01; done\n\
                 {git} \"$@\" || exit $?\n\
                 : > {done}\n\
                 exit 0\n\
               fi\n\
               if [ -e {fail_after} ]; then\n\
                 {git} \"$@\"\n\
                 exit 1\n\
               fi\n\
             fi\n\
             exec {git} \"$@\"\n",
            fail_add = shell_quote(&fail_add),
            slow = shell_quote(&slow),
            started = shell_quote(&started),
            release = shell_quote(&release),
            done = shell_quote(&done),
            fail_after = shell_quote(&fail_after_add),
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

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let _release_on_drop = ReleaseOnDrop(release.clone());
        let branch = "904-create";
        let worktree = root.join(".forge-data/worktrees").join(branch);

        // 1. A creator cancelled while git works leaves no worktree or marker.
        std::fs::write(&slow, "slow").expect("enable slow add");
        let creator = tokio::spawn(sandbox::create_worktree("904-create"));
        wait_for_async("slow git worktree add to start", || started.exists()).await;

        // A directory below the worktree that does not exist yet is missing,
        // also through a link: the checkout may make it before the spawn.
        let sub = worktree.join("sub");
        let link = root.join("link-to-sub");
        std::os::unix::fs::symlink(&sub, &link).expect("link to the missing directory");
        for dir in [&sub, &link] {
            let mut command = tokio::process::Command::new("sh");
            command.args(["-c", "true"]).current_dir(dir);
            let err = match process_group::start(&mut command) {
                Ok(_) => panic!("a process must not start below a worktree being created"),
                Err(err) => err,
            };
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
        }

        // While creation is in progress, starting a process inside it is refused.
        std::fs::create_dir_all(&worktree).expect("create partial worktree dir");
        let marker = worktree.join("ran");
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "printf ran > ran"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.current_dir(&worktree);
        let err = match process_group::start(&mut command) {
            Ok(_) => panic!("a process must not start in a worktree being created"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("being created"),
            "the refusal must say the worktree is being created: {err}"
        );
        assert!(
            err.to_string().contains(&worktree.display().to_string()),
            "the refusal must name the worktree: {err}"
        );
        assert!(!marker.exists(), "the refused command must not run");
        std::fs::remove_dir(&worktree).expect("remove partial dir before git add");

        creator.abort();
        assert!(
            creator.await.is_err_and(|err| err.is_cancelled()),
            "the creator task must be cancelled"
        );
        std::fs::write(&release, "go").expect("release git worktree add");
        wait_for_async("git worktree add to finish", || done.exists()).await;
        wait_for_async("cancelled worktree removal", || !worktree.exists()).await;

        // 2. The same branch can be created again and removes cleanly on drop.
        std::fs::remove_file(&slow).expect("disable slow add");
        let handle = sandbox::create_worktree("904-create")
            .await
            .expect("create the same branch again");
        assert!(worktree.exists(), "the new worktree must exist");
        assert!(branch_exists(&root, "904-create"));
        drop(handle);
        wait_for_async("recreated worktree removal", || !worktree.exists()).await;

        // 3. A failed add keeps a branch it did not make.
        run_git(&root, &["branch", "904-keep"]);
        std::fs::write(&fail_add, "fail").expect("enable failing add");
        assert!(
            sandbox::create_worktree("904-keep").await.is_err(),
            "the failing add must report an error"
        );
        assert!(
            branch_exists(&root, "904-keep"),
            "a pre-existing branch must survive a failed creation"
        );
        assert!(!root.join(".forge-data/worktrees/904-keep").exists());
        std::fs::remove_file(&fail_add).expect("disable failing add");

        // 4. A failed add removes the directory and branch this attempt made.
        std::fs::write(&fail_after_add, "fail after add").expect("enable fail-after-add");
        assert!(
            sandbox::create_worktree("904-made").await.is_err(),
            "the failing add must report an error"
        );
        assert!(
            !root.join(".forge-data/worktrees/904-made").exists(),
            "the directory made by the failed creation must be removed"
        );
        assert!(
            !branch_exists(&root, "904-made"),
            "the branch made by the failed creation must be removed"
        );
        std::fs::remove_file(&fail_after_add).expect("disable fail-after-add");

        // A name that starts with a dash is a name, not an option.
        let error = sandbox::create_worktree("--list")
            .await
            .expect_err("git does not allow such a branch name");
        assert!(error.contains("not a valid branch name"), "{error}");

        // 5. A directory that is already there belongs to someone else: the
        // creation is refused, its content stays, and no marker stays behind.
        let foreign = root.join(".forge-data/worktrees/904-foreign");
        std::fs::create_dir(&foreign).expect("create foreign dir");
        std::fs::write(foreign.join("keep.txt"), "keep").expect("write foreign file");
        assert!(
            sandbox::create_worktree("904-foreign").await.is_err(),
            "an existing directory must refuse the creation"
        );
        assert!(foreign.join("keep.txt").exists());
        assert!(!branch_exists(&root, "904-foreign"));
        std::fs::remove_dir_all(&foreign).expect("remove foreign dir");
        let handle = sandbox::create_worktree("904-foreign")
            .await
            .expect("the refused creation must leave no marker behind");
        drop(handle);

        // 6. A repository without a commit gets a worktree with an unborn branch.
        let unborn = root.join("unborn");
        std::fs::create_dir(&unborn).expect("create repo dir");
        run_git(&unborn, &["init", "-q"]);
        std::env::set_current_dir(&unborn).expect("enter repo dir");
        let handle = sandbox::create_worktree("904-first")
            .await
            .expect("a repository without a commit can have a worktree");
        assert!(handle.path().join(".git").exists());
        drop(handle);
        let gone = unborn.join(".forge-data/worktrees/904-first");
        wait_for_async("removal of the unborn worktree", || !gone.exists()).await;
    });
}
