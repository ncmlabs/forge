//! Real-process, real-signal tests for #643 slice 2.
//!
//! Every child is started in a process group of its own (`setpgid`), so a
//! signal sent to its pid never reaches the test runner. Conditions are
//! polled, never fixed sleeps, except where a signal has to settle before a
//! setup gate is released.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use forge::cli_signal::STOP_LIMIT;

const LIMIT: Duration = Duration::from_secs(20);

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < LIMIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_pid_file(path: &Path) -> u32 {
    let mut pid = None;
    wait_for("pid file", || {
        pid = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        pid.is_some()
    });
    pid.expect("pid file parsed")
}

fn wait_exit(child: &mut Child) -> ExitStatus {
    let mut status = None;
    wait_for("child exit", || {
        status = child.try_wait().expect("try_wait");
        status.is_some()
    });
    status.expect("exit status")
}

fn process_gone(pid: u32) {
    wait_for("process gone", || {
        (unsafe { libc::kill(pid as libc::pid_t, 0) }) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    });
}

fn signal(pid: u32, sig: libc::c_int) {
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    assert_eq!(rc, 0, "kill({pid}, {sig}) failed");
}

fn spawn_forge(args: &[&str], cwd: &Path, stdin: bool) -> Child {
    spawn_forge_env(args, cwd, stdin, &[])
}

fn spawn_forge_env(args: &[&str], cwd: &Path, stdin: bool, envs: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(args)
        .current_dir(cwd)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_BUDGET")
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
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    cmd.spawn().expect("spawn forge")
}

fn collect(child: &mut Child) -> (ExitStatus, String, String) {
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .unwrap();
    (child.wait().expect("wait"), stdout, stderr)
}

/// Wait for the child to exit, but kill and fail it after `limit`, so a
/// missed signal does not hang the suite.
fn collect_within(child: &mut Child, limit: Duration) -> (ExitStatus, String, String) {
    let start = Instant::now();
    while child.try_wait().expect("try_wait").is_none() {
        if start.elapsed() >= limit {
            let _ = child.kill();
            let (status, stdout, stderr) = collect(child);
            panic!("child did not exit within {limit:?} ({status:?}): {stdout} {stderr}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    collect(child)
}

/// A program that says, starts a background command writing its pid, then
/// hangs in a foreground command that writes its own pid until signalled.
fn hanging_program(pid_file: &Path, fg_pid_file: &Path) -> String {
    format!(
        "fn main\n  say \"before\"\n  handle = command \"echo $$ > {}; sleep 60\" background true timeout 60s\n  wait = command \"echo $$ > {}; sleep 60\"\n  say \"after\"\n",
        pid_file.display(),
        fg_pid_file.display()
    )
}

fn hanging_agent(pid_file: &Path, fg_pid_file: &Path) -> String {
    format!(
        "agent sayer\n  on go\n    say \"handler before\"\n    handle = command \"echo $$ > {}; sleep 60\" background true timeout 60s\n    wait = command \"echo $$ > {}; sleep 60\"\n    give \"done\"\n",
        pid_file.display(),
        fg_pid_file.display()
    )
}

/// Spawn one entry point, wait until both the background command and the
/// foreground command have written their pid files, signal it, and check the
/// interrupted report. `json` selects `--json` mode.
fn interrupted_case(
    args: &[&str],
    cwd: &Path,
    pid_file: &Path,
    fg_pid_file: &Path,
    sig: libc::c_int,
    code: i32,
    json: bool,
) {
    let mut child = spawn_forge(args, cwd, false);
    let pid = child.id();
    let bg_pid = wait_pid_file(pid_file);
    let fg_pid = wait_pid_file(fg_pid_file);
    let signalled = Instant::now();
    signal(pid, sig);
    let (status, stdout, stderr) = collect(&mut child);
    assert_eq!(
        status.code(),
        Some(code),
        "args {args:?} sig {sig} after {:?} stdout: {stdout} stderr: {stderr}",
        signalled.elapsed()
    );
    process_gone(bg_pid);
    process_gone(fg_pid);
    if json {
        let doc: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not exactly one JSON document ({e}): {stdout}"));
        assert_eq!(doc["status"], "error", "{doc}");
        assert_eq!(doc["error"]["type"], "interrupted", "{doc}");
        assert!(
            doc["data"]["output"]
                .as_array()
                .map(|lines| lines.iter().any(|l| l == "before" || l == "handler before"))
                .unwrap_or(false),
            "output so far missing: {doc}"
        );
        assert!(doc["duration_ms"].is_number(), "{doc}");
        assert!(doc["cost"].is_number(), "{doc}");
    } else {
        assert!(stdout.contains("before"), "text output so far: {stdout}");
        let name = if sig == libc::SIGINT {
            "SIGINT"
        } else {
            "SIGTERM"
        };
        assert!(
            stderr.contains(&format!("interrupted by {name}")),
            "stderr: {stderr}"
        );
        assert!(
            !stdout.contains("after"),
            "program ran past the signal: {stdout}"
        );
    }
}

#[test]
fn interrupted_each_entry_point_signal_and_mode() {
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        for json in [true, false] {
            // run (file)
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("pid");
            let fg_pid_file = dir.path().join("fg.pid");
            std::fs::write(
                dir.path().join("main.forge"),
                hanging_program(&pid_file, &fg_pid_file),
            )
            .unwrap();
            let mut args = vec!["run"];
            if json {
                args.push("--json");
            }
            args.push("main.forge");
            interrupted_case(&args, dir.path(), &pid_file, &fg_pid_file, sig, code, json);

            // run (manifest)
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("pid");
            let fg_pid_file = dir.path().join("fg.pid");
            std::fs::write(
                dir.path().join("main.forge"),
                hanging_program(&pid_file, &fg_pid_file),
            )
            .unwrap();
            std::fs::write(
                dir.path().join("lib.forge"),
                "pure helper\n  needs x: Number\n  gives Number\n  do\n    give x + 1\n",
            )
            .unwrap();
            std::fs::write(
                dir.path().join("forge.project.toml"),
                "[project]\nname = \"t\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"main.forge\"\nsources = [\"lib.forge\"]\n",
            )
            .unwrap();
            let mut args = vec!["run"];
            if json {
                args.push("--json");
            }
            args.extend_from_slice(&["--manifest", "forge.project.toml"]);
            interrupted_case(&args, dir.path(), &pid_file, &fg_pid_file, sig, code, json);

            // trace
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("pid");
            let fg_pid_file = dir.path().join("fg.pid");
            std::fs::write(
                dir.path().join("main.forge"),
                hanging_program(&pid_file, &fg_pid_file),
            )
            .unwrap();
            let mut args = vec!["trace"];
            if json {
                args.push("--json");
            }
            args.push("main.forge");
            interrupted_case(&args, dir.path(), &pid_file, &fg_pid_file, sig, code, json);

            // test (replay, no LLM calls)
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("pid");
            let fg_pid_file = dir.path().join("fg.pid");
            std::fs::write(
                dir.path().join("main.forge"),
                hanging_program(&pid_file, &fg_pid_file),
            )
            .unwrap();
            std::fs::write(
                dir.path().join("main.forge.fixtures.json"),
                "{\"version\":1,\"calls\":[]}\n",
            )
            .unwrap();
            let mut args = vec!["test"];
            if json {
                args.push("--json");
            }
            args.push("main.forge");
            interrupted_case(&args, dir.path(), &pid_file, &fg_pid_file, sig, code, json);

            // send
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("pid");
            let fg_pid_file = dir.path().join("fg.pid");
            std::fs::write(
                dir.path().join("agent.forge"),
                hanging_agent(&pid_file, &fg_pid_file),
            )
            .unwrap();
            let mut args = vec!["send"];
            if json {
                args.push("--json");
            }
            args.extend_from_slice(&["agent.forge", "go"]);
            interrupted_case(&args, dir.path(), &pid_file, &fg_pid_file, sig, code, json);
        }
    }
}

#[test]
fn agent_interrupted_while_waiting_for_input_and_during_dispatch() {
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        // While waiting for input: signal before any dispatch.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let fg_pid_file = dir.path().join("fg.pid");
        std::fs::write(
            dir.path().join("agent.forge"),
            hanging_agent(&pid_file, &fg_pid_file),
        )
        .unwrap();
        let mut child = spawn_forge(&["agent", "agent.forge"], dir.path(), true);
        let seen: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        {
            let seen = seen.clone();
            let mut stdout = child.stdout.take().expect("stdout");
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut byte = [0u8; 1];
                loop {
                    match stdout.read(&mut byte) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => seen.lock().unwrap().push(byte[0] as char),
                    }
                }
            });
        }
        wait_for("agent prompt", || seen.lock().unwrap().contains("> "));
        signal(child.id(), sig);
        let status = wait_exit(&mut child);
        assert_eq!(status.code(), Some(code), "waiting-input agent sig {sig}");
        let _ = child
            .stderr
            .take()
            .expect("stderr")
            .read_to_string(&mut String::new());

        // During a dispatch.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let fg_pid_file = dir.path().join("fg.pid");
        std::fs::write(
            dir.path().join("agent.forge"),
            hanging_agent(&pid_file, &fg_pid_file),
        )
        .unwrap();
        let mut child = spawn_forge(&["agent", "agent.forge"], dir.path(), true);
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(b"go\n")
            .unwrap();
        let bg_pid = wait_pid_file(&pid_file);
        let fg_pid = wait_pid_file(&fg_pid_file);
        signal(child.id(), sig);
        let (status, _stdout, stderr) = collect(&mut child);
        assert_eq!(
            status.code(),
            Some(code),
            "dispatch agent sig {sig} stderr: {stderr}"
        );
        process_gone(bg_pid);
        process_gone(fg_pid);
    }
}

#[test]
fn agent_handler_command_reads_stdin_before_next_event() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("agent.forge"),
        r#"agent sayer
  on readline
    ready_path = env.get("FORGE_TEST_READY", "")
    got_path = env.get("FORGE_TEST_GOT", "")
    handle = command "printf ready > {ready_path}; IFS= read -r line; printf %s $line > {got_path}" background true timeout 10s
    wait = command "while [ ! -s {got_path} ]; do sleep 0.01; done" timeout 10s
  on secret
    say "SECRET EVENT"
  on finish
    retire
"#,
    )
    .unwrap();
    let ready = dir.path().join("ready");
    let got = dir.path().join("got");
    let mut child = spawn_forge_env(
        &["agent", "agent.forge"],
        dir.path(),
        true,
        &[
            ("FORGE_TEST_READY", ready.to_str().unwrap()),
            ("FORGE_TEST_GOT", got.to_str().unwrap()),
        ],
    );
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"readline\n").unwrap();

    wait_for("handler command ready", || ready.exists());
    stdin.write_all(b"secret\n").unwrap();
    wait_for("handler command got line", || {
        std::fs::metadata(&got).is_ok_and(|meta| meta.len() > 0)
    });
    assert_eq!(
        std::fs::read_to_string(&got).unwrap(),
        "secret",
        "the handler command must read the line from stdin"
    );

    stdin.write_all(b"finish\n").unwrap();
    drop(stdin);
    let (status, stdout, stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(0), "stdout: {stdout} stderr: {stderr}");
    assert!(
        !stdout.contains("SECRET EVENT"),
        "the command line was dispatched as an event: {stdout}"
    );
}

#[test]
fn agent_invalid_utf8_input_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("agent.forge"),
        "agent sayer\n  on go\n    say \"ok\"\n",
    )
    .unwrap();
    let mut child = spawn_forge(&["agent", "agent.forge"], dir.path(), true);
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(&[0xff, b'\n'])
        .unwrap();
    drop(child.stdin.take());
    let (status, stdout, stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(1), "stdout: {stdout} stderr: {stderr}");
    assert!(
        stderr.contains("stream did not contain valid UTF-8"),
        "missing read error: {stderr:?}"
    );
}

#[test]
fn send_ends_its_background_command_at_the_normal_end() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    std::fs::write(
        dir.path().join("agent.forge"),
        format!(
            "agent sayer\n  on go\n    say \"handler before\"\n    handle = command \"echo $$ > {}; sleep 60\" background true timeout 60s\n    wait = command \"sleep 0.5\"\n    give \"done\"\n",
            pid_file.display()
        ),
    )
    .unwrap();
    let mut child = spawn_forge(&["send", "--json", "agent.forge", "go"], dir.path(), false);
    let bg_pid = wait_pid_file(&pid_file);
    let (status, stdout, _stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(0), "{stdout}");
    process_gone(bg_pid);
}

/// A background command whose pipe holder runs in its own session, so the
/// stop's group SIGKILL does not reach it and its stdout pipe stays open.
fn hanging_pipe_program(pid_file: &Path, holder_pid: &Path) -> String {
    format!(
        "fn main\n  say \"before\"\n  handle = command \"perl -MPOSIX=setsid -e 'POSIX::setsid() != -1 or die q(setsid failed); open(my $m, q(>), $ARGV[0]) or die; print $m $$; close $m; sleep 60' {} & echo $$ > {}; wait\" background true timeout 60s\n  wait = command \"sleep 60\"\n  say \"after\"\n",
        holder_pid.display(),
        pid_file.display()
    )
}

struct HolderGuard {
    pid: Option<u32>,
}

impl HolderGuard {
    fn new(pid: u32) -> Self {
        Self { pid: Some(pid) }
    }

    fn finish(mut self) {
        let pid = self.pid.take().expect("armed holder");
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        process_gone(pid);
    }
}

impl Drop for HolderGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

/// The stop hangs only until the output readers give up (200 ms). A second
/// signal sent later than that finds a finished stop and the first signal's
/// exit code: the case was not hit, so it is tried again. A second signal that
/// is ignored never gives `expected` and fails.
fn until_second_signal_hits(first_code: i32, expected: i32, case: impl Fn() -> Option<i32>) {
    for _ in 0..10 {
        let code = case();
        if code != Some(first_code) {
            assert_eq!(code, Some(expected));
            return;
        }
    }
    panic!("the second signal never decided the exit code");
}

#[test]
fn second_signal_while_a_hanging_stop_runs_exits_at_once() {
    until_second_signal_hits(130, 143, second_signal_case);
}

fn second_signal_case() -> Option<i32> {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let holder_file = dir.path().join("holder.pid");
    std::fs::write(
        dir.path().join("main.forge"),
        hanging_pipe_program(&pid_file, &holder_file),
    )
    .unwrap();
    let mut child = spawn_forge(&["run", "--json", "main.forge"], dir.path(), false);
    let pid = child.id();
    let bg_pid = wait_pid_file(&pid_file);
    let holder = HolderGuard::new(wait_pid_file(&holder_file));
    let start = Instant::now();
    signal(pid, libc::SIGINT);
    // Wait until the stop has begun (the background shell is killed by
    // shutdown_all) before the second signal: two signals pending at
    // once are delivered in LIFO order, so back-to-back kills could
    // record the second signal first.
    process_gone(bg_pid);
    signal(pid, libc::SIGTERM);
    let (status, stdout, _stderr) = collect(&mut child);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "second signal must not wait for the stop limit"
    );
    if status.code() == Some(143) {
        assert!(stdout.is_empty(), "no document may be begun: {stdout}");
    }
    holder.finish();
    status.code()
}

#[test]
fn first_signal_with_hanging_stop_still_reports_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let holder_file = dir.path().join("holder.pid");
    std::fs::write(
        dir.path().join("main.forge"),
        hanging_pipe_program(&pid_file, &holder_file),
    )
    .unwrap();
    let mut child = spawn_forge(&["run", "--json", "main.forge"], dir.path(), false);
    let pid = child.id();
    let _bg_pid = wait_pid_file(&pid_file);
    let holder = HolderGuard::new(wait_pid_file(&holder_file));
    signal(pid, libc::SIGINT);
    let (status, stdout, _stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(130), "stdout: {stdout}");
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(doc["error"]["type"], "interrupted");
    assert_eq!(doc["data"]["output"], serde_json::json!(["before"]));
    holder.finish();
}

#[test]
fn signal_before_the_program_starts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.forge"), "fn main\n  say \"hi\"\n").unwrap();
    // Loading the configuration blocks opening this FIFO, so the child is
    // in setup (handlers registered, program parsed but not started) when
    // the signal arrives. The test then releases the gate.
    let config = dir.path().join("forge.config.toml");
    let made = Command::new("mkfifo")
        .arg(&config)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo failed");
    let mut child = spawn_forge(&["run", "--json", "main.forge"], dir.path(), false);
    let (tx, rx) = std::sync::mpsc::channel();
    let path = config.clone();
    std::thread::spawn(move || {
        let _ = tx.send(std::fs::OpenOptions::new().write(true).open(&path));
    });
    let mut writer = rx
        .recv_timeout(LIMIT)
        .expect("child opened the config FIFO")
        .expect("open config FIFO");
    signal(child.id(), libc::SIGINT);
    // Give the signal thread time to publish the signal before the gate is
    // released, so it is recorded before the run starts.
    std::thread::sleep(Duration::from_millis(200));
    writer
        .write_all(b"[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n")
        .unwrap();
    drop(writer);
    let (status, stdout, _stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(130), "stdout: {stdout}");
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(doc["error"]["type"], "interrupted");
    assert_eq!(doc["command"], "run");
    assert_eq!(
        doc["data"]["output"],
        serde_json::json!([]),
        "the program must not have run: {doc}"
    );
}

#[test]
fn signals_while_every_tokio_worker_is_blocked() {
    // Worker-blocked case: a synchronous `file.read` on a held-open FIFO
    // occupies the only tokio worker.
    fn blocked_program(gate: &Path) -> String {
        format!(
            "#! boundary: server\nfn main\n  say \"blocked\"\n  contents = file.read(\"{}\")\n  wait = command \"sleep 60\"\n  say \"after\"\n",
            gate.display()
        )
    }

    fn spawn_blocked(dir: &Path, gate: &Path) -> (Child, std::fs::File, Arc<Mutex<String>>) {
        let made = Command::new("mkfifo")
            .arg(gate)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo failed");
        std::fs::write(dir.join("main.forge"), blocked_program(gate)).unwrap();
        let mut child = spawn_forge_env(
            &["run", "main.forge"],
            dir,
            false,
            &[("TOKIO_WORKER_THREADS", "1")],
        );
        // The blocking open returns once the child has opened the FIFO for
        // reading; holding the writer keeps it blocked in `file.read`.
        let (tx, rx) = std::sync::mpsc::channel();
        let path = gate.to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(std::fs::OpenOptions::new().write(true).open(&path));
        });
        let gate_handle = rx
            .recv_timeout(LIMIT)
            .expect("child opened the gate FIFO")
            .expect("open gate FIFO");
        let mut stdout = child.stdout.take().expect("stdout");
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_reader = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen_reader
                        .lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&buf[..n])),
                }
            }
        });
        wait_for("blocked worker started", || {
            seen.lock().unwrap().contains("blocked")
        });
        (child, gate_handle, seen)
    }

    // First signal: recorded while the worker is blocked, then the program
    // is unblocked and the run stops with the interrupted report.
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let (mut child, gate_handle, seen) = spawn_blocked(dir.path(), &gate);
    let pid = child.id();
    signal(pid, libc::SIGINT);
    drop(gate_handle);
    let status = wait_exit(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(130), "stderr: {stderr}");
    assert!(stderr.contains("interrupted by SIGINT"), "stderr: {stderr}");
    assert!(
        !seen.lock().unwrap().contains("after"),
        "program ran past the signal: {}",
        seen.lock().unwrap()
    );

    // Second signal: the signal thread exits at once even though every
    // tokio worker is still blocked.
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let (mut child, gate_handle, seen) = spawn_blocked(dir.path(), &gate);
    let pid = child.id();
    let start = Instant::now();
    signal(pid, libc::SIGTERM);
    // One signal must not end the run while the worker is blocked: the
    // stop runs on the blocked runtime, not on the signal thread.
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "the run ended on one signal while every worker was blocked"
    );
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            start.elapsed() < LIMIT,
            "second signal must exit while the tokio workers are blocked"
        );
        let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(143));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "second signal must not wait for the blocked worker"
    );
    assert!(!seen.lock().unwrap().contains("after"));
    drop(gate_handle);
}

#[test]
fn interrupted_record_run_keeps_recorded_calls() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("main.forge");
    let started = dir.path().join("command-started");
    std::fs::write(
        &program,
        format!(
            "use\n  llm.reason\n\nfn main\n  answer = reason \"hello\"\n  wait = command \"touch {}; sleep 60\"\n  say \"after\"\n",
            started.display()
        ),
    )
    .unwrap();
    let fixtures = dir.path().join("main.forge.fixtures.json");
    let mut child = spawn_forge(&["run", "main.forge", "--record"], dir.path(), false);
    wait_for("command hanging", || started.exists());
    signal(child.id(), libc::SIGINT);
    let (status, _stdout, _stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(130));
    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&fixtures).expect("recorded fixture file exists"),
    )
    .expect("fixture file is valid JSON after an interrupt");
    let calls = saved["calls"].as_array().expect("calls array");
    assert_eq!(calls.len(), 1, "the recorded call is kept: {saved}");
    assert_eq!(calls[0]["prompt_preview"], "hello", "{saved}");
}

fn expect_case(dir: &Path, sig: libc::c_int, code: i32) {
    let pid_file = dir.join("pid");
    let fg_pid_file = dir.join("fg.pid");
    std::fs::write(
        dir.join("main.forge"),
        hanging_program(&pid_file, &fg_pid_file),
    )
    .unwrap();
    std::fs::write(dir.join("fixtures.json"), "{\"version\":1,\"calls\":[]}\n").unwrap();
    std::fs::write(dir.join("expected.txt"), "before\n").unwrap();
    let mut child = spawn_forge(
        &[
            "test",
            "--json",
            "main.forge",
            "--fixtures",
            "fixtures.json",
            "--expect",
            "expected.txt",
        ],
        dir,
        false,
    );
    let pid = child.id();
    let bg_pid = wait_pid_file(&pid_file);
    let fg_pid = wait_pid_file(&fg_pid_file);
    signal(pid, sig);
    let (status, stdout, _stderr) = collect(&mut child);
    assert_eq!(status.code(), Some(code), "stdout: {stdout}");
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(doc["error"]["type"], "interrupted", "{doc}");
    assert!(
        doc["data"]["output"]
            .as_array()
            .map(|lines| lines.iter().any(|l| l == "before"))
            .unwrap_or(false),
        "output so far missing: {doc}"
    );
    assert!(doc["cost"].is_null(), "cost must be null: {doc}");
    process_gone(bg_pid);
    process_gone(fg_pid);
}

#[test]
fn test_expect_with_one_signal() {
    let dir = tempfile::tempdir().unwrap();
    expect_case(dir.path(), libc::SIGINT, 130);
    let dir = tempfile::tempdir().unwrap();
    expect_case(dir.path(), libc::SIGTERM, 143);
}

#[test]
fn test_expect_with_two_signals() {
    until_second_signal_hits(130, 143, test_expect_two_signals_case);
}

fn test_expect_two_signals_case() -> Option<i32> {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let holder_file = dir.path().join("holder.pid");
    std::fs::write(
        dir.path().join("main.forge"),
        hanging_pipe_program(&pid_file, &holder_file),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("fixtures.json"),
        "{\"version\":1,\"calls\":[]}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("expected.txt"), "before\n").unwrap();
    let mut child = spawn_forge(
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
    );
    let pid = child.id();
    let bg_pid = wait_pid_file(&pid_file);
    let holder = HolderGuard::new(wait_pid_file(&holder_file));
    signal(pid, libc::SIGINT);
    // Wait until the first signal has been forwarded and the child's
    // stop has begun (its background shell is killed), then send the
    // second: it must exit with the second signal's code.
    process_gone(bg_pid);
    signal(pid, libc::SIGTERM);
    let (status, stdout, _stderr) = collect(&mut child);
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(doc["error"]["type"], "interrupted", "{doc}");
    assert!(doc["cost"].is_null(), "{doc}");
    process_gone(bg_pid);
    holder.finish();
    status.code()
}

/// A compute-only program: writes its marker, then runs a long `for` loop.
fn long_for_program(marker: &Path) -> String {
    let items = vec!["1"; 1000].join(", ");
    format!(
        "#! boundary: server\npure rounds\n  needs items: Number[]\n  gives Number\n  do\n    n = 0\n    for a in items\n      for b in items\n        n = n + 1\n    give n\n\nfn main\n  say \"before\"\n  r = file.write(\"{}\", \"started\")\n  items = [{items}]\n  say rounds(items)\n",
        marker.display()
    )
}

/// A compute-only program: writes its marker, then recurses without a loop.
/// Depth 9 stays well below the debug stack overflow (depth 11 locally);
/// eight calls keep the computation long enough to signal while it runs.
fn long_recursion_program(marker: &Path) -> String {
    let calls = "  a = tree(9)\n".repeat(8);
    format!(
        "#! boundary: server\npure tree\n  needs n: Number\n  gives Number\n  do\n    if n <= 0\n      give 0\n    give tree(n - 1) + tree(n - 1) + tree(n - 1)\n\nfn main\n  say \"before\"\n  r = file.write(\"{}\", \"started\")\n{calls}  say a\n",
        marker.display()
    )
}

/// Wait for the marker, send one SIGINT, and require exit 130 within
/// `STOP_LIMIT` with an interrupted report in either output mode.
fn compute_sigint_case(dir: &Path, source: &str, marker: &Path, json: bool) {
    std::fs::write(dir.join("main.forge"), source).unwrap();
    let mut args = vec!["run"];
    if json {
        args.push("--json");
    }
    args.push("main.forge");
    let mut child = spawn_forge(&args, dir, false);
    wait_for("program marker", || marker.exists());
    let started = Instant::now();
    signal(child.id(), libc::SIGINT);
    let (status, stdout, stderr) = collect_within(&mut child, LIMIT);
    let elapsed = started.elapsed();
    assert!(
        elapsed < STOP_LIMIT,
        "SIGINT stop took {elapsed:?}, over STOP_LIMIT {STOP_LIMIT:?}"
    );
    assert_eq!(
        status.code(),
        Some(130),
        "json {json}: stdout: {stdout} stderr: {stderr}"
    );
    if json {
        let doc: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
        assert_eq!(doc["status"], "error", "{doc}");
        assert_eq!(doc["error"]["type"], "interrupted", "{doc}");
        assert!(
            doc["data"]["output"]
                .as_array()
                .map(|lines| lines.iter().any(|l| l == "before"))
                .unwrap_or(false),
            "output so far missing: {doc}"
        );
    } else {
        assert!(stderr.contains("interrupted by SIGINT"), "stderr: {stderr}");
        assert!(stdout.contains("before"), "stdout: {stdout}");
    }
}

#[test]
fn sigint_stops_a_long_for_loop() {
    for json in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let source = long_for_program(&marker);
        compute_sigint_case(dir.path(), &source, &marker, json);
    }
}

#[test]
fn sigint_stops_long_recursion_without_a_loop() {
    for json in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let source = long_recursion_program(&marker);
        compute_sigint_case(dir.path(), &source, &marker, json);
    }
}
