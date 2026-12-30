//! First- and second-signal handling for the CLI entry points (#643 slice 2).
//!
//! One `std::thread` owns a current-thread tokio runtime and the OS signal
//! handlers, so blocked runtime workers do not stop it. It reports
//! registration, counts signals on a watch channel, and on the second one
//! exits at once unless second-signal handling is deferred (`test --expect`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Once, OnceLock};
use std::time::Duration;

use tokio::sync::watch;

/// One of the two signals this slice handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    /// SIGINT / Ctrl-C.
    Interrupt,
    /// SIGTERM (Windows has no SIGTERM; `ctrl_c` reports `Interrupt`).
    Terminate,
}

impl SignalKind {
    /// 128 + the signal number.
    pub fn code(self) -> i32 {
        if self == Self::Interrupt {
            130
        } else {
            143
        }
    }

    /// The name printed on the interrupted line.
    pub fn name(self) -> &'static str {
        if self == Self::Interrupt {
            "SIGINT"
        } else {
            "SIGTERM"
        }
    }
}

/// How long the common stop gets after the first signal.
pub const STOP_LIMIT: Duration = Duration::from_secs(3);

type Seen = (u64, Option<SignalKind>);

fn signals() -> &'static watch::Sender<Seen> {
    static SIGNALS: OnceLock<watch::Sender<Seen>> = OnceLock::new();
    SIGNALS.get_or_init(|| watch::Sender::new((0, None)))
}

async fn wait_from(count: u64) -> SignalKind {
    let mut rx = signals().subscribe();
    let seen = rx
        .wait_for(|seen| seen.0 >= count)
        .await
        .expect("signal channel stays open");
    seen.1.expect("counted signal has a kind")
}

/// Wait until the first signal arrives (at once if it already has).
pub async fn wait_first() -> SignalKind {
    wait_from(1).await
}

/// Wait until a second signal arrives (at once if it already has).
pub async fn wait_second() -> SignalKind {
    wait_from(2).await
}

/// The latest signal recorded so far, if any; never waits.
pub fn recorded_signal() -> Option<SignalKind> {
    signals().borrow().1
}

/// Called on the signal thread before a second signal exits at once.
/// Slice 5 fills this with the synchronous kill of process groups.
pub fn kill_process_groups_sync() {}

static DEFER_SECOND: AtomicBool = AtomicBool::new(false);

/// Register SIGINT and SIGTERM (Ctrl-C on Windows). Idempotent; returns only
/// after the handlers are registered or a warning is printed on stderr.
pub fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let (ready, registered) = mpsc::channel();
        let result = std::thread::Builder::new()
            .name("forge-signals".to_string())
            .spawn(move || signal_thread(ready));
        let outcome = match result {
            Ok(_) => match registered.recv() {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("signal thread ended before registering".to_string()),
            },
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = outcome {
            eprintln!("warning: signal handlers not installed: {e}");
        }
    });
}

/// [`install`] with a second signal recorded and notified instead of exiting.
pub fn install_deferred() {
    DEFER_SECOND.store(true, Ordering::SeqCst);
    install();
}

fn signal_thread(ready: mpsc::Sender<std::io::Result<()>>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    runtime.block_on(async move {
        #[cfg(unix)]
        let (mut interrupt, mut terminate) = {
            use tokio::signal::unix::{signal, SignalKind as UnixSignal};
            match (
                signal(UnixSignal::interrupt()),
                signal(UnixSignal::terminate()),
            ) {
                (Ok(interrupt), Ok(terminate)) => (interrupt, terminate),
                (Err(e), _) | (_, Err(e)) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            }
        };
        #[cfg(windows)]
        let mut ctrl_c = match tokio::signal::windows::ctrl_c() {
            Ok(ctrl_c) => ctrl_c,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        if ready.send(Ok(())).is_err() {
            return;
        }
        loop {
            let kind = {
                #[cfg(unix)]
                {
                    tokio::select! {
                        _ = interrupt.recv() => SignalKind::Interrupt,
                        _ = terminate.recv() => SignalKind::Terminate,
                    }
                }
                #[cfg(windows)]
                {
                    ctrl_c.recv().await;
                    SignalKind::Interrupt
                }
            };
            signals().send_modify(|seen| {
                seen.0 += 1;
                seen.1 = Some(kind);
            });
            if signals().borrow().0 >= 2 && !DEFER_SECOND.load(Ordering::SeqCst) {
                kill_process_groups_sync();
                std::process::exit(kind.code());
            }
        }
    });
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
    fn install_is_idempotent() {
        install();
        install();
        assert_eq!(signals().borrow().0, 0);
    }
}
