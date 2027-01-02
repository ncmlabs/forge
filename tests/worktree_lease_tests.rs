//! Real-process acceptance tests for worktree leases (#904).
//!
//! Every test runs the real `forge` binary in a temporary git project. A
//! process that runs in an isolated agent's worktree holds a reservation; the
//! worktree is only removed after the process is confirmed to have exited.
//! A `git` wrapper on the child's PATH records whether the recorded process
//! was still alive when `git worktree remove` ran, so the invariant is checked
//! directly instead of inferred from timing.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(20);
const GONE_LIMIT: Duration = Duration::from_secs(5);

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn pid_alive(pid: i32) -> bool {
    (unsafe { libc::kill(pid, 0) }) == 0
}

fn read_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
}

fn wait_for_pid(path: &Path) -> i32 {
    let mut pid = None;
    wait_for(&format!("pid file {}", path.display()), || {
        pid = read_pid(path);
        pid.is_some()
    });
    pid.expect("pid")
}

fn wait_gone(pids: &[i32]) {
    let start = Instant::now();
    loop {
        let alive: Vec<i32> = pids.iter().copied().filter(|pid| pid_alive(*pid)).collect();
        if alive.is_empty() {
            return;
        }
        assert!(
            start.elapsed() < GONE_LIMIT,
            "processes still alive (or zombie): {alive:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Default)]
struct PidsGuard {
    files: Vec<PathBuf>,
    gone: Vec<i32>,
}

impl PidsGuard {
    fn new(files: &[&Path]) -> Self {
        Self {
            files: files.iter().map(|p| p.to_path_buf()).collect(),
            gone: Vec::new(),
        }
    }

    fn disarm(&mut self, pids: &[i32]) {
        self.gone.extend_from_slice(pids);
    }
}

impl Drop for PidsGuard {
    fn drop(&mut self) {
        let mut pids = Vec::new();
        for file in &self.files {
            if let Some(pid) = read_pid(file) {
                pids.push(pid);
            }
        }
        pids.sort_unstable();
        pids.dedup();
        pids.retain(|pid| !self.gone.contains(pid));
        for pid in pids {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::kill(-pid, libc::SIGKILL);
            }
        }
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

/// A `git` wrapper that logs `alive` or `dead` for the pid in `pid_file` when
/// `git worktree remove` runs, then forwards to the real git.
fn write_git_wrapper(bin_dir: &Path, log: &Path, pid_file: &Path) -> PathBuf {
    let real = real_git();
    std::fs::create_dir_all(bin_dir).expect("create wrapper dir");
    let script = bin_dir.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"remove\" ]; then\n  pid=$(cat {pid} 2>/dev/null)\n  if [ -n \"$pid\" ] && kill -0 \"$pid\" 2>/dev/null; then\n    echo alive >> {log}\n  else\n    echo dead >> {log}\n  fi\nfi\nexec {git} \"$@\"\n",
            pid = shell_quote(pid_file),
            log = shell_quote(log),
            git = shell_quote(Path::new(&real)),
        ),
    )
    .expect("write git wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod git wrapper");
    bin_dir.to_path_buf()
}

/// A shell script that records its pid and `started`, then blocks until
/// `release` exists.
fn write_block_script(
    dir: &Path,
    name: &str,
    pid: &Path,
    started: &Path,
    release: &Path,
) -> String {
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s' $$ > {}\nprintf started > {}\nwhile [ ! -e {} ]; do sleep 0.02; done\n",
            shell_quote(pid),
            shell_quote(started),
            shell_quote(release),
        ),
    )
    .expect("write block script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod block script");
    script.display().to_string()
}

/// A shell script whose leader starts a detached child in its process group,
/// records the child's pid and exits at once.
fn write_detached_descendant_script(dir: &Path, name: &str, pid: &Path) -> String {
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nsleep 600 >/dev/null 2>&1 &\nprintf '%s' $! > {}\nexit 0\n",
            shell_quote(pid),
        ),
    )
    .expect("write detached descendant script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod detached descendant script");
    script.display().to_string()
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

fn init_git_repo(dir: &Path) {
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "forge-test@example.invalid"]);
    run_git(dir, &["config", "user.name", "forge test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "seed"]);
}

fn write_project(dir: &Path, program: &str, config_extra: &str) {
    std::fs::create_dir_all(dir.join("sub")).expect("create sub dir");
    std::fs::write(dir.join("sub/keep.txt"), "keep").expect("write sub file");
    std::fs::write(
        dir.join("forge.project.toml"),
        "[project]\nname = \"worktree-lease-fixture\"\nversion = \"0.1.0\"\n\n\
         [build]\nentry = \"main.forge\"\n",
    )
    .expect("write manifest");
    std::fs::write(dir.join("main.forge"), program).expect("write program");
    std::fs::write(
        dir.join("forge.config.toml"),
        format!(
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n{config_extra}"
        ),
    )
    .expect("write config");
}

fn worktree_dir(root: &Path, branch: &str) -> PathBuf {
    let slug = branch.replace(['/', '\\'], "-");
    root.join(".forge-data/worktrees").join(slug)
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

fn worktree_lock_path(worktree: &Path) -> PathBuf {
    let output = Command::new("git")
        .current_dir(worktree)
        .args(["rev-parse", "--git-path", "locked"])
        .output()
        .expect("git rev-parse locked");
    assert!(
        output.status.success(),
        "git rev-parse locked failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let named = String::from_utf8_lossy(&output.stdout);
    let path = PathBuf::from(named.trim());
    if path.is_absolute() {
        path
    } else {
        worktree.join(path)
    }
}

fn holder_program(branch: &str, script: &str) -> String {
    format!(
        r#"agent holder
  on start
    r = command ["sh", "{script}"] timeout 120s
    say "holder-done"

fn main
  spawn holder as "h"
      isolate worktree "{branch}"
"#
    )
}

struct Forge {
    child: Option<Child>,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
}

impl Forge {
    fn spawn(dir: &Path, extra_path: Option<&Path>) -> Self {
        Self::spawn_named(dir, extra_path, "forge.stdout", "forge.stderr")
    }

    fn spawn_named(
        dir: &Path,
        extra_path: Option<&Path>,
        stdout_name: &str,
        stderr_name: &str,
    ) -> Self {
        let stdout_path = dir.join(stdout_name);
        let stderr_path = dir.join(stderr_name);
        let stdout = std::fs::File::create(&stdout_path).expect("create stdout file");
        let stderr = std::fs::File::create(&stderr_path).expect("create stderr file");
        let config = dir.join("forge.config.toml");
        let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
        command
            .args(["run", "--json", "--manifest", "forge.project.toml"])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .env("HOME", dir)
            .env("FORGE_CONFIG", &config)
            .env_remove("FORGE_APP_CONFIG")
            .env_remove("FORGE_MOCK")
            .env_remove("FORGE_BUDGET")
            .env_remove("FORGE_PROVIDER")
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_TRACE")
            .env_remove("FORGE_STORAGE_ROOT");
        if let Some(extra) = extra_path {
            let base = std::env::var_os("PATH").unwrap_or_default();
            let mut path = std::ffi::OsString::from(extra);
            path.push(":");
            path.push(base);
            command.env("PATH", path);
        }
        let child = command.spawn().expect("spawn forge");
        Self {
            child: Some(child),
            stdout_path,
            stderr_path,
        }
    }

    fn stdout(&self) -> String {
        std::fs::read_to_string(&self.stdout_path).unwrap_or_default()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn signal(&self, sig: i32) {
        let pid = self.child.as_ref().expect("child running").id() as i32;
        let rc = unsafe { libc::kill(pid, sig) };
        assert_eq!(rc, 0, "kill({pid}, {sig}) failed");
    }

    fn finish(mut self) -> (ExitStatus, String, String) {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            let child = self.child.as_mut().expect("child running");
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.child = None;
                break status;
            }
            if Instant::now() >= deadline {
                let stdout = self.stdout();
                let stderr = self.stderr();
                let mut child = self.child.take().expect("child running");
                let _ = child.kill();
                let _ = child.wait();
                panic!("forge did not exit within {LIMIT:?}\nstdout: {stdout}\nstderr: {stderr}");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let stdout = self.stdout();
        let stderr = self.stderr();
        (status, stdout, stderr)
    }
}

impl Drop for Forge {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn assert_forge_refused(mut forge: Forge, unwanted_marker: &Path, context: &str) {
    let deadline = Instant::now() + LIMIT;
    loop {
        if unwanted_marker.exists() {
            if let Some(mut child) = forge.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            panic!("{context}: the second FORGE process started a worktree");
        }
        if let Some(status) = forge
            .child
            .as_mut()
            .expect("child running")
            .try_wait()
            .expect("try_wait")
        {
            forge.child = None;
            let stdout = forge.stdout();
            let stderr = forge.stderr();
            assert!(
                !status.success(),
                "{context}: the second FORGE process must be refused\nstdout: {stdout}\nstderr: {stderr}"
            );
            let output = format!("{stdout}{stderr}");
            assert!(
                output.contains("already exists"),
                "{context}: refusal must be a collision error\nstdout: {stdout}\nstderr: {stderr}"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}: the second FORGE process neither started nor was refused"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn output_lines(stdout: &str) -> Vec<String> {
    let doc: serde_json::Value = serde_json::from_str(stdout)
        .unwrap_or_else(|e| panic!("not one JSON envelope: {e}: {stdout}"));
    doc["data"]["output"]
        .as_array()
        .expect("output array")
        .iter()
        .filter_map(|line| line.as_str().map(str::to_string))
        .collect()
}

fn assert_removal_saw_dead_process(log: &Path, context: &str, stderr: &str) {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    assert!(
        text.contains("dead"),
        "{context}: git worktree remove did not run after the process died (log {text:?}); stderr: {stderr}"
    );
    assert!(
        !text.contains("alive"),
        "{context}: worktree was removed while the process was still alive (log {text:?}); stderr: {stderr}"
    );
}

fn assert_interrupted(status: ExitStatus, stdout: &str, stderr: &str, context: &str) {
    assert_eq!(
        status.code(),
        Some(130),
        "{context}: expected SIGINT exit code 130\nstdout: {stdout}\nstderr: {stderr}"
    );
    let doc: serde_json::Value = serde_json::from_str(stdout)
        .unwrap_or_else(|e| panic!("{context}: not JSON ({e}): {stdout}"));
    assert_eq!(doc["error"]["type"], "interrupted", "{context}: {doc}");
}

// ── stopped processes (one test per construct) ──────────────────────────────

fn stopped_construct_removes_worktree_after_exit(
    context: &str,
    branch: &str,
    program: &dyn Fn(&str) -> String,
    setup: &dyn Fn(&Path, &str),
    config_extra: &dyn Fn(&Path) -> String,
) {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let pid_file = dir.path().join("pid");
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let script = write_block_script(dir.path(), "block.sh", &pid_file, &started, &release);
    let source = program(&script);
    setup(dir.path(), &script);
    write_project(dir.path(), &source, &config_extra(dir.path()));
    init_git_repo(dir.path());
    let worktree = worktree_dir(&root, branch);
    let log = dir.path().join("git-remove.log");
    let wrapper = write_git_wrapper(dir.path(), &log, &pid_file);
    let mut guard = PidsGuard::new(&[&pid_file]);
    let forge = Forge::spawn(dir.path(), Some(&wrapper));
    wait_for(&format!("{context} to start"), || started.exists());
    let pid = wait_for_pid(&pid_file);
    forge.signal(libc::SIGINT);
    let (status, stdout, stderr) = forge.finish();
    assert_interrupted(status, &stdout, &stderr, context);
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
    wait_for(&format!("{context} worktree removal"), || {
        !worktree.exists()
    });
    assert_removal_saw_dead_process(&log, context, &stderr);
}

#[test]
fn stop_removes_foreground_command_worktree_after_process_exits() {
    let branch = "904-foreground";
    let program = |script: &str| {
        format!(
            r#"agent child
  on start
    r = command ["sh", "{script}"] timeout 120s
    say r

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
        )
    };
    stopped_construct_removes_worktree_after_exit(
        "foreground command",
        branch,
        &program,
        &|_, _| {},
        &|_| String::new(),
    );
}

#[test]
fn stop_removes_flow_stage_worktree_after_process_exits() {
    let branch = "904-flow";
    let program = |script: &str| {
        format!(
            r#"flow holding
  gives Text

  stage holder
    command ["sh", "{script}"] timeout 120s
    give "held"

  stage quick
    give "quick"

agent child
  on start
    r = holding()
    say r

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
        )
    };
    stopped_construct_removes_worktree_after_exit(
        "flow stage",
        branch,
        &program,
        &|_, _| {},
        &|_| String::new(),
    );
}

#[test]
fn stop_removes_pool_worker_worktree_after_process_exits() {
    let branch = "904-pool";
    let program = |script: &str| {
        format!(
            r#"task blocker
  needs input: Text
  gives Text
  do
    r = command ["sh", "{script}"] timeout 120s
    give "blocked"

pool workers
  workers: blocker * 1
  strategy: all

agent child
  on start
    r = workers.send("ask", "x")
    say r

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
        )
    };
    stopped_construct_removes_worktree_after_exit(
        "pool worker",
        branch,
        &program,
        &|_, _| {},
        &|_| String::new(),
    );
}

#[test]
fn stop_removes_skill_worktree_after_process_exits() {
    let branch = "904-skill";
    let program = |_script: &str| {
        format!(
            r#"use
  skill.demo.run

agent child
  on start
    r = skill.demo.run("x")
    say "skill:{{r}}"

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
        )
    };
    stopped_construct_removes_worktree_after_exit(
        "skill",
        branch,
        &program,
        &|dir, script| {
            let skill_dir = dir.join("skills/demo");
            std::fs::create_dir_all(&skill_dir).expect("create skill dir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!(
                    "---\nname: demo\ndescription: worktree lease test\ntimeout: 120\ncapabilities:\n  - name: run\n    inputs: [Text]\n    output: Text\n    params: [text]\n    executor:\n      kind: command\n      argv: [sh, {}]\n---\nbody\n",
                    serde_json::to_string(script).expect("quote script path")
                ),
            )
            .expect("write skill");
        },
        &|dir| {
            let skills = dir.join("skills");
            format!(
                "\n[skills]\nskill_dirs = [{}]\n",
                serde_json::to_string(&skills.display().to_string()).expect("quote skills dir")
            )
        },
    );
}

#[test]
fn stop_removes_background_command_worktree_after_process_exits() {
    let branch = "904-background";
    let program = |script: &str| {
        format!(
            r#"agent child
  on start
    h = command ["sh", "{script}"] background true timeout 120s
    hold = command ["sh", "-c", "while [ ! -e release-forever ]; do sleep 0.05; done"] timeout 120s
    say h

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
        )
    };
    // `release-forever` is relative to the worktree and never created: the
    // foreground hold keeps the child alive until the signal stops the run.
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let pid_file = dir.path().join("pid");
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let script = write_block_script(dir.path(), "block.sh", &pid_file, &started, &release);
    let source = program(&script);
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let worktree = worktree_dir(&root, branch);
    let log = dir.path().join("git-remove.log");
    let wrapper = write_git_wrapper(dir.path(), &log, &pid_file);
    let mut guard = PidsGuard::new(&[&pid_file]);
    let forge = Forge::spawn(dir.path(), Some(&wrapper));
    wait_for("background command to start", || started.exists());
    let pid = wait_for_pid(&pid_file);
    forge.signal(libc::SIGINT);
    let (status, stdout, stderr) = forge.finish();
    assert_interrupted(status, &stdout, &stderr, "background command");
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
    wait_for("background command worktree removal", || !worktree.exists());
    assert_removal_saw_dead_process(&log, "background command", &stderr);
}

// ── retire ──────────────────────────────────────────────────────────────────

#[test]
fn surviving_descendant_keeps_the_worktree_until_the_stop_limit() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-descendant";
    let worktree = worktree_dir(&root, branch);
    let pid_file = dir.path().join("descendant.pid");
    let script = write_detached_descendant_script(dir.path(), "detached.sh", &pid_file);
    let source = format!(
        r#"agent worker
  on start
    r = command ["sh", "{script}"] timeout 30s
    say "leader done"

fn main
  spawn worker as "w"
      isolate worktree "{branch}"
"#,
        script = script
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let log = dir.path().join("git-remove.log");
    let wrapper = write_git_wrapper(dir.path(), &log, &pid_file);
    let mut guard = PidsGuard::new(&[&pid_file]);
    let forge = Forge::spawn(dir.path(), Some(&wrapper));
    let pid = wait_for_pid(&pid_file);
    let started = Instant::now();
    let (status, stdout, stderr) = forge.finish();
    let elapsed = started.elapsed();
    assert!(
        status.success(),
        "the run must finish\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        elapsed >= Duration::from_millis(2500),
        "the removal must wait for the stop limit before leaving the worktree ({elapsed:?})"
    );
    let expected_warning = format!(
        "warning: worktree '{}' left behind: a process is still running in it",
        worktree.display()
    );
    assert!(
        stderr.contains(&expected_warning),
        "the surviving descendant must leave the worktree behind: {stderr}"
    );
    assert!(
        pid_alive(pid),
        "the descendant must not be killed when its leader exits"
    );
    assert!(
        worktree.exists(),
        "the worktree must stay while the descendant runs"
    );
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !log_text.contains("alive"),
        "the worktree must not be removed under a running descendant (log {log_text:?})"
    );
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
}

#[test]
fn worktree_left_behind_is_removed_when_the_last_process_ends() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-retry";
    let worktree = worktree_dir(&root, branch);
    let holder_pid = dir.path().join("holder.pid");
    let holder_started = dir.path().join("holder.started");
    let holder_release = dir.path().join("holder.release");
    let script = write_block_script(
        dir.path(),
        "holder.sh",
        &holder_pid,
        &holder_started,
        &holder_release,
    );
    let finish = dir.path().join("finish");
    let source = format!(
        r#"event Never
  n: Number

agent owner
  subscribe Never
  on start
    say "owner-up"

agent holder
  on start
    r = command ["sh", "{script}"] in "{worktree}" timeout 120s
    say "holder-done"

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -s {holder_started} ]; do sleep 0.02; done"] timeout 30s
    retire "o"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"
    spawn holder as "h"
    spawn killer as "k"

fn main
  spawn root as "r"
  gate = command ["sh", "-c", "while [ ! -e {finish} ]; do sleep 0.05; done"] timeout 120s
  x = 1 / 0
  say x
"#,
        holder_started = holder_started.display(),
        worktree = worktree.display(),
        script = script,
        finish = finish.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let mut guard = PidsGuard::new(&[&holder_pid]);
    let forge = Forge::spawn(dir.path(), None);
    wait_for("holder process", || holder_started.exists());
    let pid = wait_for_pid(&holder_pid);
    let expected_warning = format!(
        "warning: worktree '{}' left behind: a process is still running in it",
        worktree.display()
    );
    wait_for("left-behind warning", || {
        forge.stderr().contains(&expected_warning)
    });
    assert!(
        worktree.exists(),
        "the worktree must stay while the holder process runs"
    );
    assert!(
        pid_alive(pid),
        "the holder process must still run when the worktree is left behind"
    );

    // The run is still going. Ending the holder process drops the last
    // reservation, which retries the removal once more.
    std::fs::write(&holder_release, "go").expect("release holder");
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
    wait_for("worktree removal after the holder process ended", || {
        !worktree.exists()
    });

    std::fs::write(&finish, "go").expect("finish main");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        !status.success(),
        "the division by zero must fail the run: {stdout} {stderr}"
    );
    assert!(
        !stderr.contains("still outstanding"),
        "a worktree removed by a later retry must not count as outstanding: {stderr}"
    );
    assert!(
        !worktree.exists(),
        "the retried removal must have removed the worktree"
    );
}

#[test]
fn retire_ends_the_agent_before_its_worktree_is_removed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-retire";
    let pid_file = dir.path().join("pid");
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let script = write_block_script(dir.path(), "block.sh", &pid_file, &started, &release);
    let source = format!(
        r#"event Never
  n: Number

agent owner
  subscribe Never
  on start
    r = command ["sh", "{script}"] timeout 120s
    say "owner-done"

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -s {started} ]; do sleep 0.02; done"] timeout 30s
    retire "o"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"
    spawn killer as "k"

fn main
  spawn root as "r"
"#,
        started = started.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let worktree = worktree_dir(&root, branch);
    let log = dir.path().join("git-remove.log");
    let wrapper = write_git_wrapper(dir.path(), &log, &pid_file);
    let mut guard = PidsGuard::new(&[&pid_file]);
    let forge = Forge::spawn(dir.path(), Some(&wrapper));
    wait_for("owner command to start", || started.exists());
    let pid = wait_for_pid(&pid_file);
    // `retire "o"` ends the target agent before it returns; its command must
    // die and be reaped before the worktree goes, and the run then ends.
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
    let (status, stdout, stderr) = forge.finish();
    assert!(
        status.success(),
        "retire run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    wait_for("retired agent worktree removal", || !worktree.exists());
    wait_for("worktree removal log", || {
        std::fs::read_to_string(&log).is_ok_and(|text| text.contains("dead"))
    });
    assert_removal_saw_dead_process(&log, "retire", &stderr);
}

// ── limit and unrelated processes ───────────────────────────────────────────

#[test]
fn process_outliving_the_stop_limit_leaves_the_worktree_with_a_warning() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-limit";
    let worktree = worktree_dir(&root, branch);
    let holder_pid = dir.path().join("holder.pid");
    // The holder leader exits and leaves a detached descendant running in the
    // worktree; the program stop cannot kill it, so the worktree stays left
    // behind and is reported outstanding.
    let holder_script = write_detached_descendant_script(dir.path(), "holder.sh", &holder_pid);
    let fail_main = dir.path().join("fail-main");
    let source = format!(
        r#"event Never
  n: Number

agent owner
  subscribe Never
  on start
    say "owner-up"

agent holder
  on start
    r = command ["sh", "{holder_script}"] in "{worktree}" timeout 120s
    say "holder-done"

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -s {holder_pid} ]; do sleep 0.02; done"] timeout 30s
    retire "o"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"
    spawn holder as "h"
    spawn killer as "k"

fn main
  spawn root as "r"
  gate = command ["sh", "-c", "while [ ! -e {fail_main} ]; do sleep 0.05; done"] timeout 120s
  x = 1 / 0
  say x
"#,
        worktree = worktree.display(),
        holder_pid = holder_pid.display(),
        fail_main = fail_main.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let mut guard = PidsGuard::new(&[&holder_pid]);
    let forge = Forge::spawn(dir.path(), None);
    let pid = wait_for_pid(&holder_pid);
    let expected_warning = format!(
        "warning: worktree '{}' left behind: a process is still running in it",
        worktree.display()
    );
    wait_for("left-behind warning", || {
        forge.stderr().contains(&expected_warning)
    });
    assert!(
        worktree.exists(),
        "the worktree must stay while the holder process runs"
    );
    assert!(pid_alive(pid), "the holder process must still be running");
    // Trigger a terminal error in `fn main` while the holder still holds the
    // worktree: the stop must report the left-behind worktree as outstanding.
    std::fs::write(&fail_main, "go").expect("trigger stop");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        !status.success(),
        "the division by zero must fail the run: {stdout} {stderr}"
    );
    assert!(
        stderr.contains("warning: run stopped with 1 task(s) or instance(s) still outstanding"),
        "the stop must report the left-behind worktree as outstanding: {stderr}"
    );
    assert!(
        worktree.exists(),
        "nothing may remove a worktree left behind after the stop limit"
    );
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
}

#[test]
fn failed_removal_warns_keeps_the_worktree_and_counts_it_outstanding() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-remove-fail";
    let worktree = worktree_dir(&root, branch);
    let fail_main = dir.path().join("fail-main");
    let source = format!(
        r#"agent owner
  on start
    r = command ["sh", "-c", "mkdir -p locked/sub && printf x > locked/sub/file && chmod 555 locked"] timeout 30s
    say "owner-done"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"

fn main
  spawn root as "r"
  gate = command ["sh", "-c", "while [ ! -e {fail_main} ]; do sleep 0.05; done"] timeout 120s
  x = 1 / 0
  say x
"#,
        fail_main = fail_main.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let forge = Forge::spawn(dir.path(), None);
    let expected = format!("warning: worktree '{}' left behind: ", worktree.display());
    wait_for("failed-removal warning", || {
        forge.stderr().contains(&expected)
    });
    assert!(
        worktree.exists(),
        "a failed removal must leave the worktree in place"
    );
    assert!(
        worktree.join("locked").exists(),
        "the directory that blocked removal must still be there"
    );
    // Trigger a stop while the failed worktree is still outstanding.
    std::fs::write(&fail_main, "go").expect("trigger stop");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        !status.success(),
        "the division by zero must fail the run: {stdout} {stderr}"
    );
    assert_eq!(
        stderr.matches(&expected).count(),
        1,
        "the failed removal must warn once with the path: {stderr}"
    );
    assert!(
        stderr.contains("warning: run stopped with 1 task(s) or instance(s) still outstanding"),
        "the failed worktree must count as outstanding at the stop: {stderr}"
    );
    assert!(
        worktree.exists(),
        "a failed removal must never count as done"
    );
    // Restore write permission so the temporary directory can be cleaned up.
    std::fs::set_permissions(
        worktree.join("locked"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("restore worktree permissions");
}

#[test]
fn locked_worktree_stays_after_its_agent_ends_with_its_content_and_a_warning() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "913-locked";
    let worktree = worktree_dir(&root, branch);
    let started = dir.path().join("locked.started");
    let release = dir.path().join("locked.release");
    let script = dir.path().join("lock.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf kept > locked-content.txt\ngit -C {root} worktree lock {worktree} || exit 1\nprintf started > {started}\nwhile [ ! -e {release} ]; do sleep 0.02; done\n",
            root = shell_quote(&root),
            worktree = shell_quote(&worktree),
            started = shell_quote(&started),
            release = shell_quote(&release),
        ),
    )
    .expect("write lock script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod lock script");
    let source = format!(
        r#"agent child
  on start
    r = command ["sh", "{script}"] timeout 120s
    say "child-done"

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#,
        script = script.display(),
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let forge = Forge::spawn(dir.path(), None);
    wait_for("agent command to lock the worktree", || started.exists());
    let lock = worktree_lock_path(&worktree);
    assert!(
        lock.is_file(),
        "the worktree must be locked while its agent runs"
    );
    std::fs::write(&release, "go").expect("release the agent command");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        status.success(),
        "the run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        worktree.exists(),
        "a locked worktree must stay after its agent ends\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("locked-content.txt")).expect("read kept content"),
        "kept",
        "the locked worktree must keep its content"
    );
    assert!(
        lock.is_file(),
        "the worktree must stay locked after its agent ends: {stderr}"
    );
    let expected_warning = format!("warning: worktree '{}' left behind: ", worktree.display());
    assert!(
        stderr.contains(&expected_warning),
        "the warning must name the locked worktree: {stderr}"
    );
    assert!(
        stderr.contains("' is locked"),
        "the warning must say the worktree is locked: {stderr}"
    );
}

#[test]
fn unrelated_agent_process_is_not_waited_for() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-unrelated";
    let worktree = worktree_dir(&root, branch);
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("create elsewhere dir");
    let holder_pid = dir.path().join("holder.pid");
    let holder_started = dir.path().join("holder.started");
    let holder_release = dir.path().join("holder.release");
    let holder_script = write_block_script(
        dir.path(),
        "holder.sh",
        &holder_pid,
        &holder_started,
        &holder_release,
    );
    let finish = dir.path().join("finish");
    let source = format!(
        r#"event Never
  n: Number

agent owner
  subscribe Never
  on start
    say "owner-up"

agent holder
  on start
    r = command ["sh", "{holder_script}"] in "{elsewhere}" timeout 120s
    say "holder-done"

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -s {holder_started} ]; do sleep 0.02; done"] timeout 30s
    retire "o"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"
    spawn holder as "h"
    spawn killer as "k"

fn main
  spawn root as "r"
  gate = command ["sh", "-c", "while [ ! -e {finish} ]; do sleep 0.05; done"] timeout 120s
  say "main-done"
"#,
        elsewhere = elsewhere.display(),
        holder_started = holder_started.display(),
        finish = finish.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let log = dir.path().join("git-remove.log");
    let wrapper = write_git_wrapper(dir.path(), &log, &holder_pid);
    let mut guard = PidsGuard::new(&[&holder_pid]);
    let forge = Forge::spawn(dir.path(), Some(&wrapper));
    wait_for("holder process", || holder_started.exists());
    let pid = wait_for_pid(&holder_pid);
    // The owner is retired while the holder blocks in another directory: the
    // worktree must go without waiting for that process.
    wait_for("worktree removal while holder runs", || !worktree.exists());
    assert!(
        pid_alive(pid),
        "the unrelated holder must not be waited for or stopped"
    );
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        log_text.contains("alive"),
        "the removal must not wait for an unrelated process (log {log_text:?})"
    );
    std::fs::write(&holder_release, "go").expect("release holder");
    std::fs::write(&finish, "go").expect("finish main");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        status.success(),
        "run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    wait_gone(&[pid]);
    guard.disarm(&[pid]);
    assert!(!worktree.exists());
}

// ── inheritance (#902 comment) ──────────────────────────────────────────────

#[test]
fn owner_ending_leaves_the_worktree_to_the_inheriting_child() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-inherit-child";
    let worktree = worktree_dir(&root, branch);
    let child_started = dir.path().join("child-started");
    let child_go = dir.path().join("child-go");
    let owner_ended = dir.path().join("owner-ended");
    let source = format!(
        r#"#! boundary: server

use
  file.read
  file.write

agent child
  on start
    s = command ["sh", "-c", "printf started > {child_started}"] timeout 10s
    g = command ["sh", "-c", "while [ ! -e {child_go} ]; do sleep 0.02; done"] timeout 120s
    w = file.write("child-later.txt", "written")
    r = file.read("child-later.txt")
    p = command ["sh", "-c", "printf %s $(pwd -P)"] timeout 10s
    say "child:{{w}}:{{r}}:{{p.stdout}}"

agent owner
  on start
    spawn child as "c"
    say "owner-done"

fn main
  spawn owner as "o"
      isolate worktree "{branch}"
  after = command ["sh", "-c", "printf after > {owner_ended}"] timeout 10s
  say "main-after-owner"
"#,
        child_started = child_started.display(),
        child_go = child_go.display(),
        owner_ended = owner_ended.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let forge = Forge::spawn(dir.path(), None);
    wait_for("owner to end", || owner_ended.exists());
    wait_for("child to start", || child_started.exists());
    assert!(
        worktree.exists(),
        "the owner ending must leave the worktree to the inheriting child"
    );
    assert!(
        worktree.join(".git").is_file(),
        "the worktree must still be the git worktree while the child holds it"
    );
    std::fs::write(&child_go, "go").expect("release child");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        status.success(),
        "run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    let lines = output_lines(&stdout);
    let expected = format!("child:ok:written:{}", worktree.display());
    assert!(
        lines.iter().any(|line| line == &expected),
        "the child's later file operations must succeed in the worktree ({expected:?}): {lines:?}"
    );
    assert!(
        !root.join("child-later.txt").exists(),
        "the child's file must not land in the main checkout"
    );
    assert!(
        !worktree.exists(),
        "the worktree must be gone after the last holder (the child) ended"
    );
}

#[test]
fn owner_ending_leaves_the_worktree_to_the_inheriting_session() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-inherit-session";
    let worktree = worktree_dir(&root, branch);
    let session_pid = dir.path().join("session.pid");
    let session_started = dir.path().join("session.started");
    let session_gate = dir.path().join("session.gate");
    let session_result = dir.path().join("session.result");
    let owner_pid = dir.path().join("owner.pid");
    let owner_started = dir.path().join("owner.started");
    let owner_release = dir.path().join("owner.release");
    let owner_script = write_block_script(
        dir.path(),
        "owner-bg.sh",
        &owner_pid,
        &owner_started,
        &owner_release,
    );
    let finish = dir.path().join("finish");
    let adapter_script = dir.path().join("session.sh");
    std::fs::write(
        &adapter_script,
        format!(
            "#!/bin/sh\nprintf '%s' $$ > {pid}\nprintf started > {started}\nwhile [ ! -e {gate} ]; do sleep 0.02; done\nprintf written > session-later.txt\n{{ printf '%s' \"$(pwd -P)\"; printf ' '; cat session-later.txt; }} > {result}\nprintf '{{\"result\":\"session-ok\"}}'\n",
            pid = shell_quote(&session_pid),
            started = shell_quote(&session_started),
            gate = shell_quote(&session_gate),
            result = shell_quote(&session_result),
        ),
    )
    .expect("write adapter script");
    std::fs::set_permissions(&adapter_script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod adapter script");
    let adapter_dir = dir.path().join("adapters/fixture");
    std::fs::create_dir_all(&adapter_dir).expect("create adapter dir");
    std::fs::write(
        adapter_dir.join("ADAPTER.toml"),
        format!(
            "[adapter]\nname = \"fixture\"\ncommand = \"sh\"\nargs = ['-c', 'sh {script}']\noutput_format = \"json\"\nprompt_delivery = \"stdin\"\n\n[adapter.result_mapping]\nplan = \"result\"\n",
            script = adapter_script.display(),
        ),
    )
    .expect("write adapter");
    let source = format!(
        r#"agent owner
  on start
    h = command ["sh", "{owner_script}"] background true timeout 120s
    r = session "s" agent "fixture" prompt "p" timeout 120s
    say "session:{{r}}"

agent killer
  on start
    w = command ["sh", "-c", "while [ ! -s {session_started} ]; do sleep 0.02; done"] timeout 30s
    retire "o"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"
    spawn killer as "k"

fn main
  spawn root as "r"
  gate = command ["sh", "-c", "while [ ! -e {finish} ]; do sleep 0.05; done"] timeout 120s
  say "main-done"
"#,
        session_started = session_started.display(),
        finish = finish.display()
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let mut guard = PidsGuard::new(&[&session_pid, &owner_pid]);
    let forge = Forge::spawn(dir.path(), None);
    wait_for("session to start", || session_started.exists());
    let session_process = wait_for_pid(&session_pid);
    wait_for("owner background command to start", || {
        owner_started.exists()
    });
    let owner_process = wait_for_pid(&owner_pid);
    // `retire "o"` ends the owner; its background command dies with it, which
    // proves the owner ended while the session is still blocked.
    wait_gone(&[owner_process]);
    guard.disarm(&[owner_process]);
    assert!(
        pid_alive(session_process),
        "the session must keep running after the owner ends"
    );
    assert!(
        worktree.exists(),
        "the owner ending must leave the worktree to the inheriting session"
    );
    std::fs::write(&session_gate, "go").expect("release session");
    wait_for("session result", || {
        std::fs::read_to_string(&session_result)
            .map(|text| text.contains("written"))
            .unwrap_or(false)
    });
    let result = std::fs::read_to_string(&session_result).expect("read session result");
    assert_eq!(
        result,
        format!("{} written", worktree.display()),
        "the session must run in the inheriting worktree"
    );
    wait_for("session worktree removal", || !worktree.exists());
    assert!(
        !root.join("session-later.txt").exists(),
        "the session's file must not land in the main checkout"
    );
    std::fs::write(&finish, "go").expect("finish main");
    let (status, stdout, stderr) = forge.finish();
    assert!(
        status.success(),
        "run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    wait_gone(&[session_process]);
    guard.disarm(&[session_process]);
    assert!(
        !worktree.exists(),
        "the worktree must be gone after the last holder (the session) ended"
    );
}

#[test]
fn run_stopped_with_owner_and_inheriting_child_alive_removes_the_worktree() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-run-stop";
    let worktree = worktree_dir(&root, branch);
    let owner_pid = dir.path().join("owner.pid");
    let owner_started = dir.path().join("owner.started");
    let owner_release = dir.path().join("owner.release");
    let owner_script = write_block_script(
        dir.path(),
        "owner.sh",
        &owner_pid,
        &owner_started,
        &owner_release,
    );
    let child_pid = dir.path().join("child.pid");
    let child_started = dir.path().join("child.started");
    let child_release = dir.path().join("child.release");
    let child_script = write_block_script(
        dir.path(),
        "child.sh",
        &child_pid,
        &child_started,
        &child_release,
    );
    let source = format!(
        r#"event Never
  n: Number

agent child
  on start
    r = command ["sh", "{child_script}"] timeout 120s
    say "child-done"

agent owner
  subscribe Never
  on start
    spawn child as "c"
    r = command ["sh", "{owner_script}"] timeout 120s
    say "owner-done"

agent root
  on start
    spawn owner as "o"
      isolate worktree "{branch}"

fn main
  spawn root as "r"
"#
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let log = dir.path().join("git-remove.log");
    let wrapper = write_git_wrapper(dir.path(), &log, &child_pid);
    let mut guard = PidsGuard::new(&[&owner_pid, &child_pid]);
    let forge = Forge::spawn(dir.path(), Some(&wrapper));
    wait_for("owner process", || owner_started.exists());
    let owner_process = wait_for_pid(&owner_pid);
    wait_for("child process", || child_started.exists());
    let child_process = wait_for_pid(&child_pid);
    forge.signal(libc::SIGINT);
    let (status, stdout, stderr) = forge.finish();
    assert_interrupted(status, &stdout, &stderr, "run stop with both alive");
    wait_gone(&[owner_process, child_process]);
    guard.disarm(&[owner_process, child_process]);
    wait_for("worktree removal", || !worktree.exists());
    assert_removal_saw_dead_process(&log, "run stop with both alive", &stderr);
}

#[test]
fn live_session_at_program_end_keeps_its_worktree_and_running_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-end-session";
    let worktree = worktree_dir(&root, branch);
    let session_pid = dir.path().join("session.pid");
    let session_started = dir.path().join("session.started");
    let session_gate = dir.path().join("session.gate");
    let adapter_script = write_block_script(
        dir.path(),
        "session.sh",
        &session_pid,
        &session_started,
        &session_gate,
    );
    let adapter_dir = dir.path().join("adapters/fixture");
    std::fs::create_dir_all(&adapter_dir).expect("create adapter dir");
    std::fs::write(
        adapter_dir.join("ADAPTER.toml"),
        format!(
            "[adapter]\nname = \"fixture\"\ncommand = \"sh\"\nargs = ['-c', 'sh {script}']\noutput_format = \"json\"\nprompt_delivery = \"stdin\"\n\n[adapter.result_mapping]\nplan = \"result\"\n",
            script = adapter_script,
        ),
    )
    .expect("write adapter");
    let source = format!(
        r#"agent runner
  on start
    r = session "s" agent "fixture" prompt "p" isolate worktree "{branch}" timeout 120s
    say "session:{{r}}"

fn main
  spawn runner as "r"
  say "main-done"
"#
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());
    let mut guard = PidsGuard::new(&[&session_pid]);
    let forge = Forge::spawn(dir.path(), None);
    wait_for("session to start", || session_started.exists());
    let session_process = wait_for_pid(&session_pid);
    wait_for("session worktree to exist", || worktree.exists());
    forge.signal(libc::SIGINT);
    let (status, stdout, stderr) = forge.finish();
    assert_interrupted(status, &stdout, &stderr, "live session at program end");
    wait_gone(&[session_process]);
    guard.disarm(&[session_process]);
    assert!(
        worktree.exists(),
        "a live session at program end must keep its worktree for the stored running state"
    );

    let session_dir = forge::runtime::session_manager::default_session_dir(&root);
    let mut states = Vec::new();
    for entry in std::fs::read_dir(&session_dir).expect("read session dir") {
        let path = entry.expect("session entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read session state");
        let state = serde_json::from_str::<forge::runtime::session_manager::SessionState>(&text)
            .expect("parse session state");
        states.push(state);
    }
    assert_eq!(
        states.len(),
        1,
        "expected one stored session state: {states:?}"
    );
    assert_eq!(states[0].config.name, "s");
    assert_eq!(
        states[0].status,
        forge::runtime::session_manager::SessionStatus::Running,
        "a session left live at program end stays running in stored state"
    );
}

// ── ownership across FORGE processes ───────────────────────────────────────

#[test]
fn worktree_name_is_owned_across_forge_processes() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-owner";
    let worktree = worktree_dir(&root, branch);
    let a_pid = dir.path().join("a.pid");
    let a_started = dir.path().join("a.started");
    let a_release = dir.path().join("a.release");
    let a_script = write_block_script(dir.path(), "a.sh", &a_pid, &a_started, &a_release);
    let b_pid = dir.path().join("b.pid");
    let b_started = dir.path().join("b.started");
    let b_release = dir.path().join("b.release");
    let b_script = write_block_script(dir.path(), "b.sh", &b_pid, &b_started, &b_release);

    write_project(dir.path(), &holder_program(branch, &a_script), "");
    init_git_repo(dir.path());
    let mut guard = PidsGuard::new(&[&a_pid, &b_pid]);
    let first = Forge::spawn_named(dir.path(), None, "a.stdout", "a.stderr");
    wait_for("first worktree", || worktree.exists());
    wait_for("first holder", || a_started.exists());
    let first_process = wait_for_pid(&a_pid);

    // While the first FORGE process holds the worktree, a second process
    // wanting the same branch is refused.
    let second_program = holder_program(branch, &b_script);
    std::fs::write(dir.path().join("main.forge"), &second_program).expect("write second program");
    let refused = Forge::spawn_named(dir.path(), None, "b1.stdout", "b1.stderr");
    assert_forge_refused(refused, &b_started, "while the first holds the worktree");

    // The same after the first's directory was deleted by hand: the file lock,
    // not the directory, owns the name.
    std::fs::remove_dir_all(&worktree).expect("delete first worktree directory");
    run_git(&root, &["worktree", "prune"]);
    let refused = Forge::spawn_named(dir.path(), None, "b2.stdout", "b2.stderr");
    assert_forge_refused(
        refused,
        &b_started,
        "after the first directory was deleted by hand",
    );
    assert!(
        !worktree.exists(),
        "the refused process must not create a directory"
    );

    // End the first process; the name is free again and the second process
    // creates its own worktree, which the first's end does not touch.
    std::fs::write(&a_release, "go").expect("release first holder");
    let (status, stdout, stderr) = first.finish();
    assert!(
        status.success(),
        "first run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    wait_gone(&[first_process]);
    guard.disarm(&[first_process]);
    wait_for("first directory absent", || !worktree.exists());
    run_git(&root, &["worktree", "prune"]);

    let second = Forge::spawn_named(dir.path(), None, "b3.stdout", "b3.stderr");
    wait_for("second worktree after the first ended", || {
        worktree.exists()
    });
    wait_for("second holder", || b_started.exists());
    let second_process = wait_for_pid(&b_pid);
    let second_file = worktree.join("second.txt");
    std::fs::write(&second_file, "second").expect("write in second worktree");
    assert!(
        second_file.exists(),
        "the first's end must not delete the second's worktree"
    );
    std::fs::write(&b_release, "go").expect("release second holder");
    let (status, stdout, stderr) = second.finish();
    assert!(
        status.success(),
        "second run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    wait_gone(&[second_process]);
    guard.disarm(&[second_process]);
    wait_for("second directory removed", || !worktree.exists());
}

#[test]
fn killed_holder_releases_the_name_after_its_directory_is_removed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-killed-owner";
    let worktree = worktree_dir(&root, branch);
    let a_pid = dir.path().join("a.pid");
    let a_started = dir.path().join("a.started");
    let a_release = dir.path().join("a.release");
    let a_script = write_block_script(dir.path(), "a.sh", &a_pid, &a_started, &a_release);
    let b_pid = dir.path().join("b.pid");
    let b_started = dir.path().join("b.started");
    let b_release = dir.path().join("b.release");
    let b_script = write_block_script(dir.path(), "b.sh", &b_pid, &b_started, &b_release);

    write_project(dir.path(), &holder_program(branch, &a_script), "");
    init_git_repo(dir.path());
    let mut guard = PidsGuard::new(&[&a_pid, &b_pid]);
    let first = Forge::spawn_named(dir.path(), None, "a.stdout", "a.stderr");
    wait_for("holder worktree", || worktree.exists());
    wait_for("holder started", || a_started.exists());
    let first_process = wait_for_pid(&a_pid);

    // Directory gone while the first process still lives: the lock still
    // holds the name.
    std::fs::remove_dir_all(&worktree).expect("delete holder directory");
    run_git(&root, &["worktree", "prune"]);
    std::fs::write(
        dir.path().join("main.forge"),
        holder_program(branch, &b_script),
    )
    .expect("write second program");
    let refused = Forge::spawn_named(dir.path(), None, "b1.stdout", "b1.stderr");
    assert_forge_refused(
        refused,
        &b_started,
        "after the held directory was deleted by hand",
    );

    // `kill -9` releases the lock with the process; nothing is left in the
    // way once the directory (already gone) and stale metadata are cleaned.
    let forge_pid = first.child.as_ref().expect("child running").id() as i32;
    assert_eq!(unsafe { libc::kill(forge_pid, libc::SIGKILL) }, 0);
    let (status, _, _) = first.finish();
    assert!(!status.success(), "killed first process must not succeed");
    run_git(&root, &["worktree", "prune"]);

    let second = Forge::spawn_named(dir.path(), None, "b2.stdout", "b2.stderr");
    wait_for("worktree created after kill -9", || worktree.exists());
    wait_for("holder started after kill -9", || b_started.exists());
    let second_process = wait_for_pid(&b_pid);
    std::fs::write(&a_release, "go").expect("release old holder");
    wait_gone(&[first_process]);
    guard.disarm(&[first_process]);
    std::fs::write(&b_release, "go").expect("release second holder");
    let (status, stdout, stderr) = second.finish();
    assert!(
        status.success(),
        "second run must succeed after kill -9 freed the name\nstdout: {stdout}\nstderr: {stderr}"
    );
    wait_gone(&[second_process]);
    guard.disarm(&[second_process]);
    wait_for("second directory removed", || !worktree.exists());
}

// ── git's answer counts ─────────────────────────────────────────────────────

#[test]
fn removal_keeps_a_directory_recreated_after_git_succeeded() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-git-success";
    let worktree = worktree_dir(&root, branch);
    let source = format!(
        r#"agent child
  on start
    say "ok"

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());

    let env_bin = dir.path().join("bin");
    std::fs::create_dir_all(&env_bin).expect("create wrapper dir");
    let real = real_git();
    let script = env_bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"remove\" ]; then\n\
               {git} \"$@\"\n\
               status=$?\n\
               if [ $status -eq 0 ]; then\n\
                 mkdir -p {worktree} && printf keep > {keep}\n\
               fi\n\
               exit $status\n\
             fi\n\
             exec {git} \"$@\"\n",
            git = shell_quote(Path::new(&real)),
            worktree = shell_quote(&worktree),
            keep = shell_quote(&worktree.join("keep.txt")),
        ),
    )
    .expect("write git wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod git wrapper");

    let forge = Forge::spawn(dir.path(), Some(&env_bin));
    let (status, stdout, stderr) = forge.finish();
    assert!(
        status.success(),
        "run must succeed\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        std::fs::read_to_string(worktree.join("keep.txt")).is_ok_and(|text| text == "keep"),
        "a directory recreated after git reported success must not be deleted\nstderr: {stderr}"
    );
}

// ── branch rollback owns only its own branch ────────────────────────────────

#[test]
fn failed_creation_keeps_a_branch_created_while_the_add_ran() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-external-branch";
    let worktree = worktree_dir(&root, branch);
    let source = format!(
        r#"agent child
  on start
    say "ok"

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());

    let env_bin = dir.path().join("bin");
    std::fs::create_dir_all(&env_bin).expect("create wrapper dir");
    let marker = dir.path().join("branch-created");
    let real = real_git();
    let script = env_bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"add\" ] && [ ! -e {marker} ]; then\n\
               : > {marker}\n\
               {git} branch {branch}\n\
               exit 1\n\
             fi\n\
             exec {git} \"$@\"\n",
            marker = shell_quote(&marker),
            git = shell_quote(Path::new(&real)),
            branch = shell_quote(Path::new(branch)),
        ),
    )
    .expect("write git wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod git wrapper");

    let forge = Forge::spawn(dir.path(), Some(&env_bin));
    let (status, stdout, stderr) = forge.finish();
    assert!(
        !status.success(),
        "the failed creation must be reported\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        branch_exists(&root, branch),
        "a branch created while the add ran belongs to someone else\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !worktree.exists(),
        "the failed creation must not keep its directory\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn failed_creation_keeps_and_names_a_branch_with_a_commit() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical project dir");
    let branch = "904-committed-branch";
    let worktree = worktree_dir(&root, branch);
    let source = format!(
        r#"agent child
  on start
    say "ok"

fn main
  spawn child as "c"
      isolate worktree "{branch}"
"#
    );
    write_project(dir.path(), &source, "");
    init_git_repo(dir.path());

    let env_bin = dir.path().join("bin");
    std::fs::create_dir_all(&env_bin).expect("create wrapper dir");
    let real = real_git();
    let script = env_bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"worktree\" ] && [ \"$2\" = \"add\" ]; then\n\
               {git} \"$@\"\n\
               status=$?\n\
               if [ $status -eq 0 ]; then\n\
                 printf committed > {file}\n\
                 {git} -C {worktree} add committed.txt\n\
                 {git} -C {worktree} commit -q -m \"made in attempt\"\n\
               fi\n\
               exit 1\n\
             fi\n\
             exec {git} \"$@\"\n",
            git = shell_quote(Path::new(&real)),
            file = shell_quote(&worktree.join("committed.txt")),
            worktree = shell_quote(&worktree),
        ),
    )
    .expect("write git wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod git wrapper");

    let forge = Forge::spawn(dir.path(), Some(&env_bin));
    let (status, stdout, stderr) = forge.finish();
    let output = format!("{stdout}\n{stderr}");
    assert!(
        !status.success(),
        "the failed creation must be reported\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        branch_exists(&root, branch),
        "a branch with commits made during the failed attempt must stay\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        output.contains(&format!("failed to remove branch '{branch}'")),
        "the creation error must name the kept branch and why\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !worktree.exists(),
        "the failed creation must not keep its directory\nstdout: {stdout}\nstderr: {stderr}"
    );
}
