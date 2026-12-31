//! Single-process registry checks for #643 slice 5.
//!
//! This binary has one test because the group registry is process-wide and
//! `kill_all_groups` closes it for the rest of the process.

#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child as StdChild, Command, Stdio};
use std::time::{Duration, Instant};

use forge::runtime::process_group::{self, ProcessGroup};
use tokio::process::Command as TokioCommand;

const LIMIT: Duration = Duration::from_secs(20);

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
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

fn pid_alive(pid: i32) -> bool {
    (unsafe { libc::kill(pid, 0) }) == 0
}

async fn wait_for_pid_count(path: &Path, count: usize) -> Vec<i32> {
    let started = Instant::now();
    loop {
        let pids = read_pids(path);
        if pids.len() >= count {
            return pids;
        }
        assert!(
            started.elapsed() < LIMIT,
            "timed out waiting for {count} pids in {} (have {pids:?})",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_gone(pids: &[i32]) {
    let started = Instant::now();
    loop {
        let alive: Vec<i32> = pids.iter().copied().filter(|pid| pid_alive(*pid)).collect();
        if alive.is_empty() {
            return;
        }
        assert!(
            started.elapsed() < LIMIT,
            "processes still alive (or zombie): {alive:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct KillRecordedPids {
    files: Vec<PathBuf>,
}

impl Drop for KillRecordedPids {
    fn drop(&mut self) {
        let mut pids = Vec::new();
        for file in &self.files {
            pids.extend(read_pids(file));
        }
        pids.sort_unstable();
        pids.dedup();
        for pid in pids {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

struct Foreign(StdChild);

impl Foreign {
    fn spawn() -> Self {
        let child = Command::new("sh")
            .args(["-c", "exec sleep 600"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn foreign sleep");
        Self(child)
    }

    fn pid(&self) -> i32 {
        self.0.id() as i32
    }

    fn is_alive(&mut self) -> bool {
        self.0.try_wait().expect("try_wait foreign").is_none()
    }
}

impl Drop for Foreign {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn short_command(record: &Path) -> TokioCommand {
    let script = format!("printf '%s\\n' $$ >> {}\nsleep 0.3\n", shell_quote(record));
    let mut cmd = TokioCommand::new("sh");
    cmd.arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn long_group_command(record: &Path) -> TokioCommand {
    let script = format!(
        "sleep 600 &\nprintf '%s %s\\n' \"$$\" \"$!\" >> {}\nwait\n",
        shell_quote(record)
    );
    let mut cmd = TokioCommand::new("sh");
    cmd.arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

async fn wait_group(mut group: ProcessGroup) -> std::process::ExitStatus {
    group.wait().await.expect("wait group leader")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_covers_parallel_stops_second_signal_and_leaves_no_foreign_hit() {
    let dir = tempfile::tempdir().unwrap();
    let short_record = dir.path().join("short.pids");
    let long_record = dir.path().join("long.pids");
    let _guard = KillRecordedPids {
        files: vec![short_record.clone(), long_record.clone()],
    };
    let mut foreign = Foreign::spawn();
    let foreign_pid = foreign.pid();

    // 100 short commands start through the registry and run in parallel.
    let mut short_handles = Vec::new();
    for _ in 0..100 {
        let mut cmd = short_command(&short_record);
        let group = process_group::start(&mut cmd).expect("start short command");
        short_handles.push(group);
    }

    // Other groups are stopped while the short commands run.
    let mut long_handles = Vec::new();
    for _ in 0..4 {
        let mut cmd = long_group_command(&long_record);
        let group = process_group::start(&mut cmd).expect("start long command");
        long_handles.push(group);
    }
    let long_pids = wait_for_pid_count(&long_record, 8).await;
    assert_eq!(long_pids.len(), 8, "unexpected long pids: {long_pids:?}");
    for mut group in long_handles {
        group.kill();
        let status = wait_group(group).await;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
    assert_gone(&long_pids).await;
    assert!(foreign.is_alive(), "foreign process was hit by a stop");

    for group in short_handles {
        let status = wait_group(group).await;
        assert!(status.success(), "short command failed: {status:?}");
    }
    let short_pids = read_pids(&short_record);
    assert_eq!(short_pids.len(), 100, "short pids: {short_pids:?}");
    assert_gone(&short_pids).await;
    assert_eq!(process_group::live_group_count(), 0);
    assert!(foreign.is_alive(), "foreign process was hit by a stop");

    // Second signal: every registered group gets SIGKILL, foreign stays, and
    // new starts are refused; waiting each leader empties the set.
    let mut final_handles = Vec::new();
    for _ in 0..3 {
        let mut cmd = long_group_command(&long_record);
        let group = process_group::start(&mut cmd).expect("start final command");
        final_handles.push(group);
    }
    let before = long_pids.len();
    let final_pids = wait_for_pid_count(&long_record, before + 6).await;

    // A start already in flight when the second signal arrives must not hold
    // the registry lock across spawn, and kill_all must wait at most one
    // second for it.
    let delayed_marker = dir.path().join("delayed-start.marker");
    let delayed_marker_c =
        std::ffi::CString::new(delayed_marker.to_str().unwrap().to_string()).unwrap();
    let mut delayed = long_group_command(&long_record);
    unsafe {
        delayed.pre_exec(move || {
            let fd = libc::open(
                delayed_marker_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o600,
            );
            if fd >= 0 {
                let byte = *b"x";
                libc::write(fd, (&byte as *const u8).cast(), 1);
                libc::close(fd);
            }
            libc::sleep(3);
            Ok(())
        });
    }
    let handle = tokio::runtime::Handle::current();
    let delayed_start = tokio::task::spawn_blocking(move || {
        let _entered = handle.enter();
        process_group::start(&mut delayed)
    });
    let started_wait = Instant::now();
    while !delayed_marker.exists() {
        assert!(
            started_wait.elapsed() < LIMIT,
            "timed out waiting for delayed start pre_exec"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let kill_started = Instant::now();
    process_group::kill_all_groups();
    let kill_elapsed = kill_started.elapsed();
    assert!(
        kill_elapsed >= Duration::from_millis(500),
        "kill_all_groups did not wait for an in-flight start: {kill_elapsed:?}"
    );
    assert!(
        kill_elapsed < Duration::from_secs(2),
        "kill_all_groups waited too long for a stuck start: {kill_elapsed:?}"
    );
    for group in final_handles {
        let status = wait_group(group).await;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
    assert_gone(&final_pids).await;
    assert_eq!(process_group::live_group_count(), 0);
    assert!(
        foreign.is_alive() && pid_alive(foreign_pid),
        "second signal killed a foreign process"
    );

    let mut refused = TokioCommand::new("sh");
    refused.arg("-c").arg("true");
    match process_group::start(&mut refused) {
        Err(err) => assert!(
            err.to_string().contains("closed"),
            "unexpected refusal: {err}"
        ),
        Ok(_) => panic!("start after the second signal must be refused"),
    }

    let mut delayed_group = delayed_start
        .await
        .expect("join delayed start")
        .expect("delayed start");
    delayed_group.kill();
    let status = wait_group(delayed_group).await;
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}
