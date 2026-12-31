//! Process groups for commands, exec, skills and sessions (#643 slice 5).
//!
//! The only module that knows about groups: starts a command in its own
//! session and group on Unix, keeps every live group in one process-wide set
//! so the second signal can kill them synchronously, and refuses new starts
//! after that. A group is never signalled after its leader has been reaped.

use std::io;
use std::process::ExitStatus;

use tokio::process::{Child, Command};

#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::sync::Mutex;

#[cfg(unix)]
struct Registry {
    live: BTreeSet<u32>,
    closed: bool,
}

#[cfg(unix)]
impl Registry {
    const fn new() -> Self {
        Self {
            live: BTreeSet::new(),
            closed: false,
        }
    }
}

#[cfg(unix)]
static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());

#[cfg(unix)]
fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Handle to a started process's group. `wait` removes the group from the set
/// directly after the leader is reaped; `kill` sends SIGKILL to the group
/// (Unix) or the direct child (other platforms). Dropping a live handle kills
/// the group.
pub struct GroupHandle {
    #[cfg(unix)]
    pid: i32,
}

impl GroupHandle {
    /// SIGINT the group on Unix; a no-op elsewhere like the old direct-child
    /// cancel path.
    pub fn interrupt(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            let live = registry();
            if !live.live.contains(&(self.pid as u32)) {
                return Ok(());
            }
            // SAFETY: the entry is live, so the leader has not been reaped and
            // its pid (the group id) cannot have been reused.
            let result = unsafe { libc::kill(-self.pid, libc::SIGINT) };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error().to_string())
            }
        }
        #[cfg(not(unix))]
        {
            Ok(())
        }
    }

    /// SIGKILL the group, or the direct child on Windows.
    pub fn kill(&self, child: &mut Child) {
        #[cfg(unix)]
        {
            let _ = child;
            let live = registry();
            if live.live.contains(&(self.pid as u32)) {
                // SAFETY: the entry is live, so the leader has not been
                // reaped and its pid (the group id) cannot have been reused.
                unsafe {
                    libc::kill(-self.pid, libc::SIGKILL);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.start_kill();
        }
    }

    /// Wait for the leader and remove its group from the set directly after
    /// `wait()` returns.
    pub async fn wait(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        let status = child.wait().await;
        #[cfg(unix)]
        registry().live.remove(&(self.pid as u32));
        status
    }
}

impl Drop for GroupHandle {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let mut live = registry();
            if live.live.remove(&(self.pid as u32)) {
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
/// process-wide set under its lock. Starting is refused after the second
/// signal has closed the set.
pub fn start(command: &mut Command) -> io::Result<(Child, GroupHandle)> {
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
        let mut live = registry();
        if live.closed {
            return Err(io::Error::other("process group starts are closed"));
        }
        let child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned child has no pid"))?;
        live.live.insert(pid);
        Ok((child, GroupHandle { pid: pid as i32 }))
    }
    #[cfg(not(unix))]
    {
        let child = command.spawn()?;
        Ok((child, GroupHandle {}))
    }
}

/// Second signal: refuse new starts and SIGKILL every live group. Runs on the
/// signal thread; the lock is held only for this short, non-blocking loop.
pub fn kill_all_groups() {
    #[cfg(unix)]
    {
        let mut live = registry();
        live.closed = true;
        for &pid in &live.live {
            // SAFETY: every entry is a live leader, not reaped.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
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
