//! Signal and stop tests for #643 slice 4: compiled generated programs,
//! real signals, Unix only.
//!
//! Every generated program is built once and reused by all tests. Each child
//! runs in its own process group, and every wait is bounded.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use forge::build::BuildPipeline;
use forge::cli_signal::STOP_LIMIT;
use forge::manifest::ProjectManifest;

const LIMIT: Duration = Duration::from_secs(20);
/// Extra time for process start and pipe collection on a busy machine.
const TIMING_MARGIN: Duration = Duration::from_secs(1);

/// Set the generated build cache once, before any test starts a process.
fn cargo_target_dir() -> PathBuf {
    static ONCE: Once = Once::new();
    static TARGET_DIR: OnceLock<PathBuf> = OnceLock::new();
    let dir = TARGET_DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("forge-build-test");
        std::fs::create_dir_all(&dir).expect("create generated target dir");
        dir
    });
    ONCE.call_once(|| std::env::set_var("CARGO_TARGET_DIR", dir));
    dir.clone()
}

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

fn process_gone(pid: u32) {
    wait_for("process gone", || {
        (unsafe { libc::kill(pid as libc::pid_t, 0) }) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    });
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

fn signal(pid: u32, sig: libc::c_int) {
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    assert_eq!(rc, 0, "kill({pid}, {sig}) failed");
}

fn mkfifo(path: &Path) {
    let made = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo failed");
}

fn write_config(dir: &Path) {
    let storage = dir.join("storage");
    std::fs::write(
        dir.join("forge.config.toml"),
        format!(
            "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"{}\"\n",
            storage.display()
        ),
    )
    .expect("write config");
}

const HANGING_SOURCE: &str = r#"fn main
  say "before"
  bg_path = env.get("FORGE_TEST_BG", "")
  fg_path = env.get("FORGE_TEST_FG", "")
  handle = command "echo $$ > {bg_path}; exec sleep 60" background true timeout 120s
  wait = command "echo $$ > {fg_path}; exec sleep 60" timeout 120s
  say "after"
"#;

const LIFECYCLE_SOURCE: &str = r#"fn main
  mode = env.get("FORGE_TEST_MODE", "normal")
  pid_path = env.get("FORGE_TEST_BG", "")
  handle = command "echo $$ > {pid_path}; exec sleep 60" background true timeout 120s
  wait = command "while [ ! -s {pid_path} ]; do sleep 0.01; done" timeout 10s
  if mode == "error"
      oops = 1 / 0
      say oops
  if mode == "exit"
      proc.exit(3)
  say "done"
"#;

const HOLDER_SESSION: &str = r#"perl -MPOSIX=setsid -e 'POSIX::setsid() != -1 or die q(setsid failed); open(my $m, q(>), $ARGV[0]) or die; print $m $$; close $m; sleep 60' "#;

fn hanging_stop_source() -> String {
    format!(
        r#"fn main
  say "before"
  pid_path = env.get("FORGE_TEST_BG", "")
  holder_path = env.get("FORGE_TEST_HOLDER", "")
  handle = command "{holder}{{holder_path}} & echo $$ > {{pid_path}}; wait" background true timeout 120s
  wait = command "exec sleep 60" timeout 120s
  say "after"
"#,
        holder = HOLDER_SESSION
    )
}

const AGENT_SOURCE: &str = r#"agent sayer
  on go
    bg_path = env.get("FORGE_TEST_BG", "")
    fg_path = env.get("FORGE_TEST_FG", "")
    say "handler before"
    handle = command "echo $$ > {bg_path}; exec sleep 60" background true timeout 120s
    wait = command "echo $$ > {fg_path}; exec sleep 60" timeout 120s
    say "handler after"
  on calm
    bg_path = env.get("FORGE_TEST_BG", "")
    say "calm before"
    handle = command "echo $$ > {bg_path}; exec sleep 60" background true timeout 120s
    wait = command "while [ ! -s {bg_path} ]; do sleep 0.01; done" timeout 10s
    say "calm after"
  on finish
    retire
  on boom
    bg_path = env.get("FORGE_TEST_BG", "")
    say "boom before"
    handle = command "echo $$ > {bg_path}; exec sleep 60" background true timeout 120s
    wait = command "while [ ! -s {bg_path} ]; do sleep 0.01; done" timeout 10s
    oops = 1 / 0
    say oops
  on bye
    bg_path = env.get("FORGE_TEST_BG", "")
    handle = command "echo $$ > {bg_path}; exec sleep 60" background true timeout 120s
    wait = command "while [ ! -s {bg_path} ]; do sleep 0.01; done" timeout 10s
    proc.exit(3)
  on readline
    ready_path = env.get("FORGE_TEST_READY", "")
    got_path = env.get("FORGE_TEST_GOT", "")
    handle = command "printf ready > {ready_path}; IFS= read -r line; printf %s $line > {got_path}" background true timeout 10s
    wait = command "while [ ! -s {got_path} ]; do sleep 0.01; done" timeout 10s
  on secret
    say "SECRET EVENT"
"#;

#[derive(Clone, Copy, Debug)]
enum Program {
    Hanging,
    Computing,
    Lifecycle,
    HangingStop,
    Agent,
}

impl Program {
    fn name(self) -> &'static str {
        match self {
            Self::Hanging => "gensighang",
            Self::Computing => "gensigcompute",
            Self::Lifecycle => "gensiglife",
            Self::HangingStop => "gensighangstop",
            Self::Agent => "gensigagent",
        }
    }

    fn entry(self) -> &'static str {
        match self {
            Self::Agent => "agent.forge",
            _ => "main.forge",
        }
    }

    fn source(self) -> String {
        match self {
            Self::Hanging => HANGING_SOURCE.to_string(),
            Self::Computing => {
                let items = vec!["1"; 1500].join(", ");
                format!(
                    "#! boundary: server\n\npure rounds\n  needs items: Number[]\n  gives Number\n  do\n    n = 0\n    for a in items\n      for b in items\n        n = n + 1\n    give n\n\nfn main\n  marker = env.get(\"FORGE_TEST_MARKER\", \"\")\n  r = file.write(\"{{marker}}\", \"started\")\n  items = [{items}]\n  n = rounds(items)\n  say \"after\"\n"
                )
            }
            Self::Lifecycle => LIFECYCLE_SOURCE.to_string(),
            Self::HangingStop => hanging_stop_source(),
            Self::Agent => AGENT_SOURCE.to_string(),
        }
    }

    fn binary(self) -> PathBuf {
        static BUILD_LOCK: Mutex<()> = Mutex::new(());
        static HANGING: OnceLock<PathBuf> = OnceLock::new();
        static COMPUTING: OnceLock<PathBuf> = OnceLock::new();
        static LIFECYCLE: OnceLock<PathBuf> = OnceLock::new();
        static HANGING_STOP: OnceLock<PathBuf> = OnceLock::new();
        static AGENT: OnceLock<PathBuf> = OnceLock::new();
        let cell = match self {
            Self::Hanging => &HANGING,
            Self::Computing => &COMPUTING,
            Self::Lifecycle => &LIFECYCLE,
            Self::HangingStop => &HANGING_STOP,
            Self::Agent => &AGENT,
        };
        cell.get_or_init(|| {
            let _guard = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().expect("tempdir for generated program");
            std::fs::write(dir.path().join(self.entry()), self.source())
                .expect("write generated source");
            std::fs::write(
                dir.path().join("forge.project.toml"),
                format!(
                    "[project]\nname = \"{}\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"{}\"\n",
                    self.name(),
                    self.entry()
                ),
            )
            .expect("write generated manifest");
            let manifest = ProjectManifest::load(&dir.path().join("forge.project.toml"))
                .expect("load generated manifest");
            let target_dir = cargo_target_dir();
            BuildPipeline::new(manifest, dir.path().to_path_buf())
                .release(false)
                .output_dir(Some(target_dir.join("generated-signal-bins")))
                .build()
                .expect("build generated program")
                .binary_path
        })
        .clone()
    }
}

fn program_command(binary: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .current_dir(dir)
        .env("HOME", dir)
        .env("FORGE_CONFIG", dir.join("forge.config.toml"))
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT")
        .env_remove("FORGE_BUDGET")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY");
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    cmd
}

struct GenProcess {
    child: Child,
    reaped: bool,
}

impl GenProcess {
    fn spawn(mut cmd: Command, stdin_piped: bool) -> Self {
        if stdin_piped {
            cmd.stdin(Stdio::piped());
        }
        let child = cmd.spawn().expect("spawn generated program");
        Self {
            child,
            reaped: false,
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn signal(&self, sig: libc::c_int) {
        signal(self.id(), sig);
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("try_wait")
    }

    fn collect_within(&mut self, limit: Duration) -> (ExitStatus, String, String) {
        let start = Instant::now();
        while self.try_wait().is_none() {
            if start.elapsed() >= limit {
                unsafe {
                    libc::kill(-(self.id() as i32), libc::SIGKILL);
                }
                let (status, stdout, stderr) = collect_child(&mut self.child);
                self.reaped = true;
                panic!(
                    "program did not exit within {limit:?} ({status:?}): stdout:\n{stdout}\nstderr:\n{stderr}"
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let collected = collect_child(&mut self.child);
        self.reaped = true;
        collected
    }

    fn wait_exit_within(&mut self, limit: Duration) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.try_wait() {
                self.reaped = true;
                return status;
            }
            if start.elapsed() >= limit {
                unsafe {
                    libc::kill(-(self.id() as i32), libc::SIGKILL);
                }
                let (status, stdout, stderr) = collect_child(&mut self.child);
                self.reaped = true;
                panic!(
                    "program did not exit within {limit:?} ({status:?}): stdout:\n{stdout}\nstderr:\n{stderr}"
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for GenProcess {
    fn drop(&mut self) {
        if !self.reaped {
            let pid = self.id() as i32;
            if pid > 0 {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn collect_child(child: &mut Child) -> (ExitStatus, String, String) {
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    let status = child.wait().expect("wait");
    (status, stdout, stderr)
}

fn expected_interrupted(name: &str, sig: libc::c_int) -> String {
    let sig_name = if sig == libc::SIGINT {
        "SIGINT"
    } else {
        "SIGTERM"
    };
    format!("interrupted by {sig_name}: {name} stopped")
}

fn assert_interrupted_stderr(stderr: &str, name: &str, sig: libc::c_int) {
    let expected = expected_interrupted(name, sig);
    assert!(
        stderr.lines().any(|line| line == expected),
        "missing interrupted line '{expected}': {stderr:?}"
    );
    assert!(
        stderr.trim_end().lines().count() == 1,
        "signal path must print one stderr line: {stderr:?}"
    );
}

#[test]
fn executable_stops_foreground_and_background_commands_on_each_signal() {
    cargo_target_dir();
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let bg_path = dir.path().join("bg.pid");
        let fg_path = dir.path().join("fg.pid");
        let mut cmd = program_command(&Program::Hanging.binary(), dir.path(), &[]);
        cmd.env("FORGE_TEST_BG", &bg_path)
            .env("FORGE_TEST_FG", &fg_path);
        let mut child = GenProcess::spawn(cmd, false);

        let bg = wait_pid_file(&bg_path);
        let fg = wait_pid_file(&fg_path);
        let start = Instant::now();
        child.signal(sig);
        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(code), "stderr: {stderr}");
        assert!(
            start.elapsed() < STOP_LIMIT + TIMING_MARGIN,
            "signal stop took {:?}",
            start.elapsed()
        );
        process_gone(bg);
        process_gone(fg);
        assert_interrupted_stderr(&stderr, Program::Hanging.name(), sig);
        assert!(stdout.contains("before"), "stdout: {stdout}");
        assert!(
            !stdout.contains("after"),
            "program ran past the signal: {stdout}"
        );
    }
}

#[test]
fn computing_fn_main_stops_on_each_signal() {
    cargo_target_dir();
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let marker = dir.path().join("started");
        let mut cmd = program_command(&Program::Computing.binary(), dir.path(), &[]);
        cmd.env("FORGE_TEST_MARKER", &marker);
        let mut child = GenProcess::spawn(cmd, false);
        wait_for("compute marker", || marker.exists());

        let start = Instant::now();
        child.signal(sig);
        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(code), "stderr: {stderr}");
        assert!(
            start.elapsed() < STOP_LIMIT + TIMING_MARGIN,
            "compute stop took {:?}",
            start.elapsed()
        );
        assert_interrupted_stderr(&stderr, Program::Computing.name(), sig);
        assert!(
            !stdout.contains("after"),
            "program ran past the signal: {stdout}"
        );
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
fn second_signal_while_stop_hangs_exits_at_once() {
    cargo_target_dir();
    for (first, first_code, second, code) in [
        (libc::SIGINT, 130, libc::SIGTERM, 143),
        (libc::SIGTERM, 143, libc::SIGINT, 130),
    ] {
        until_second_signal_hits(first_code, code, || second_signal_case(first, second));
    }
}

fn second_signal_case(first: libc::c_int, second: libc::c_int) -> Option<i32> {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    let bg_path = dir.path().join("bg.pid");
    let holder_path = dir.path().join("holder.pid");
    let mut cmd = program_command(&Program::HangingStop.binary(), dir.path(), &[]);
    cmd.env("FORGE_TEST_BG", &bg_path)
        .env("FORGE_TEST_HOLDER", &holder_path);
    let mut child = GenProcess::spawn(cmd, false);
    let bg = wait_pid_file(&bg_path);
    let holder = HolderGuard::new(wait_pid_file(&holder_path));

    child.signal(first);
    process_gone(bg);
    let second_start = Instant::now();
    child.signal(second);
    let (status, _stdout, stderr) = child.collect_within(LIMIT);
    assert!(
        second_start.elapsed() < STOP_LIMIT - TIMING_MARGIN,
        "second signal took {:?}",
        second_start.elapsed()
    );
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    holder.finish();
    status.code()
}

#[test]
fn signal_during_setup_ends_before_work_starts() {
    cargo_target_dir();
    for (program, args) in [
        (Program::Hanging, Vec::<&str>::new()),
        (Program::Agent, vec!["go"]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("forge.config.toml");
        mkfifo(&config);
        let cmd = program_command(&program.binary(), dir.path(), &args);
        let mut child = GenProcess::spawn(cmd, false);

        let (tx, rx) = mpsc::channel();
        let config_path = config.clone();
        std::thread::spawn(move || {
            let _ = tx.send(std::fs::OpenOptions::new().write(true).open(&config_path));
        });
        let mut writer = rx
            .recv_timeout(LIMIT)
            .expect("child opened config FIFO")
            .expect("open config FIFO for writing");
        child.signal(libc::SIGINT);
        std::thread::sleep(Duration::from_secs(1));
        let _ = writer.write_all(
            b"[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"storage\"\n",
        );
        drop(writer);

        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(130), "stderr: {stderr}");
        assert_interrupted_stderr(&stderr, program.name(), libc::SIGINT);
        assert!(
            !stdout.contains("before") && !stdout.contains("handler before"),
            "work ran after a setup signal: {stdout}"
        );
    }
}

#[test]
fn executable_background_command_ends_after_normal_error_and_exit() {
    cargo_target_dir();
    for (mode, code, expect_done, expect_error) in [
        ("normal", 0, true, false),
        ("error", 1, false, true),
        ("exit", 3, false, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let bg_path = dir.path().join("bg.pid");
        let mut cmd = program_command(&Program::Lifecycle.binary(), dir.path(), &[]);
        cmd.env("FORGE_TEST_MODE", mode)
            .env("FORGE_TEST_BG", &bg_path);
        let mut child = GenProcess::spawn(cmd, false);
        let bg = wait_pid_file(&bg_path);

        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(code), "mode {mode}: stderr: {stderr}");
        process_gone(bg);
        assert_eq!(
            stdout.contains("done"),
            expect_done,
            "mode {mode}: {stdout}"
        );
        assert_eq!(
            stderr.contains("runtime error:"),
            expect_error,
            "mode {mode}: {stderr}"
        );
        assert!(
            !stderr.contains("interrupted by"),
            "mode {mode} must not report interrupted: {stderr}"
        );
    }
}

#[test]
fn executable_closed_stdout_and_stderr_do_not_panic_on_signal() {
    cargo_target_dir();
    for close_stderr in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let bg_path = dir.path().join("bg.pid");
        let fg_path = dir.path().join("fg.pid");
        let mut cmd = program_command(&Program::Hanging.binary(), dir.path(), &[]);
        cmd.env("FORGE_TEST_BG", &bg_path)
            .env("FORGE_TEST_FG", &fg_path);
        let mut child = GenProcess::spawn(cmd, false);
        let bg = wait_pid_file(&bg_path);
        let fg = wait_pid_file(&fg_path);

        drop(child.child.stdout.take().expect("stdout"));
        if close_stderr {
            drop(child.child.stderr.take().expect("stderr"));
        }
        child.signal(libc::SIGINT);
        let status = child.wait_exit_within(LIMIT);
        assert_eq!(
            status.code(),
            Some(130),
            "close_stderr={close_stderr}: closed output panicked the stop"
        );
        process_gone(bg);
        process_gone(fg);
    }
}

#[test]
fn agent_command_stops_commands_and_reports_each_signal() {
    cargo_target_dir();
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let bg_path = dir.path().join("bg.pid");
        let fg_path = dir.path().join("fg.pid");
        let mut cmd = program_command(&Program::Agent.binary(), dir.path(), &["go"]);
        cmd.env("FORGE_TEST_BG", &bg_path)
            .env("FORGE_TEST_FG", &fg_path);
        let mut child = GenProcess::spawn(cmd, false);

        let bg = wait_pid_file(&bg_path);
        let fg = wait_pid_file(&fg_path);
        let start = Instant::now();
        child.signal(sig);
        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(code), "stderr: {stderr}");
        assert!(
            start.elapsed() < STOP_LIMIT + TIMING_MARGIN,
            "agent stop took {:?}",
            start.elapsed()
        );
        process_gone(bg);
        process_gone(fg);
        assert_interrupted_stderr(&stderr, Program::Agent.name(), sig);
        assert!(stdout.contains("handler before"), "stdout: {stdout}");
        assert!(
            !stdout.contains("handler after"),
            "handler ran past the signal: {stdout}"
        );
    }
}

#[test]
fn agent_command_ends_background_command_after_normal_error_and_exit() {
    cargo_target_dir();
    for (event, code, stdout_needle) in [
        ("calm", 0, Some("calm after")),
        ("boom", 1, Some("boom before")),
        ("bye", 3, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let bg_path = dir.path().join("bg.pid");
        let mut cmd = program_command(&Program::Agent.binary(), dir.path(), &[event]);
        cmd.env("FORGE_TEST_BG", &bg_path);
        let mut child = GenProcess::spawn(cmd, false);
        let bg = wait_pid_file(&bg_path);

        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(code), "event {event}: stderr: {stderr}");
        process_gone(bg);
        if let Some(needle) = stdout_needle {
            assert!(stdout.contains(needle), "event {event}: {stdout}");
        }
        if event == "boom" {
            assert!(stderr.contains("error:"), "boom error: {stderr}");
        }
        assert!(
            !stderr.contains("interrupted by"),
            "event {event}: {stderr}"
        );
    }
}

#[test]
fn agent_server_command_stops_on_each_signal() {
    cargo_target_dir();
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(listener.accept());
        });
        let url = format!("http://127.0.0.1:{port}");
        let cmd = program_command(
            &Program::Agent.binary(),
            dir.path(),
            &["--server", &url, "go"],
        );
        let mut child = GenProcess::spawn(cmd, false);
        let connection = rx
            .recv_timeout(LIMIT)
            .expect("agent connected to server")
            .expect("accept agent connection");

        child.signal(sig);
        let (status, _stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(status.code(), Some(code), "stderr: {stderr}");
        assert_interrupted_stderr(&stderr, Program::Agent.name(), sig);
        drop(connection);
    }
}

#[test]
fn agent_repl_waiting_for_input_stops_on_each_signal() {
    cargo_target_dir();
    for (sig, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let cmd = program_command(&Program::Agent.binary(), dir.path(), &["repl"]);
        let mut child = GenProcess::spawn(cmd, true);
        let seen = Arc::new(Mutex::new(String::new()));
        let mut stdout = child.child.stdout.take().expect("stdout");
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
        wait_for("repl prompt", || seen.lock().unwrap().contains("> "));

        let start = Instant::now();
        child.signal(sig);
        let status = child.wait_exit_within(LIMIT);
        assert_eq!(status.code(), Some(code));
        assert!(
            start.elapsed() < STOP_LIMIT + TIMING_MARGIN,
            "repl stop took {:?}",
            start.elapsed()
        );
        let mut stderr = String::new();
        child
            .child
            .stderr
            .take()
            .expect("stderr")
            .read_to_string(&mut stderr)
            .unwrap();
        assert_interrupted_stderr(&stderr, Program::Agent.name(), sig);
    }
}

#[test]
fn agent_repl_keeps_quit_eof_retire_and_exit_codes() {
    cargo_target_dir();
    for (input, expected_code, expected_stdout) in [
        ("quit\n", 0, "> "),
        ("finish\n", 0, "> "),
        ("bye\n", 3, "> "),
        ("", 0, "> "),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let cmd = program_command(&Program::Agent.binary(), dir.path(), &["repl"]);
        let mut child = GenProcess::spawn(cmd, true);
        if !input.is_empty() {
            child
                .child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(input.as_bytes())
                .unwrap();
        }
        drop(child.child.stdin.take());
        let (status, stdout, stderr) = child.collect_within(LIMIT);
        assert_eq!(
            status.code(),
            Some(expected_code),
            "input {input:?}: stdout: {stdout} stderr: {stderr}"
        );
        assert!(
            stdout.contains(expected_stdout),
            "input {input:?}: {stdout}"
        );
        assert!(
            !stderr.contains("interrupted by"),
            "input {input:?}: {stderr}"
        );
    }
}

#[test]
fn agent_repl_handler_command_reads_stdin_before_next_event() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    let ready = dir.path().join("ready");
    let got = dir.path().join("got");
    let mut cmd = program_command(&Program::Agent.binary(), dir.path(), &["repl"]);
    cmd.env("FORGE_TEST_READY", &ready)
        .env("FORGE_TEST_GOT", &got);
    let mut child = GenProcess::spawn(cmd, true);
    let mut stdin = child.child.stdin.take().expect("stdin");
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
    let (status, stdout, stderr) = child.collect_within(LIMIT);
    assert_eq!(status.code(), Some(0), "stdout: {stdout} stderr: {stderr}");
    assert!(
        !stdout.contains("SECRET EVENT"),
        "the command line was dispatched as an event: {stdout}"
    );
}

#[test]
fn agent_repl_invalid_utf8_input_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    let cmd = program_command(&Program::Agent.binary(), dir.path(), &["repl"]);
    let mut child = GenProcess::spawn(cmd, true);
    child
        .child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(&[0xff, b'\n'])
        .unwrap();
    drop(child.child.stdin.take());
    let (status, stdout, stderr) = child.collect_within(LIMIT);
    assert_eq!(status.code(), Some(1), "stdout: {stdout} stderr: {stderr}");
    assert!(
        stderr.contains("stream did not contain valid UTF-8"),
        "missing read error: {stderr:?}"
    );
}
