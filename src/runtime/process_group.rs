//! Process groups for commands, exec, skills and sessions (#643 slice 5).
//!
//! The only module that knows about groups: starts a command in its own
//! session and group on Unix, keeps every live group in one process-wide set
//! so the second signal can kill them synchronously, and refuses new starts
//! after that. One owner holds the child and its group; a group is never
//! signalled after its leader has been reaped.

use std::io;
use std::process::ExitStatus;

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::Mutex;

#[cfg(unix)]
struct LiveGroup {
    pid: u32,
    stop_requested: bool,
}

#[cfg(unix)]
struct Registry {
    next: u64,
    live: BTreeMap<u64, LiveGroup>,
}

#[cfg(unix)]
impl Registry {
    const fn new() -> Self {
        Self {
            next: 0,
            live: BTreeMap::new(),
        }
    }
}

#[cfg(unix)]
static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());

#[cfg(unix)]
static STARTS: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
static CLOSED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
struct StartGuard;

#[cfg(unix)]
impl StartGuard {
    fn new() -> io::Result<Self> {
        if CLOSED.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        STARTS.fetch_add(1, Ordering::SeqCst);
        let guard = Self;
        if CLOSED.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        Ok(guard)
    }
}

#[cfg(unix)]
impl Drop for StartGuard {
    fn drop(&mut self) {
        STARTS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn closed_error() -> io::Error {
    io::Error::other("process group starts are closed")
}

/// One owner of a started process and its group. `wait` removes the group
/// from the set before the leader is reaped; `kill` sends SIGKILL to the group
/// (Unix) or the direct child (other platforms). Dropping a live owner kills
/// the group, and its child field drops after that.
pub struct ProcessGroup {
    child: Child,
    #[cfg(unix)]
    pid: i32,
    #[cfg(unix)]
    token: u64,
}

impl ProcessGroup {
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// SIGINT the group on Unix; a no-op elsewhere like the old direct-child
    /// cancel path.
    pub fn interrupt(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            let mut live = registry();
            let Some(entry) = live.live.get_mut(&self.token) else {
                return Ok(());
            };
            entry.stop_requested = true;
            // SAFETY: the entry is live, so the leader has not been reaped and
            // its pid (the group id) cannot have been reused.
            let result = unsafe { libc::kill(-(entry.pid as libc::pid_t), libc::SIGINT) };
            if result == 0 {
                Ok(())
            } else {
                let err = io::Error::last_os_error();
                // macOS returns EPERM when the group's only remaining member
                // is the unreaped leader zombie. The stop request is recorded,
                // so wait will still kill any live child before reaping.
                let leader_is_zombie = err.raw_os_error() == Some(libc::EPERM)
                    && matches!(leader_has_exited(entry.pid as libc::pid_t), Ok(true));
                if leader_is_zombie {
                    Ok(())
                } else {
                    Err(err.to_string())
                }
            }
        }
        #[cfg(not(unix))]
        {
            Ok(())
        }
    }

    /// SIGKILL the group, or the direct child on Windows.
    pub fn kill(&mut self) {
        #[cfg(unix)]
        {
            let mut live = registry();
            if let Some(entry) = live.live.get_mut(&self.token) {
                entry.stop_requested = true;
                // SAFETY: the entry is live, so the leader has not been
                // reaped and its pid (the group id) cannot have been reused.
                unsafe {
                    libc::kill(-(entry.pid as libc::pid_t), libc::SIGKILL);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.start_kill();
        }
    }

    /// Wait for the leader without reaping it first, remove the group from
    /// the set under the lock, then reap the leader. Safe to drop the future
    /// at any point and to call `wait` again.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        {
            let mut signals =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
            loop {
                if leader_has_exited(self.pid)? {
                    {
                        let mut live = registry();
                        if live
                            .live
                            .get(&self.token)
                            .is_some_and(|entry| entry.stop_requested)
                        {
                            // SAFETY: the entry is live and the leader has not
                            // been reaped yet, so the group id is still ours.
                            unsafe {
                                libc::kill(-self.pid, libc::SIGKILL);
                            }
                        }
                        live.live.remove(&self.token);
                    }
                    return self.child.wait().await;
                }
                if signals.recv().await.is_none() {
                    return Err(io::Error::other("child signal stream closed"));
                }
            }
        }
        #[cfg(not(unix))]
        {
            self.child.wait().await
        }
    }
}

#[cfg(unix)]
fn leader_has_exited(pid: i32) -> io::Result<bool> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid zeroed siginfo_t; WNOWAIT observes the
        // exit without reaping it.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => return Ok(true),
            _ => return Err(err),
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let mut live = registry();
            if live.live.remove(&self.token).is_some() {
                // SAFETY: the entry was live, so the leader has not been
                // reaped and its pid (the group id) cannot have been reused.
                unsafe {
                    libc::kill(-self.pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// Start `command` in a new session and group on Unix, entered into the
/// process-wide set under its lock. Spawning happens outside the lock so the
/// second signal never waits on a slow start; starting is refused after the
/// second signal has closed the set.
pub fn start(command: &mut Command) -> io::Result<ProcessGroup> {
    command.kill_on_drop(true);
    #[cfg(unix)]
    {
        // SAFETY: between fork and exec only async-signal-safe calls are made.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                for sig in [libc::SIGINT, libc::SIGTERM] {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = libc::SIG_DFL;
                    if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                let empty: libc::sigset_t = std::mem::zeroed();
                if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let _starting = StartGuard::new()?;
        let child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned child has no pid"))?;
        let mut live = registry();
        let token = live.next;
        live.next = live.next.wrapping_add(1);
        live.live.insert(
            token,
            LiveGroup {
                pid,
                stop_requested: false,
            },
        );
        Ok(ProcessGroup {
            child,
            pid: pid as i32,
            token,
        })
    }
    #[cfg(not(unix))]
    {
        let child = command.spawn()?;
        Ok(ProcessGroup { child })
    }
}

/// Second signal: refuse new starts, wait up to one second for starts already
/// in flight, then SIGKILL every live group. Runs on the signal thread; the
/// lock is held only for this short, non-blocking loop.
pub fn kill_all_groups() {
    #[cfg(unix)]
    {
        CLOSED.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while STARTS.load(Ordering::SeqCst) != 0 {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let live = registry();
        for entry in live.live.values() {
            // SAFETY: every entry is a live leader, not reaped.
            unsafe {
                libc::kill(-(entry.pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

/// Number of live groups in the process-wide set (test helper).
#[doc(hidden)]
pub fn live_group_count() -> usize {
    #[cfg(unix)]
    {
        registry().live.len()
    }
    #[cfg(not(unix))]
    {
        0
    }
}
