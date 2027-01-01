//! Server shutdown tests for #643 slice 3: real processes and signals.

use std::sync::Arc;

use forge::config::ForgeConfig;
use forge::llm::registry::ProviderRegistry;
use forge::runtime::executor::TaskExecutor;
use forge::runtime::http_server::ForgeServer;
use forge::runtime::task_owner::RunOwner;

fn in_process_server_with_owner(source: &str, owner: &RunOwner) -> ForgeServer {
    let program = forge::parser::parse(source).expect("parse test program");
    let config = ForgeConfig::default_mock_config();
    let providers =
        Arc::new(ProviderRegistry::from_config(config).expect("mock provider registry"));
    ForgeServer::new(
        TaskExecutor::new(program, providers, None).with_run_owner(owner.clone()),
        None,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sealed_server_owner_refuses_endpoint_work_with_503() {
    let owner = RunOwner::new();
    let server = in_process_server_with_owner(
        "#! boundary: server\n\nendpoint health() -> Text\n  give \"ok\"\n",
        &owner,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let port = listener.local_addr().expect("listener addr").port();
    let task = tokio::spawn(async move {
        let _ = server.run_on_listener(listener).await;
    });

    let url = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(response) = client.get(format!("{url}/health")).send().await {
                if response.status() == 200 {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    ready.expect("server did not become ready");

    owner.seal();
    let response = client
        .get(format!("{url}/health"))
        .send()
        .await
        .expect("request to sealed server");
    assert_eq!(
        response.status(),
        503,
        "endpoint work after the owner is sealed must be refused"
    );
    task.abort();
}

#[cfg(unix)]
mod signal_tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::{mpsc, Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use forge::build::BuildPipeline;
    use forge::cli_signal::STOP_LIMIT;
    use forge::manifest::ProjectManifest;

    const LIMIT: Duration = Duration::from_secs(20);
    /// Process servers pick a port, then the child binds it. Serializing
    /// process-server tests closes the gap between `free_port` and bind.
    static SERVER_LOCK: Mutex<()> = Mutex::new(());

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

    fn signal(pid: u32, sig: libc::c_int) {
        let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
        assert_eq!(rc, 0, "kill({pid}, {sig}) failed");
    }

    fn hmac_hex(secret: &str, body: &[u8]) -> String {
        use hmac::{Hmac, KeyInit, Mac};
        use sha2::Sha256;
        let mut mac: Hmac<Sha256> = Hmac::new_from_slice(secret.as_bytes()).expect("hmac key");
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    fn free_port() -> u16 {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind probe");
        listener.local_addr().unwrap().port()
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

    fn write_program(dir: &Path, source: &str) {
        std::fs::write(dir.join("server.forge"), source).expect("write server program");
    }

    const PANIC_SOURCE: &str = r#"#! boundary: server

agent worker
  timer never: 999999999999999999d
  on start
    say "started"

system panic_sys
  use
    w: worker

endpoint health() -> Text
  give "ok"
"#;

    #[derive(Clone, Copy)]
    enum GeneratedKind {
        Health,
        Panic,
    }

    impl GeneratedKind {
        fn source(self) -> &'static str {
            match self {
                Self::Health => health_source(),
                Self::Panic => PANIC_SOURCE,
            }
        }

        fn name(self) -> &'static str {
            match self {
                Self::Health => "signalhealth",
                Self::Panic => "signalpanic",
            }
        }

        fn binary(self) -> PathBuf {
            static BUILD_LOCK: Mutex<()> = Mutex::new(());
            static HEALTH: OnceLock<PathBuf> = OnceLock::new();
            static PANIC: OnceLock<PathBuf> = OnceLock::new();
            let cell = match self {
                Self::Health => &HEALTH,
                Self::Panic => &PANIC,
            };
            cell.get_or_init(|| {
                let _guard = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let dir = tempfile::tempdir().expect("tempdir for generated server");
                std::fs::write(dir.path().join("server.forge"), self.source())
                    .expect("write generated source");
                std::fs::write(
                    dir.path().join("forge.project.toml"),
                    format!(
                        "[project]\nname = \"{}\"\nversion = \"0.1.0\"\n\n[build]\nentry = \"server.forge\"\n",
                        self.name()
                    ),
                )
                .expect("write generated manifest");
                let manifest = ProjectManifest::load(&dir.path().join("forge.project.toml"))
                    .expect("load generated manifest");
                let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("target")
                    .join("forge-build-test");
                std::fs::create_dir_all(&target_dir).expect("create generated target dir");
                std::env::set_var("CARGO_TARGET_DIR", &target_dir);
                BuildPipeline::new(manifest, dir.path().to_path_buf())
                    .release(false)
                    .output_dir(Some(target_dir.join("server-signal-bins")))
                    .build()
                    .expect("build generated server")
                    .binary_path
            })
            .clone()
        }
    }

    #[derive(Clone, Copy)]
    enum ServerKind {
        ForgeServe,
        Generated(GeneratedKind),
    }

    impl ServerKind {
        fn spawn(self, dir: &Path, port: u16) -> ServeProcess {
            match self {
                Self::ForgeServe => ServeProcess::spawn(dir, port),
                Self::Generated(kind) => {
                    ServeProcess::spawn_command(generated_command(&kind.binary(), dir, port))
                }
            }
        }
    }

    /// Read stdout until the listening line, then close stdout's read end.
    fn close_stdout_after_listening_line(server: &mut ServeProcess) -> String {
        use std::io::{BufRead, BufReader};

        let stdout = server.child.stdout.take().expect("server stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(Ok(line)) = lines.next() {
                if line.starts_with("Listening on") {
                    drop(lines);
                    let _ = tx.send(line);
                    return;
                }
            }
            let _ = tx.send(String::new());
        });
        let line = rx
            .recv_timeout(LIMIT)
            .expect("server did not print Listening on");
        assert!(
            line.starts_with("Listening on"),
            "server stdout ended before Listening on"
        );
        line
    }

    /// Drain stderr on a thread and return lines as they arrive.
    fn take_stderr_lines(server: &mut ServeProcess) -> mpsc::Receiver<String> {
        use std::io::{BufRead, BufReader};

        let stderr = server.child.stderr.take().expect("server stderr");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stderr).lines();
            while let Some(Ok(line)) = lines.next() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        rx
    }

    fn wait_channel_line(rx: &mpsc::Receiver<String>, needle: &str, seen: &mut String) {
        let start = Instant::now();
        loop {
            let remaining = LIMIT.saturating_sub(start.elapsed());
            match rx.recv_timeout(remaining) {
                Ok(line) => {
                    seen.push_str(&line);
                    seen.push('\n');
                    if line.contains(needle) {
                        return;
                    }
                }
                Err(e) => panic!("stderr ended before '{needle}' ({e}); seen:\n{seen}"),
            }
        }
    }

    fn drain_channel_lines(rx: &mpsc::Receiver<String>, seen: &mut String) {
        let start = Instant::now();
        loop {
            let remaining = LIMIT.saturating_sub(start.elapsed());
            match rx.recv_timeout(remaining) {
                Ok(line) => {
                    seen.push_str(&line);
                    seen.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("stderr did not close; seen:\n{seen}")
                }
            }
        }
    }

    fn base_command(dir: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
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

    fn serve_command(dir: &Path, port: u16) -> Command {
        let mut cmd = base_command(dir);
        cmd.arg("serve")
            .arg("server.forge")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string());
        cmd
    }

    fn generated_command(binary: &Path, dir: &Path, port: u16) -> Command {
        let mut cmd = Command::new(binary);
        cmd.args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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

    struct ServeProcess {
        child: Child,
        _server_lock: MutexGuard<'static, ()>,
    }

    impl ServeProcess {
        fn spawn_command(mut cmd: Command) -> Self {
            let _server_lock = SERVER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let child = cmd.spawn().expect("spawn server");
            Self {
                child,
                _server_lock,
            }
        }

        fn spawn(dir: &Path, port: u16) -> Self {
            Self::spawn_command(serve_command(dir, port))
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
                        libc::kill(-(self.child.id() as i32), libc::SIGKILL);
                    }
                    let (status, stdout, stderr) = collect_child(&mut self.child);
                    panic!(
                        "server did not exit within {limit:?} ({status:?}): stdout:\n{stdout}\nstderr:\n{stderr}"
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            collect_child(&mut self.child)
        }

        fn wait_exit_within(&mut self, limit: Duration) -> ExitStatus {
            let start = Instant::now();
            loop {
                if let Some(status) = self.try_wait() {
                    return status;
                }
                if start.elapsed() >= limit {
                    unsafe {
                        libc::kill(-(self.child.id() as i32), libc::SIGKILL);
                    }
                    let (status, stdout, stderr) = collect_child(&mut self.child);
                    panic!(
                        "server did not exit within {limit:?} ({status:?}): stdout:\n{stdout}\nstderr:\n{stderr}"
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for ServeProcess {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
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

    fn raw_request(port: u16, request: &[u8]) -> std::io::Result<Vec<u8>> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
        stream.set_read_timeout(Some(LIMIT))?;
        stream.set_write_timeout(Some(LIMIT))?;
        stream.write_all(request)?;
        let mut out = Vec::new();
        stream.read_to_end(&mut out)?;
        Ok(out)
    }

    fn http_get(port: u16, path: &str) -> std::io::Result<String> {
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        raw_request(port, request.as_bytes())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn wait_ready(server: &mut ServeProcess, port: u16) {
        let start = Instant::now();
        loop {
            if let Some(_status) = server.try_wait() {
                // The child has already exited, so collecting its output
                // does not wait on a live server; report it with stderr.
                let (status, stdout, stderr) = collect_child(&mut server.child);
                panic!(
                    "server exited before answering an HTTP request on port {port}: {status:?}; stdout:\n{stdout}\nstderr:\n{stderr}"
                );
            }
            if let Ok(response) = http_get(port, "/health") {
                if response.starts_with("HTTP/1.1 200") {
                    return;
                }
            }
            assert!(
                start.elapsed() < LIMIT,
                "timed out waiting for server on port {port} to answer an HTTP request"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn last_line(stdout: &str) -> Option<&str> {
        stdout.trim_end().lines().last()
    }

    fn body(response: &str) -> &str {
        response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap_or("")
    }

    fn assert_clean_stop(status: ExitStatus, stdout: &str, stderr: &str) {
        assert_eq!(
            status.code(),
            Some(0),
            "stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            last_line(stdout),
            Some("Server stopped."),
            "stdout:\n{stdout}"
        );
    }

    fn health_source() -> &'static str {
        "#! boundary: server\n\nendpoint health() -> Text\n  give \"ok\"\n"
    }

    #[test]
    fn idle_server_sigint_and_sigterm_stop_cleanly() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            write_program(dir.path(), health_source());
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);
            let start = Instant::now();
            server.signal(sig);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert_clean_stop(status, &stdout, &stderr);
            assert!(
                start.elapsed() < STOP_LIMIT,
                "idle stop took {:?}",
                start.elapsed()
            );
        }
    }

    #[test]
    fn open_event_stream_ends_at_once_and_server_stops() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            write_program(dir.path(), health_source());
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);

            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let mut stream =
                TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect SSE");
            stream.set_read_timeout(Some(LIMIT)).unwrap();
            stream
                .write_all(
                    b"GET /__forge/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\r\n",
                )
                .unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 512];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).expect("read SSE headers");
                assert!(n > 0, "SSE stream closed before headers");
                seen.extend_from_slice(&buf[..n]);
            }
            assert!(
                String::from_utf8_lossy(&seen).contains("text/event-stream"),
                "SSE headers: {}",
                String::from_utf8_lossy(&seen)
            );

            let start = Instant::now();
            server.signal(sig);
            let mut eof = false;
            while !eof {
                match stream.read(&mut buf) {
                    Ok(0) => eof = true,
                    Ok(_) => {}
                    Err(e) => panic!("SSE stream did not end cleanly: {e}"),
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "SSE stream took {:?} to end after the signal",
                start.elapsed()
            );
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert_clean_stop(status, &stdout, &stderr);
        }
    }

    #[test]
    fn request_ending_within_drain_completes_200() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            let marker = dir.path().join("started");
            write_program(
                dir.path(),
                &format!(
                    "#! boundary: server\n\nendpoint slow() -> Text\n  r = file.write(\"{}\", \"started\")\n  out = command \"sleep 0.4\" timeout 5s\n  give \"ok\"\n\nendpoint health() -> Text\n  give \"ok\"\n",
                    marker.display()
                ),
            );
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);

            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(http_get(port, "/slow"));
            });
            wait_for("request marker", || marker.exists());
            server.signal(sig);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            let response = rx
                .recv_timeout(LIMIT)
                .expect("client result")
                .expect("request completes");
            assert_clean_stop(status, &stdout, &stderr);
            assert!(
                response.starts_with("HTTP/1.1 200"),
                "request would have ended within the drain: {response}"
            );
            assert_eq!(body(&response), "ok", "{response}");
        }
    }

    #[test]
    fn slow_command_request_stops_within_limit_and_never_answers_200() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            let pid_file = dir.path().join("command.pid");
            write_program(
                dir.path(),
                &format!(
                    "#! boundary: server\n\nendpoint slow() -> Text\n  out = command \"echo $$ > {}; exec sleep 60\" timeout 120s\n  give \"ok\"\n\nendpoint health() -> Text\n  give \"ok\"\n",
                    pid_file.display()
                ),
            );
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);

            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(http_get(port, "/slow"));
            });
            let command_pid = wait_pid_file(&pid_file);
            let start = Instant::now();
            server.signal(sig);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert!(
                start.elapsed() < STOP_LIMIT,
                "slow request stop took {:?}",
                start.elapsed()
            );
            assert_clean_stop(status, &stdout, &stderr);
            process_gone(command_pid);
            match rx.recv_timeout(LIMIT).expect("client result") {
                Err(_) => {}
                Ok(response) => {
                    assert!(
                        !response.starts_with("HTTP/1.1 200"),
                        "must never send a truncated 200: {response}"
                    );
                    assert!(
                        response.is_empty() || response.starts_with("HTTP/1.1 503"),
                        "client must get an error or 503: {response}"
                    );
                }
            }
        }
    }

    #[test]
    fn system_agents_commands_wake_and_warden_stop_cleanly() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            let bg_pid = dir.path().join("bg.pid");
            let fg_pid = dir.path().join("fg.pid");
            let beat = dir.path().join("beat");
            write_program(
                dir.path(),
                &format!(
                    "#! boundary: server\n\nevent Beat\n  n: Number\n\nagent worker\n  on start\n    bg = command \"echo $$ > {bg}; sleep 60\" background true timeout 120s\n    fg = command \"echo $$ > {fg}; sleep 60\" timeout 120s\n\nagent ticker\n  schedule beat\n    when: every 1s\n    precision: high\n    mode: wake\n    emit: Beat\n  subscribe Beat\n  on Beat(n: Number)\n    r = file.write(\"{beat}\", \"beat\")\n\nwarden boss\n  manages [worker, ticker]\n  on crash: restart, self\n  on stuck: nudge, self\n  on hallucination: replace, downstream\n  on contradiction: escalate, self\n  on budget: downgrade, self\n  on timeout: restart, self\n  max_retries 3 per 60s then escalate\n\nsystem busy_sys\n  use\n    w: worker\n    t: ticker\n\nendpoint health() -> Text\n  give \"ok\"\n",
                    bg = bg_pid.display(),
                    fg = fg_pid.display(),
                    beat = beat.display(),
                ),
            );
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);
            let bg = wait_pid_file(&bg_pid);
            let fg = wait_pid_file(&fg_pid);
            wait_for("schedule fire", || beat.exists());

            let start = Instant::now();
            server.signal(sig);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert!(
                start.elapsed() < STOP_LIMIT,
                "system stop took {:?}",
                start.elapsed()
            );
            assert_clean_stop(status, &stdout, &stderr);
            assert!(
                !stderr.contains("still outstanding"),
                "system stop left work outstanding: {stderr}"
            );
            process_gone(bg);
            process_gone(fg);
        }
    }

    #[test]
    fn idle_system_after_agents_ended_sigint_and_sigterm_stop_cleanly() {
        const SOURCE: &str = r#"#! boundary: server

event Init
  n: Number

event Beat
  n: Number

agent worker
  schedule beat
    when: every 1h
    mode: wake
    emit: Beat
  subscribe Init
  on Init(n: Number)
    retire

agent starter
  on start
    emit Init(n: 1)

system idle_sys
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#;
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            write_program(dir.path(), SOURCE);
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);
            let stderr_lines = take_stderr_lines(&mut server);
            let mut stderr = String::new();
            wait_channel_line(&stderr_lines, "all agents exited", &mut stderr);

            let start = Instant::now();
            server.signal(sig);
            let (status, stdout, _) = server.collect_within(LIMIT);
            drain_channel_lines(&stderr_lines, &mut stderr);
            assert!(
                start.elapsed() < STOP_LIMIT,
                "idle system stop took {:?}",
                start.elapsed()
            );
            assert_clean_stop(status, &stdout, &stderr);
            assert!(
                !stderr.contains("still outstanding"),
                "idle system stop left work outstanding: {stderr}"
            );
            assert!(
                !stderr.contains("System runtime error"),
                "idle system stop reported an error: {stderr}"
            );
        }
    }

    #[test]
    fn woken_agent_after_idle_sigint_and_sigterm_stop_cleanly() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            let pid_file = dir.path().join("wake.pid");
            let source = format!(
                r#"#! boundary: server

event Init
  n: Number

event Flip
  n: Number

agent worker
  webhook flip
    mode: wake
    emit: Flip
  subscribe Init
  on Init(n: Number)
    retire
  on Flip(n: Number)
    out = command "echo $$ > {pid}; exec sleep 60" timeout 120s
    say out

agent starter
  on start
    emit Init(n: 1)

system wake_stop_sys
  use
    w: worker
    s: starter

endpoint health() -> Text
  give "ok"
"#,
                pid = pid_file.display()
            );
            write_program(dir.path(), &source);
            std::fs::create_dir_all(dir.path().join("storage")).unwrap();
            {
                let storage = forge::runtime::storage::ForgeStorage::open(
                    &dir.path().join("storage").join("store.redb"),
                )
                .expect("open wake storage");
                storage
                    .upsert_wake_secret("worker", "flip", "test-secret")
                    .expect("seed wake secret");
            }
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);
            let stderr_lines = take_stderr_lines(&mut server);
            let mut stderr = String::new();
            wait_channel_line(&stderr_lines, "all agents exited", &mut stderr);

            let body = br#"{"n":1}"#;
            let request = format!(
                "POST /wake/worker/flip HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nX-Hub-Signature-256: sha256={}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                hmac_hex("test-secret", body),
                body.len(),
                String::from_utf8_lossy(body)
            );
            let response = raw_request(port, request.as_bytes()).expect("send signed wake webhook");
            let response = String::from_utf8_lossy(&response);
            assert!(
                response.starts_with("HTTP/1.1 202"),
                "webhook wake was not accepted: {response}"
            );
            let command_pid = wait_pid_file(&pid_file);

            let start = Instant::now();
            server.signal(sig);
            let (status, stdout, _) = server.collect_within(LIMIT);
            drain_channel_lines(&stderr_lines, &mut stderr);
            assert!(
                start.elapsed() < STOP_LIMIT,
                "woken-agent stop took {:?}",
                start.elapsed()
            );
            assert_clean_stop(status, &stdout, &stderr);
            assert!(
                !stderr.contains("still outstanding"),
                "woken-agent stop left work outstanding: {stderr}"
            );
            assert!(
                !stderr.contains("System runtime error"),
                "woken-agent stop reported an error: {stderr}"
            );
            process_gone(command_pid);
        }
    }

    #[test]
    fn computing_endpoint_stops_cleanly() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            let marker = dir.path().join("started");
            let items = vec!["1"; 1000].join(", ");
            write_program(
                dir.path(),
                &format!(
                    "#! boundary: server\n\npure rounds\n  needs items: Number[]\n  gives Number\n  do\n    n = 0\n    for a in items\n      for b in items\n        n = n + 1\n    give n\n\nendpoint compute() -> Number\n  r = file.write(\"{}\", \"started\")\n  items = [{}]\n  give rounds(items)\n\nendpoint health() -> Text\n  give \"ok\"\n",
                    marker.display(),
                    items
                ),
            );
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);

            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(http_get(port, "/compute"));
            });
            wait_for("compute marker", || marker.exists());
            let start = Instant::now();
            server.signal(sig);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert!(
                start.elapsed() < STOP_LIMIT,
                "computing endpoint stop took {:?}",
                start.elapsed()
            );
            assert_clean_stop(status, &stdout, &stderr);
            let _ = rx.recv_timeout(LIMIT).expect("client result");
        }
    }

    fn mkfifo(path: &Path) {
        let made = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo failed");
    }

    #[test]
    fn second_signal_while_stop_hangs_exits_at_once() {
        for (first, second, code) in [
            (libc::SIGINT, libc::SIGTERM, 143),
            (libc::SIGTERM, libc::SIGINT, 130),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            let gate = dir.path().join("gate");
            mkfifo(&gate);
            write_program(
                dir.path(),
                &format!(
                    "#! boundary: server\n\nendpoint hold() -> Text\n  text = file.read(\"{}\")\n  give text\n\nendpoint health() -> Text\n  give \"ok\"\n",
                    gate.display()
                ),
            );
            let port = free_port();
            let mut server = ServeProcess::spawn(dir.path(), port);
            wait_ready(&mut server, port);

            let (client_tx, client_rx) = mpsc::channel();
            let client = std::thread::spawn(move || {
                let _ = client_tx.send(http_get(port, "/hold"));
            });
            let (open_tx, open_rx) = mpsc::channel();
            let gate_writer = gate.clone();
            std::thread::spawn(move || {
                let _ = open_tx.send(std::fs::OpenOptions::new().write(true).open(&gate_writer));
            });
            let writer = open_rx
                .recv_timeout(LIMIT)
                .expect("endpoint opened gate FIFO")
                .expect("open gate FIFO for writing");

            server.signal(first);
            std::thread::sleep(Duration::from_millis(1200));
            assert!(
                server.try_wait().is_none(),
                "server ended on the first signal while the stop was hanging"
            );
            let second_start = Instant::now();
            server.signal(second);
            let status = server.wait_exit_within(LIMIT);
            assert_eq!(status.code(), Some(code));
            assert!(
                second_start.elapsed() < Duration::from_secs(1),
                "second signal took {:?}",
                second_start.elapsed()
            );
            drop(writer);
            let _ = client_rx.recv_timeout(LIMIT);
            let _ = client.join();
        }
    }

    #[test]
    fn signal_during_setup_exits_before_server_accepts() {
        let dir = tempfile::tempdir().unwrap();
        write_program(dir.path(), health_source());
        let config = dir.path().join("forge.config.toml");
        mkfifo(&config);
        let port = free_port();
        let mut server = ServeProcess::spawn(dir.path(), port);

        let (tx, rx) = mpsc::channel();
        let config_path = config.clone();
        std::thread::spawn(move || {
            let _ = tx.send(std::fs::OpenOptions::new().write(true).open(&config_path));
        });
        let mut writer = rx
            .recv_timeout(LIMIT)
            .expect("child opened config FIFO")
            .expect("open config FIFO for writing");
        server.signal(libc::SIGINT);
        std::thread::sleep(Duration::from_millis(200));
        writer
            .write_all(
                b"[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"storage\"\n",
            )
            .unwrap();
        drop(writer);

        let (status, stdout, stderr) = server.collect_within(LIMIT);
        assert_clean_stop(status, &stdout, &stderr);
        assert!(
            !stdout.contains("Listening on"),
            "server accepted after a setup signal: {stdout}"
        );
        assert!(stderr.is_empty(), "stderr: {stderr}");
    }

    #[test]
    fn signal_during_setup_never_binds_for_forge_serve_and_generated_server() {
        for kind in [
            ServerKind::ForgeServe,
            ServerKind::Generated(GeneratedKind::Health),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_program(dir.path(), health_source());
            let config = dir.path().join("forge.config.toml");
            mkfifo(&config);
            let occupied = StdTcpListener::bind("127.0.0.1:0").expect("occupy port");
            let port = occupied.local_addr().unwrap().port();
            let mut server = kind.spawn(dir.path(), port);

            let (tx, rx) = mpsc::channel();
            let config_path = config.clone();
            std::thread::spawn(move || {
                let _ = tx.send(std::fs::OpenOptions::new().write(true).open(&config_path));
            });
            let mut writer = rx
                .recv_timeout(LIMIT)
                .expect("child opened config FIFO")
                .expect("open config FIFO for writing");
            server.signal(libc::SIGINT);
            std::thread::sleep(Duration::from_millis(200));
            writer
                .write_all(
                    b"[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\nmodel = \"mock-model\"\n\n[storage]\nroot = \"storage\"\n",
                )
                .unwrap();
            drop(writer);

            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert_clean_stop(status, &stdout, &stderr);
            assert!(
                !stdout.contains("Listening on"),
                "server bound after a setup signal: {stdout}"
            );
            assert!(
                !stderr.contains("panicked"),
                "setup signal panicked: {stderr}"
            );
            drop(occupied);
        }
    }

    #[test]
    fn closed_stdout_then_sigint_exits_0_for_forge_serve_and_generated_server() {
        for kind in [
            ServerKind::ForgeServe,
            ServerKind::Generated(GeneratedKind::Health),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            write_program(dir.path(), health_source());
            let port = free_port();
            let mut server = kind.spawn(dir.path(), port);
            let listening = close_stdout_after_listening_line(&mut server);
            assert!(listening.starts_with("Listening on"));

            server.signal(libc::SIGINT);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert_eq!(
                status.code(),
                Some(0),
                "closed stdout must not panic the stop; stdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                !stderr.contains("panicked") && !stderr.contains("failed printing"),
                "closed stdout panicked: {stderr}"
            );
        }
    }

    #[test]
    fn system_task_panic_during_stop_exits_1_for_forge_serve_and_generated_server() {
        for kind in [
            ServerKind::ForgeServe,
            ServerKind::Generated(GeneratedKind::Panic),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path());
            write_program(dir.path(), PANIC_SOURCE);
            let port = free_port();
            let mut server = kind.spawn(dir.path(), port);
            let stderr_lines = take_stderr_lines(&mut server);
            let mut stderr = String::new();
            wait_channel_line(&stderr_lines, "panicked", &mut stderr);

            server.signal(libc::SIGINT);
            let (status, stdout, _) = server.collect_within(LIMIT);
            drain_channel_lines(&stderr_lines, &mut stderr);
            assert_eq!(
                status.code(),
                Some(1),
                "system panic must exit 1; stdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                stderr.contains("system task panicked"),
                "system panic must report an error: {stderr}"
            );
        }
    }

    #[test]
    fn output_closed_after_the_listening_line_keeps_the_server_up() {
        use std::io::{BufRead, BufReader, Read, Write};

        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let mut source = health_source().to_string();
        for i in 0..300 {
            source.push_str(&format!("\nendpoint e{i}() -> Text\n  give \"ok\"\n"));
        }
        write_program(dir.path(), &source);
        let port = free_port();
        let mut server = ServeProcess::spawn(dir.path(), port);
        let mut lines = BufReader::new(server.child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().starts_with("Listening on")));
        drop(lines);

        // The Listening line alone does not prove the accept loop is
        // answering; wait for an HTTP response before probing again.
        wait_ready(&mut server, port);
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("server is up");
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[test]
    fn port_in_use_exits_1_and_next_start_same_storage_works() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        write_program(dir.path(), health_source());
        let occupied = StdTcpListener::bind("127.0.0.1:0").expect("occupy port");
        let port = occupied.local_addr().unwrap().port();
        {
            let mut server = ServeProcess::spawn(dir.path(), port);
            let (status, stdout, stderr) = server.collect_within(LIMIT);
            assert_eq!(
                status.code(),
                Some(1),
                "stdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                !stdout.contains("Server stopped."),
                "bind error must not report a clean stop: {stdout}"
            );
            assert!(
                !stdout.contains("Listening on"),
                "bind error must not announce the server: {stdout}"
            );
            assert!(
                stderr.contains("Address already in use") || stderr.contains("Error"),
                "bind error missing: {stderr}"
            );
        }
        drop(occupied);

        let port = free_port();
        let mut server = ServeProcess::spawn(dir.path(), port);
        wait_ready(&mut server, port);
        server.signal(libc::SIGINT);
        let (status, stdout, stderr) = server.collect_within(LIMIT);
        assert_clean_stop(status, &stdout, &stderr);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_disconnect_cancels_endpoint_command_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let done = dir.path().join("done");
        let source = format!(
            "#! boundary: server\n\nendpoint slow() -> Text\n  r = command \"touch {}; sleep 1; touch {}\" timeout 10s\n  give \"ok\"\n\nendpoint health() -> Text\n  give \"ok\"\n",
            started.display(),
            done.display()
        );
        let owner = RunOwner::new();
        let server = in_process_server_with_owner(&source, &owner);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let port = listener.local_addr().expect("listener addr").port();
        let task = tokio::spawn(async move {
            let _ = server.run_on_listener(listener).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(response) = client.get(format!("{base}/health")).send().await {
                    if response.status() == 200 {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("server ready");

        use tokio::io::AsyncWriteExt;
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect slow request");
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("endpoint command started");
        drop(stream);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !done.exists(),
            "client disconnect must cancel the endpoint command"
        );
        let response = client
            .get(format!("{base}/health"))
            .send()
            .await
            .expect("server stays up");
        assert_eq!(response.status(), 200);
        task.abort();
    }
}
