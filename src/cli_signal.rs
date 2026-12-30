//! First- and second-signal handling for the CLI entry points (#643 slice 2).
//!
//! [`install`] is called before the first spawn or session resume. On Unix a
//! dedicated `std::thread` owns the dispositions: a signal handler only writes
//! one byte to a pipe, and the thread records the signal and, on a second
//! one, exits at once — so a second signal works even when every tokio
//! worker is blocked. The first signal is reported to the async side through
//! shared state plus a `Notify`; [`wait_first`] checks that state before
//! waiting, so a signal that arrived during synchronous setup still counts.

use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;

use tokio::sync::Notify;

/// One of the two signals this slice handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    /// SIGINT / Ctrl-C.
    Interrupt,
    /// SIGTERM (Windows has no SIGTERM; `ctrl_c` reports `Interrupt`).
    Terminate,
}

impl SignalKind {
    /// The process exit code for this signal: 128 + signal number.
    pub fn code(self) -> i32 {
        match self {
            SignalKind::Interrupt => 130,
            SignalKind::Terminate => 143,
        }
    }

    /// The signal's name as printed on the interrupted line.
    pub fn name(self) -> &'static str {
        match self {
            SignalKind::Interrupt => "SIGINT",
            SignalKind::Terminate => "SIGTERM",
        }
    }
}

/// How long the common stop gets after the first signal before the
/// interrupted report is printed (the second signal exits sooner).
pub const STOP_LIMIT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct SignalState {
    count: u64,
    first: Option<SignalKind>,
    last: Option<SignalKind>,
}

struct Shared {
    state: Mutex<SignalState>,
    notify: Notify,
}

fn shared() -> Arc<Shared> {
    static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
    SHARED.get_or_init(|| {
        Arc::new(Shared {
            state: Mutex::new(SignalState::default()),
            notify: Notify::new(),
        })
    }).clone()
}

fn lock_state(shared: &Shared) -> std::sync::MutexGuard<'_, SignalState> {
    shared.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a second signal is recorded and notified instead of exiting at
/// once. Only `test --expect` sets this: it forwards each signal to its
/// child and gives the child a second after the second one before killing it.
#[cfg(unix)]
static DEFER_SECOND: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Register SIGINT and SIGTERM (Ctrl-C on Windows). Idempotent.
pub fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        #[cfg(unix)]
        install_unix();
        #[cfg(windows)]
        let _ = ();
    });
}

/// [`install`], with a second signal recorded and notified instead of
/// exiting at once (see `DEFER_SECOND`).
pub fn install_deferred() {
    install();
    #[cfg(unix)]
    DEFER_SECOND.store(true, std::sync::atomic::Ordering::SeqCst);
    #[cfg(windows)]
    let _ = ();
}

/// The kind of the first signal, if one has arrived.
pub fn first_signal() -> Option<SignalKind> {
    lock_state(&shared()).first
}

/// How many signals have arrived.
pub fn signal_count() -> u64 {
    lock_state(&shared()).count
}

/// Wait until the first signal arrives.
pub async fn wait_first() -> SignalKind {
    loop {
        let shared = shared();
        let notified = shared.notify.notified();
        tokio::pin!(notified);
        if let Some(kind) = first_signal() {
            return kind;
        }
        notified.await;
    }
}

/// Wait until a signal arrives after `after` signals have been counted.
/// Returns that signal's kind.
pub async fn wait_for_next(after: u64) -> SignalKind {
    loop {
        let shared = shared();
        let notified = shared.notify.notified();
        tokio::pin!(notified);
        {
            let state = lock_state(&shared);
            if state.count > after {
                return state
                    .last
                    .expect("count > 0 implies a signal was recorded");
            }
        }
        notified.await;
    }
}

/// Called synchronously on the second signal, before exiting at once.
/// Slice 5 fills this with the synchronous kill of process groups; the
/// hook exists now so the second signal has one place to go.
pub fn kill_process_groups_sync() {}

#[cfg(unix)]
static WRITE_END: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn handle_signal(signo: libc::c_int) {
    // Async-signal-safe only: one write to the pipe.
    let fd = WRITE_END.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let byte = signo as u8;
        unsafe {
            let _ = libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

#[cfg(unix)]
fn install_unix() {
    let mut pipe_fds = [0 as libc::c_int; 2];
    let flags = libc::O_CLOEXEC;
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), flags) } != 0 {
        // Without the pipe there is no second-signal path; the async
        // `wait_first` would never fire either. Keep the default action
        // rather than install a half-working handler.
        return;
    }
    WRITE_END.store(pipe_fds[1], std::sync::atomic::Ordering::Relaxed);
    for signo in [libc::SIGINT, libc::SIGTERM] {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signo, &action, std::ptr::null_mut());
        }
    }
    let shared = shared();
    let read_fd = pipe_fds[0];
    std::thread::Builder::new()
        .name("forge-signals".to_string())
        .spawn(move || loop {
            let mut byte = 0u8;
            let read = unsafe { libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
            if read <= 0 {
                if read < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                {
                    continue;
                }
                return;
            }
            let kind = match byte as libc::c_int {
                libc::SIGINT => SignalKind::Interrupt,
                libc::SIGTERM => SignalKind::Terminate,
                _ => continue,
            };
            let second = {
                let mut state = lock_state(&shared);
                state.count += 1;
                if state.first.is_none() {
                    state.first = Some(kind);
                }
                state.last = Some(kind);
                state.count >= 2
            };
            if second && !DEFER_SECOND.load(std::sync::atomic::Ordering::SeqCst) {
                kill_process_groups_sync();
                std::process::exit(kind.code());
            }
            shared.notify.notify_waiters();
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_kinds_carry_their_exit_codes_and_names() {
        assert_eq!(SignalKind::Interrupt.code(), 130);
        assert_eq!(SignalKind::Interrupt.name(), "SIGINT");
        assert_eq!(SignalKind::Terminate.code(), 143);
        assert_eq!(SignalKind::Terminate.name(), "SIGTERM");
    }

    #[test]
    fn install_is_idempotent_and_records_nothing_yet() {
        install();
        install();
        assert_eq!(signal_count(), 0);
        assert!(first_signal().is_none());
    }
}
