//! Real-process acceptance tests for #643 slice 5: process groups.
//!
//! Every test starts real `forge` processes on Unix and checks the leader and
//! its grandchildren (scripts never `exec`) are gone on stop, timeout, cancel,
//! retire, forced session end and signals. Every wait and every cleanup is
//! bounded; registered pids are SIGKILLed on drop unless confirmed gone.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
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

fn read_pids(path: &Path) -> Vec<i32> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| {
            text.split_whitespace()
                .filter_map(|part| part.parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn wait_for_pids(path: &Path) -> Vec<i32> {
    let mut pids = Vec::new();
    wait_for("pid file", || {
        pids = read_pids(path);
        pids.len() >= 2
    });
    pids
}

fn assert_gone(pids: &[i32]) {
    let start = Instant::now();
    loop {
        let alive: Vec<i32> = pids
            .iter()
            .copied()
            .filter(|pid| (unsafe { libc::kill(*pid, 0) }) == 0)
            .collect();
        if alive.is_empty() {
            return;
        }
        if start.elapsed() >= GONE_LIMIT {
            panic!("processes still alive (or zombie): {alive:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn pid_alive(pid: i32) -> bool {
    (unsafe { libc::kill(pid, 0) }) == 0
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
            pids.extend(read_pids(file));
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

struct ForgeChild {
    child: Child,
    pid: u32,
    keep_alive: bool,
}

impl ForgeChild {
    fn spawn(
        args: &[&str],
        cwd: &Path,
        stdin: bool,
        envs: &[(&str, &str)],
        ignore_signals: bool,
    ) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.args(args)
            .current_dir(cwd)
            .env("FORGE_MOCK", "1")
            .env_remove("FORGE_OUTPUT")
            .env_remove("FORGE_PROVIDER")
            .env_remove("FORGE_TRACE")
            .env_remove("FORGE_BUDGET")
            .env_remove("FORGE_CONFIG")
            .env_remove("FORGE_APP_CONFIG")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        if stdin {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        unsafe {
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if ignore_signals {
                    libc::signal(libc::SIGINT, libc::SIG_IGN);
                    libc::signal(libc::SIGTERM, libc::SIG_IGN);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn forge");
        let pid = child.id();
        Self {
            child,
            pid,
            keep_alive: false,
        }
    }

    fn signal(&self, sig: libc::c_int) {
        let rc = unsafe { libc::kill(self.pid as libc::pid_t, sig) };
        assert_eq!(rc, 0, "kill({}, {sig}) failed", self.pid);
    }

    fn stdin(&mut self) -> &mut std::process::ChildStdin {
        self.child.stdin.as_mut().expect("piped stdin")
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn alive(&mut self) -> bool {
        self.try_wait().expect("try_wait").is_none()
    }

    fn collect_within(&mut self, limit: Duration) -> (ExitStatus, String, String) {
        let start = Instant::now();
        while self.alive() {
            if start.elapsed() >= limit {
                let _ = self.child.kill();
                let (status, stdout, stderr) = self.collect();
                panic!(
                    "child did not exit within {limit:?} ({status:?}): stdout={stdout} stderr={stderr}"
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.collect()
    }

    fn collect(&mut self) -> (ExitStatus, String, String) {
        let mut stdout = String::new();
        if let Some(mut pipe) = self.child.stdout.take() {
            let _ = pipe.read_to_string(&mut stdout);
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        let status = self.child.wait().expect("wait forge");
        self.keep_alive = true;
        (status, stdout, stderr)
    }
}

impl Drop for ForgeChild {
    fn drop(&mut self) {
        if !self.keep_alive {
            unsafe {
                libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL);
                libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn write_config(dir: &Path) {
    std::fs::write(
        dir.join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .unwrap();
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// A script that spawns a child without `exec` and records both pids.
fn write_group_script(dir: &Path, name: &str, pids: &Path, ignore_signals: bool) -> PathBuf {
    let script = dir.join(name);
    let trap = if ignore_signals {
        "trap '' INT TERM\n"
    } else {
        ""
    };
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n{trap}sleep 600 &\nprintf '%s %s\\n' \"$$\" \"$!\" >> {}\nwait\n",
            shell_quote(pids)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A script that exits by itself and leaves a detached child behind.
fn write_detached_script(dir: &Path, name: &str, pids: &Path, exit_code: i32) -> PathBuf {
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nsleep 600 >/dev/null 2>&1 &\nprintf '%s %s\\n' \"$$\" \"$!\" >> {}\nexit {exit_code}\n",
            shell_quote(pids)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn pids_file(dir: &Path) -> PathBuf {
    dir.join("pids")
}

fn write_program(dir: &Path, source: &str) -> PathBuf {
    write_config(dir);
    let path = dir.join("main.forge");
    std::fs::write(&path, source).unwrap();
    path
}

// ── Foreground commands/exec ────────────────────────────────────────────────

#[test]
fn foreground_timeout_kills_group_with_grandchild_holding_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  result = command \"sh {}\" timeout 1s\n  say result.exit_code\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    let pids = wait_for_pids(&pids);
    let started = Instant::now();
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert!(
        !status.success(),
        "timed out command must fail: {stdout} {stderr}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout stop hung: {:?}",
        started.elapsed()
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn exec_first_signal_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  result = exec \"sh {}\"\n  say result\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    let pids = wait_for_pids(&pids);
    // exec has a fixed 30 s timeout; stop it with the first signal instead.
    child.signal(libc::SIGINT);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert_eq!(
        status.code(),
        Some(130),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn foreground_first_signal_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  result = command \"sh {}\" timeout 60s\n  say result.exit_code\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(
        &["run", "--json", "main.forge"],
        dir.path(),
        false,
        &[],
        false,
    );
    let pids = wait_for_pids(&pids);
    child.signal(libc::SIGINT);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert_eq!(
        status.code(),
        Some(130),
        "stdout: {stdout} stderr: {stderr}"
    );
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(doc["error"]["type"], "interrupted", "{doc}");
    assert_gone(&pids);
    guard.disarm(&pids);
}

// ── Background commands ─────────────────────────────────────────────────────

#[test]
fn background_timeout_kills_group_with_grandchild_holding_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  handle = command \"sh {}\" background true timeout 1s\n  wait = command \"sleep 2\" timeout 10s\n  status = command.status(handle)\n  say \"done\"\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    let pids = wait_for_pids(&pids);
    let started = Instant::now();
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(10));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("done"), "stdout: {stdout}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "background timeout stop hung: {:?}",
        started.elapsed()
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn background_cancel_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  p = env.get(\"FORGE_TEST_PIDS\", \"\")\n  handle = command \"sh {}\" background true timeout 60s\n  ready = command \"while [ ! -s {{p}} ]; do sleep 0.01; done\" timeout 10s\n  command.cancel(handle)\n  wait = command \"sleep 0.5\" timeout 10s\n  say \"after\"\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(
        &["run", "main.forge"],
        dir.path(),
        false,
        &[("FORGE_TEST_PIDS", pids.to_str().unwrap())],
        false,
    );
    let pids = wait_for_pids(&pids);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(10));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("after"), "stdout: {stdout}");
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn background_first_signal_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  handle = command \"sh {}\" background true timeout 60s\n  wait = command \"sleep 60\" timeout 60s\n  say \"after\"\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    let pids = wait_for_pids(&pids);
    child.signal(libc::SIGINT);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert_eq!(
        status.code(),
        Some(130),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn background_timeout_kills_group_even_when_children_ignore_sigint_and_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, true);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "fn main\n  handle = command \"sh {}\" background true timeout 1s\n  wait = command \"sleep 2\" timeout 10s\n  say \"done\"\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    let pids = wait_for_pids(&pids);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(10));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn agent_retire_kills_background_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, false);
    let mut guard = PidsGuard::new(&[&pids]);
    write_program(
        dir.path(),
        &format!(
            "agent worker\n  on start\n    p = env.get(\"FORGE_TEST_PIDS\", \"\")\n    handle = command \"sh {}\" background true timeout 60s\n    ready = command \"while [ ! -s {{p}} ]; do sleep 0.01; done\" timeout 10s\n    retire\n\nfn main\n  spawn worker as \"w\"\n  wait = command \"sleep 1\" timeout 10s\n  say \"main\"\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(
        &["run", "main.forge"],
        dir.path(),
        false,
        &[("FORGE_TEST_PIDS", pids.to_str().unwrap())],
        false,
    );
    let pids = wait_for_pids(&pids);
    assert_gone(&pids);
    guard.disarm(&pids);
    assert!(
        child.alive(),
        "the group must be gone on retire, before the program exits"
    );
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("main"), "stdout: {stdout}");
}

// ── Sessions ────────────────────────────────────────────────────────────────

fn write_session_program(dir: &Path, timeout_secs: u64) {
    write_config(dir);
    std::fs::write(
        dir.join("main.forge"),
        format!(
            "fn main\n  result = try session \"x\" agent \"slowagent\" prompt \"hi\" timeout {timeout_secs}s or \"failed\"\n  say result\n"
        ),
    )
    .unwrap();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let pids = pids_file(dir);
    let script = write_group_script(dir, "slowagent", &pids, false);
    // The generic session driver runs the agent executable directly.
    std::fs::copy(&script, bin.join("slowagent")).unwrap();
    std::fs::set_permissions(
        bin.join("slowagent"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
}

fn path_with(bin: &Path) -> String {
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn session_timeout_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    write_session_program(dir.path(), 1);
    let mut guard = PidsGuard::new(&[&pids]);
    let bin = dir.path().join("bin");
    let path = path_with(&bin);
    let mut child = ForgeChild::spawn(
        &["run", "main.forge"],
        dir.path(),
        false,
        &[("PATH", &path)],
        false,
    );
    let pids = wait_for_pids(&pids);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(10));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn session_first_signal_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    write_session_program(dir.path(), 60);
    let mut guard = PidsGuard::new(&[&pids]);
    let bin = dir.path().join("bin");
    let path = path_with(&bin);
    let mut child = ForgeChild::spawn(
        &["run", "--json", "main.forge"],
        dir.path(),
        false,
        &[("PATH", &path)],
        false,
    );
    let pids = wait_for_pids(&pids);
    child.signal(libc::SIGINT);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert_eq!(
        status.code(),
        Some(130),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn session_forced_end_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    write_config(dir.path());
    std::fs::write(
        dir.path().join("main.forge"),
        "agent runner\n  on start\n    try session \"x\" agent \"slowagent\" prompt \"hi\" timeout 60s or \"failed\"\n\nagent keeper\n  on start\n    spawn runner as \"r\"\n    p = env.get(\"FORGE_TEST_PIDS\", \"\")\n    ready = command \"while [ ! -s {p} ]; do sleep 0.01; done\" timeout 10s\n    if ready.success\n      say \"keeper-ready\"\n\nfn main\n  spawn keeper as \"k\"\n  x = 1 / 0\n  say x\n",
    )
    .unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = write_group_script(dir.path(), "slowagent", &pids, false);
    std::fs::copy(&script, bin.join("slowagent")).unwrap();
    std::fs::set_permissions(
        bin.join("slowagent"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let mut guard = PidsGuard::new(&[&pids]);
    let path = path_with(&bin);
    let mut child = ForgeChild::spawn(
        &["run", "main.forge"],
        dir.path(),
        false,
        &[("PATH", &path), ("FORGE_TEST_PIDS", pids.to_str().unwrap())],
        false,
    );
    let pids = wait_for_pids(&pids);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(10));
    assert!(!status.success(), "forced end must fail: {stdout} {stderr}");
    assert!(stderr.contains("division by zero"), "stderr: {stderr}");
    assert_gone(&pids);
    guard.disarm(&pids);
}

// ── Skills ──────────────────────────────────────────────────────────────────

fn write_skill_case(dir: &Path, pids: &Path, timeout_secs: u64) -> PathBuf {
    let skills = dir.join("skills");
    let skill_dir = skills.join("demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let script = write_group_script(dir, "x.sh", pids, false);
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: demo\ndescription: process group test\ntimeout: {timeout_secs}\ncapabilities:\n  - name: run\n    inputs: [Text]\n    output: Text\n    params: [text]\n    executor:\n      kind: command\n      argv: [sh, {}]\n---\nbody\n",
            serde_json::to_string(&script.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("forge.config.toml"),
        format!(
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[skills]\nskill_dirs = [{}]\n",
            serde_json::to_string(&skills.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    let program = dir.join("main.forge");
    std::fs::write(
        &program,
        "use\n  skill.demo.run\n\nfn main\n  result = skill.demo.run(\"x\")\n  say result\n",
    )
    .unwrap();
    script
}

#[test]
fn skill_timeout_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    write_skill_case(dir.path(), &pids, 1);
    let mut guard = PidsGuard::new(&[&pids]);
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    let pids = wait_for_pids(&pids);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(10));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert!(
        stdout.contains("timed out") || stderr.contains("timed out"),
        "skill timeout must be reported: stdout: {stdout} stderr: {stderr}"
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn skill_first_signal_kills_group() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    write_skill_case(dir.path(), &pids, 60);
    let mut guard = PidsGuard::new(&[&pids]);
    let mut child = ForgeChild::spawn(
        &["run", "--json", "main.forge"],
        dir.path(),
        false,
        &[],
        false,
    );
    let pids = wait_for_pids(&pids);
    child.signal(libc::SIGINT);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert_eq!(
        status.code(),
        Some(130),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

// ── Natural exit and detached children ──────────────────────────────────────

#[test]
fn command_ending_itself_lets_detached_child_live_and_is_fast_without_pipes() {
    for exit_code in [0, 3] {
        let dir = tempfile::tempdir().unwrap();
        let pids = pids_file(dir.path());
        let script = write_detached_script(dir.path(), "x.sh", &pids, exit_code);
        let mut guard = PidsGuard::new(&[&pids]);
        write_program(
            dir.path(),
            &format!(
                "fn main\n  result = command \"sh {}\" timeout 5s\n  say result.exit_code\n",
                script.display()
            ),
        );
        let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
        let started = Instant::now();
        let (status, stdout, stderr) = child.collect_within(Duration::from_secs(5));
        assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
        assert!(stdout.contains(&exit_code.to_string()), "stdout: {stdout}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "detached child without pipes slowed the command: {:?}",
            started.elapsed()
        );
        let pids = wait_for_pids(&pids);
        assert_gone(&[pids[0]]);
        guard.disarm(&[pids[0]]);
        assert!(
            pid_alive(pids[1]),
            "detached child of exit-{exit_code} command must survive"
        );
    }
}

#[test]
fn background_command_ending_itself_lets_detached_child_live() {
    for exit_code in [0, 3] {
        let dir = tempfile::tempdir().unwrap();
        let pids = pids_file(dir.path());
        let script = write_detached_script(dir.path(), "x.sh", &pids, exit_code);
        let mut guard = PidsGuard::new(&[&pids]);
        write_program(
            dir.path(),
            &format!(
                "fn main\n  handle = command \"sh {}\" background true timeout 5s\n  wait = command \"sleep 0.5\" timeout 10s\n  say \"done\"\n",
                script.display()
            ),
        );
        let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
        let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
        assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
        let pids = wait_for_pids(&pids);
        assert_gone(&[pids[0]]);
        guard.disarm(&[pids[0]]);
        assert!(
            pid_alive(pids[1]),
            "detached child of exit-{exit_code} background command must survive"
        );
    }
}

// ── Stdin, ignored signals, second signal ───────────────────────────────────

#[test]
fn foreground_command_gets_null_stdin() {
    let dir = tempfile::tempdir().unwrap();
    write_program(
        dir.path(),
        "fn main\n  result = command \"cat\" timeout 5s\n  say \"done\"\n",
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), true, &[], false);
    child.stdin().write_all(b"hello\n").unwrap();
    let started = Instant::now();
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(4));
    assert!(status.success(), "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("done"), "stdout: {stdout}");
    assert!(!stdout.contains("hello"), "stdin leaked: {stdout}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn forge_started_with_signals_ignored_children_get_default_action() {
    for (sig, kill_cmd) in [
        (libc::SIGINT, "kill -INT $$"),
        (libc::SIGTERM, "kill -TERM $$"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("x.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n{kill_cmd}\nsleep 0.2\necho survived\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_program(
            dir.path(),
            &format!(
                "fn main\n  result = command \"sh {}\" timeout 5s\n  say result.stdout\n  say result.exit_code\n",
                script.display()
            ),
        );
        let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], true);
        let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
        assert!(
            status.success(),
            "sig {sig} stdout: {stdout} stderr: {stderr}"
        );
        assert!(
            !stdout.contains("survived"),
            "sig {sig}: child inherited ignored disposition: {stdout}"
        );
        let signal_exit = (128 + sig).to_string();
        assert!(
            stdout
                .lines()
                .any(|line| line.trim() == "-1" || line.trim() == signal_exit),
            "sig {sig}: a signal death reports exit code -1 (or 128+signal from the shell), got: {stdout}"
        );
    }
}

#[test]
fn second_signal_while_commands_are_started_continuously_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let script = write_group_script(dir.path(), "x.sh", &pids, true);
    let mut guard = PidsGuard::new(&[&pids]);
    let items = vec!["1"; 400].join(", ");
    write_program(
        dir.path(),
        &format!(
            "fn main\n  items = [{items}]\n  for i in items\n      handle = command \"sh {}\" background true timeout 60s\n  say \"after\"\n",
            script.display()
        ),
    );
    let mut child = ForgeChild::spawn(&["run", "main.forge"], dir.path(), false, &[], false);
    wait_for("first background command", || !read_pids(&pids).is_empty());
    child.signal(libc::SIGINT);
    std::thread::sleep(Duration::from_millis(5));
    child.signal(libc::SIGTERM);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    assert!(
        status.code() == Some(143),
        "stdout: {stdout} stderr: {stderr}"
    );
    let pids = read_pids(&pids);
    assert_gone(&pids);
    guard.disarm(&pids);
}

#[test]
fn test_expect_second_signal_reaches_child_commands() {
    let dir = tempfile::tempdir().unwrap();
    let pids = pids_file(dir.path());
    let gate = dir.path().join("gate");
    let script = write_group_script(dir.path(), "x.sh", &pids, true);
    let mut guard = PidsGuard::new(&[&pids]);
    let made = Command::new("mkfifo").arg(&gate).status().expect("mkfifo");
    assert!(made.success());
    write_program(
        dir.path(),
        "#! boundary: server\nfn main\n  say \"before\"\n  gate = env.get(\"FORGE_TEST_GATE\", \"\")\n  script = env.get(\"FORGE_TEST_SCRIPT\", \"\")\n  handle = command \"sh {script}\" background true timeout 60s\n  blocked = file.read(gate)\n  say \"after\"\n",
    );
    std::fs::write(
        dir.path().join("fixtures.json"),
        "{\"version\":1,\"calls\":[]}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("expected.txt"), "before\n").unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut child = ForgeChild::spawn(
        &[
            "test",
            "--json",
            "main.forge",
            "--fixtures",
            "fixtures.json",
            "--expect",
            "expected.txt",
        ],
        dir.path(),
        false,
        &[
            ("TOKIO_WORKER_THREADS", "1"),
            ("FORGE_TEST_GATE", gate.to_str().unwrap()),
            ("FORGE_TEST_SCRIPT", script.to_str().unwrap()),
            ("FORGE_TEST_PIDS", pids.to_str().unwrap()),
            ("PATH", &path),
        ],
        false,
    );
    // Hold the gate open so the child's blocking read never returns.
    let (tx, rx) = std::sync::mpsc::channel();
    let gate_path = gate.clone();
    std::thread::spawn(move || {
        let _ = tx.send(std::fs::OpenOptions::new().write(true).open(&gate_path));
    });
    let gate_writer = rx
        .recv_timeout(LIMIT)
        .expect("child opened the gate FIFO")
        .expect("open gate FIFO");
    let pids = wait_for_pids(&pids);
    let started = Instant::now();
    child.signal(libc::SIGINT);
    std::thread::sleep(Duration::from_millis(100));
    child.signal(libc::SIGTERM);
    let (status, stdout, stderr) = child.collect_within(Duration::from_secs(8));
    drop(gate_writer);
    assert_eq!(
        status.code(),
        Some(143),
        "stdout: {stdout} stderr: {stderr}"
    );
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(doc["error"]["type"], "interrupted", "{doc}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "second signal waited: {:?}",
        started.elapsed()
    );
    assert_gone(&pids);
    guard.disarm(&pids);
}

// ── Owner type ──────────────────────────────────────────────────────────────

#[cfg(unix)]
#[tokio::test]
async fn process_group_owner_takes_streams_and_wait_is_repeatable() {
    use forge::runtime::process_group;
    use tokio::io::AsyncReadExt;

    let mut command = tokio::process::Command::new("sh");
    command
        .arg("-c")
        .arg("printf 'hello\\n'; exit 7")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut group = process_group::start(&mut command, None).expect("start process group");
    let mut stdout = group.take_stdout().expect("piped stdout");
    let mut output = String::new();
    stdout
        .read_to_string(&mut output)
        .await
        .expect("read stdout");
    assert_eq!(output, "hello\n");
    let first = group.wait().await.expect("first wait");
    assert_eq!(first.code(), Some(7));
    let second = group.wait().await.expect("second wait");
    assert_eq!(second.code(), Some(7));
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_after_leader_exit_without_reap_is_ok() {
    use forge::runtime::process_group;

    let mut command = tokio::process::Command::new("sh");
    command.arg("-c").arg("exit 0");
    let mut group = process_group::start(&mut command, None).expect("start process group");
    let pid = group.id().expect("child pid") as libc::pid_t;
    let start = Instant::now();
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        assert_eq!(rc, 0, "waitid failed: {}", std::io::Error::last_os_error());
        if unsafe { info.si_pid() } != 0 {
            break;
        }
        assert!(start.elapsed() < LIMIT, "leader did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        group.interrupt().is_ok(),
        "interrupt on an unreaped exited leader must be accepted"
    );
    let status = group.wait().await.expect("wait after interrupt");
    assert!(status.success());
}
