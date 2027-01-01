//! Single-process registry checks for #643 slice 5.
//!
//! This binary has one test because the group registry is process-wide and
//! `kill_all_groups` closes it for the rest of the process.

#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child as StdChild, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge::runtime::process_group::{self, ProcessGroup};
use tokio::process::Command as TokioCommand;
use tokio::sync::Notify;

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
    gone: Vec<i32>,
}

impl KillRecordedPids {
    fn disarm(&mut self, pids: &[i32]) {
        self.gone.extend_from_slice(pids);
    }
}

impl Drop for KillRecordedPids {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registry_covers_parallel_stops_second_signal_and_leaves_no_foreign_hit() {
    let dir = tempfile::tempdir().unwrap();
    let short_record = dir.path().join("short.pids");
    let long_record = dir.path().join("long.pids");
    let mut guard = KillRecordedPids {
        files: vec![short_record.clone(), long_record.clone()],
        gone: Vec::new(),
    };
    let mut foreign = Foreign::spawn();
    let foreign_pid = foreign.pid();

    // Long groups are started and awaited concurrently; the second signal
    // must SIGKILL all of them while these waits are active.
    let mut long_tasks = Vec::new();
    for _ in 0..8 {
        let record = long_record.clone();
        long_tasks.push(tokio::spawn(async move {
            let mut cmd = long_group_command(&record);
            let group = process_group::start(&mut cmd, None).expect("start long command");
            wait_group(group).await
        }));
    }

    // A worker keeps starting short commands and waiting for them until the
    // closed registry refuses its next start.
    let short_notify = Arc::new(Notify::new());
    let short_task = {
        let record = short_record.clone();
        let notify = short_notify.clone();
        tokio::spawn(async move {
            let mut successes = 0usize;
            let mut killed = 0usize;
            let mut refusals = 0usize;
            loop {
                let mut cmd = short_command(&record);
                match process_group::start(&mut cmd, None) {
                    Ok(mut group) => {
                        notify.notify_one();
                        let status = group.wait().await.expect("wait short command");
                        if status.success() {
                            successes += 1;
                        } else if status.signal() == Some(libc::SIGKILL) {
                            killed += 1;
                        } else {
                            panic!("unexpected short command status: {status:?}");
                        }
                    }
                    Err(err) => {
                        assert!(
                            err.to_string().contains("closed"),
                            "unexpected start refusal: {err}"
                        );
                        refusals += 1;
                        break;
                    }
                }
            }
            (successes, killed, refusals)
        })
    };
    tokio::time::timeout(LIMIT, short_notify.notified())
        .await
        .expect("short worker started a command");
    let long_pids = wait_for_pid_count(&long_record, 16).await;
    assert_eq!(long_pids.len(), 16, "long pids: {long_pids:?}");

    // A start already in flight when the second signal arrives must not hold
    // the registry lock across spawn, and kill_all must wait at most one
    // second for it.
    let delayed_marker = dir.path().join("delayed-start.marker");
    let delayed_marker_c =
        std::ffi::CString::new(delayed_marker.to_str().unwrap().to_string()).unwrap();
    let mut delayed = TokioCommand::new("sh");
    delayed
        .arg("-c")
        .arg("exec sleep 600")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
        process_group::start(&mut delayed, None)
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

    for task in long_tasks {
        let status = task.await.expect("join long command task");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
    assert_gone(&long_pids).await;
    guard.disarm(&long_pids);
    let (successes, killed, refusals) = tokio::time::timeout(LIMIT, short_task)
        .await
        .expect("short worker finished")
        .expect("join short worker");
    assert!(successes + killed >= 1, "short worker started nothing");
    assert!(refusals >= 1, "short worker never hit the closed registry");
    let short_pids = read_pids(&short_record);
    assert!(!short_pids.is_empty(), "no short pids recorded");
    assert_gone(&short_pids).await;
    guard.disarm(&short_pids);
    assert_eq!(process_group::live_group_count(), 0);
    assert!(
        foreign.is_alive() && pid_alive(foreign_pid),
        "second signal killed a foreign process"
    );

    let mut refused = TokioCommand::new("sh");
    refused.arg("-c").arg("true");
    match process_group::start(&mut refused, None) {
        Err(err) => assert!(
            err.to_string().contains("closed"),
            "unexpected refusal: {err}"
        ),
        Ok(_) => panic!("start after the second signal must be refused"),
    }

    let mut delayed_group = tokio::time::timeout(Duration::from_secs(5), delayed_start)
        .await
        .expect("join delayed start in time")
        .expect("blocking start task")
        .expect("delayed start");
    let delayed_pid = delayed_group.id().expect("delayed pid") as i32;
    delayed_group.kill();
    let status = wait_group(delayed_group).await;
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_gone(&[delayed_pid]).await;
    guard.disarm(&[delayed_pid]);
    assert_eq!(process_group::live_group_count(), 0);
    assert!(
        foreign.is_alive() && pid_alive(foreign_pid),
        "delayed start cleanup killed a foreign process"
    );
}
