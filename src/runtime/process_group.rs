//! One owner and one process-wide registry for process groups (#643).
//!
//! Every child process starts through [`start`], which reserves the resolved
//! working directory of the command in the worktree registry before the spawn
//! (#904) and releases the reservation only after the process is confirmed to
//! have exited. The directory comes from the command itself
//! (`Command::current_dir`) and is never rewritten: the command keeps the
//! directory the caller gave, and the canonical path is used only for the
//! reservation comparison. With no worktree registered or being created there
//! is nothing to reserve and the command starts as it always did. A directory
//! that cannot be resolved is not a start error: the spawn reports its own.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use crate::runtime::sandbox::{
    has_active_worktrees, read_start_gate, reserve_process_dir, ProcessReservation,
};

#[cfg(unix)]
mod unix {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};

    static LIVE: Mutex<BTreeMap<i32, bool>> = Mutex::new(BTreeMap::new());
    static STARTS: AtomicUsize = AtomicUsize::new(0);
    static CLOSED: AtomicBool = AtomicBool::new(false);

    pub(super) fn lock() -> MutexGuard<'static, BTreeMap<i32, bool>> {
        LIVE.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(super) struct Starting;
    impl Drop for Starting {
        fn drop(&mut self) {
            STARTS.fetch_sub(1, Ordering::SeqCst);
        }
    }
    pub(super) fn begin_start() -> io::Result<Starting> {
        if CLOSED.load(Ordering::SeqCst) {
            return Err(io::Error::other("process group starts are closed"));
        }
        STARTS.fetch_add(1, Ordering::SeqCst);
        let guard = Starting;
        if CLOSED.load(Ordering::SeqCst) {
            return Err(io::Error::other("process group starts are closed"));
        }
        Ok(guard)
    }
    pub(super) fn close_and_wait() {
        CLOSED.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while STARTS.load(Ordering::SeqCst) != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    pub(super) fn signal(pid: i32, sig: libc::c_int) -> io::Result<()> {
        // SAFETY: entry live, so leader is unreaped and its group id is ours.
        let rc = unsafe { libc::kill(-(pid as libc::pid_t), sig) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub(super) fn leader_has_exited(pid: i32) -> io::Result<bool> {
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            // SAFETY: WNOWAIT observes the exit without reaping it.
            let rc = unsafe { libc::waitid(libc::P_PID, pid as _, &mut info, flags) };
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

    /// True once no process is left in the group: the leader is reaped before
    /// this runs, so a surviving member is a descendant.
    fn group_is_empty(pid: i32) -> bool {
        // SAFETY: signal 0 only probes the group; after ESRCH the group id is
        // never signalled again.
        let rc = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
        rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    /// Keep `reservation` until the process group is empty (#904). Only a
    /// reservation holding a worktree starts a waiter, and only when a
    /// descendant survives the leader; otherwise it is released at once.
    pub(super) fn release_when_group_empty(pid: i32, reservation: ProcessReservation) {
        if !reservation.has_targets() || group_is_empty(pid) {
            drop(reservation);
            return;
        }
        std::thread::spawn(move || {
            while !group_is_empty(pid) {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(reservation);
        });
    }
}

pub struct ProcessGroup {
    child: Option<Child>,
    #[cfg(unix)]
    pid: i32,
    reservation: Option<ProcessReservation>,
}

impl ProcessGroup {
    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.id())
    }
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut().and_then(|child| child.stdin.take())
    }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut().and_then(|child| child.stdout.take())
    }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut().and_then(|child| child.stderr.take())
    }
}

/// Reserve the canonical directory the command will run in (#904). The
/// command's own working directory is left untouched. A command that names no
/// directory reserves FORGE's own canonical current directory; when nothing
/// can be resolved, the process still starts without a reservation and the
/// spawn reports its own error.
fn prepare_start(command: &mut Command) -> io::Result<Option<ProcessReservation>> {
    if !has_active_worktrees() {
        return Ok(None);
    }
    let Some(dir) = command.as_std().get_current_dir() else {
        return match std::env::current_dir().and_then(std::fs::canonicalize) {
            Ok(dir) => Ok(Some(reserve_process_dir(&dir)?)),
            Err(_) => Ok(None),
        };
    };
    let dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        let Ok(cwd) = std::env::current_dir() else {
            return Ok(None);
        };
        cwd.join(dir)
    };
    let canonical = std::fs::canonicalize(&dir).ok().or_else(|| {
        dir.ancestors().skip(1).find_map(|ancestor| {
            let mut resolved = std::fs::canonicalize(ancestor).ok()?;
            let tail = dir.strip_prefix(ancestor).ok()?;
            resolved.push(tail);
            Some(resolved)
        })
    });
    let Some(canonical) = canonical else {
        return Ok(None);
    };
    Ok(Some(reserve_process_dir(&canonical)?))
}

#[cfg(unix)]
impl ProcessGroup {
    pub fn interrupt(&self) -> Result<(), String> {
        let mut live = unix::lock();
        let Some(stop) = live.get_mut(&self.pid) else {
            return Ok(());
        };
        *stop = true;
        match unix::signal(self.pid, libc::SIGINT) {
            Ok(()) => Ok(()),
            Err(err)
                if err.raw_os_error() == Some(libc::EPERM)
                    && matches!(unix::leader_has_exited(self.pid), Ok(true)) =>
            {
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    }
    pub fn kill(&mut self) {
        if let Some(stop) = unix::lock().get_mut(&self.pid) {
            *stop = true;
            let _ = unix::signal(self.pid, libc::SIGKILL);
        }
    }
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let mut signals = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        while !unix::leader_has_exited(self.pid)? {
            signals
                .recv()
                .await
                .ok_or_else(|| io::Error::other("child signal stream closed"))?;
        }
        if unix::lock().remove(&self.pid) == Some(true) {
            let _ = unix::signal(self.pid, libc::SIGKILL);
        }
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("process group has no child"))?;
        let status = child.wait().await?;
        // Taken only now: a wait cancelled before leaves it to `Drop`.
        if let Some(reservation) = self.reservation.take() {
            unix::release_when_group_empty(self.pid, reservation);
        }
        Ok(status)
    }
}
#[cfg(not(unix))]
impl ProcessGroup {
    pub fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }
    pub fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        // Known limit on non-Unix: the reservation ends when the leader exits;
        // a surviving descendant is not detected.
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("process group has no child"))?;
        let status = child.wait().await?;
        self.reservation = None;
        Ok(status)
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        let pid = self.pid;
        #[cfg(unix)]
        if unix::lock().remove(&self.pid).is_some() {
            let _ = unix::signal(self.pid, libc::SIGKILL);
        }
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Without a worktree to hold, `kill_on_drop` does the rest.
        let Some(reservation) = self.reservation.take().filter(|r| r.has_targets()) else {
            return;
        };
        // Kill the leader if it is still running, then reap it on a thread so
        // the reservation is released only after the process really exited,
        // not when this handle was dropped.
        let _ = child.start_kill();
        std::thread::spawn(move || {
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            #[cfg(unix)]
            unix::release_when_group_empty(pid, reservation);
            #[cfg(not(unix))]
            drop(reservation);
        });
    }
}

#[cfg(unix)]
pub fn start(command: &mut Command) -> io::Result<ProcessGroup> {
    let start_gate = read_start_gate();
    let reservation = prepare_start(command)?;
    command.kill_on_drop(true);
    // SAFETY: between fork and exec only async-signal-safe calls are made.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1
                || libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR
                || libc::signal(libc::SIGTERM, libc::SIG_DFL) == libc::SIG_ERR
            {
                return Err(io::Error::last_os_error());
            }
            // std and tokio inherit the parent's signal mask; start empty.
            let empty: libc::sigset_t = std::mem::zeroed();
            if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let _starting = unix::begin_start()?;
    let child = command.spawn()?;
    drop(start_gate);
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("spawned child has no pid"))? as i32;
    unix::lock().insert(pid, false);
    Ok(ProcessGroup {
        child: Some(child),
        pid,
        reservation,
    })
}
#[cfg(not(unix))]
pub fn start(command: &mut Command) -> io::Result<ProcessGroup> {
    let start_gate = read_start_gate();
    let reservation = prepare_start(command)?;
    command.kill_on_drop(true);
    let child = command.spawn()?;
    drop(start_gate);
    Ok(ProcessGroup {
        child: Some(child),
        reservation,
    })
}
pub fn kill_all_groups() {
    #[cfg(unix)]
    {
        unix::close_and_wait();
        for pid in unix::lock().keys() {
            let _ = unix::signal(*pid, libc::SIGKILL);
        }
    }
}
#[doc(hidden)]
#[cfg(unix)]
pub fn live_group_count() -> usize {
    unix::lock().len()
}
#[doc(hidden)]
#[cfg(not(unix))]
pub fn live_group_count() -> usize {
    0
}
