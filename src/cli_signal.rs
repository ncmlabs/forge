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

/// Race `work` against the first signal (#643). On the signal,
/// `stop_program_work` ends the work within `STOP_LIMIT` (dropped for
/// `fn main`, awaited for a system). The signal is polled first every time:
/// after compute yields (cooperative budget), the signal future must be
/// polled with budget left, or `watch::wait_for` yields and never sees it.
pub async fn guarded<T: Send>(
    work: impl std::future::Future<Output = T> + Send,
    stop: &crate::runtime::executor::ProgramStop,
) -> Result<T, SignalKind> {
    let mut signal = std::pin::pin!(wait_first());
    if let Some(kind) = tokio::select! {
        biased;
        kind = &mut signal => Some(kind),
        _ = std::future::ready(()) => None,
    } {
        stop_run_for_exit(stop).await;
        return Err(kind);
    }
    let mut result = None;
    let mut run: Option<crate::runtime::executor::RunFuture<'_>> = Some(Box::pin(async {
        result = Some(work.await);
        Ok(())
    }));
    let outcome = tokio::select! {
        biased;
        kind = &mut signal => {
            let _ = crate::runtime::executor::stop_program_work(stop, STOP_LIMIT, &mut run).await;
            Err(kind)
        }
        _ = run.as_mut().unwrap() => Ok(()),
    };
    drop(run);
    outcome.map(|()| result.take().expect("guarded work completed"))
}

/// [`guarded`], printing the interrupted line and exiting with the signal's
/// code on the first signal.
pub async fn guarded_or_exit<T: Send>(
    name: &str,
    work: impl std::future::Future<Output = T> + Send,
    stop: &crate::runtime::executor::ProgramStop,
) -> T {
    guarded(work, stop)
        .await
        .unwrap_or_else(|kind| interrupted_line(name, kind))
}

/// The common stop for a prepared run, at a normal or error end: owners,
/// command managers and sessions, within `STOP_LIMIT`.
pub async fn stop_run_for_exit(stop: &crate::runtime::executor::ProgramStop) {
    let mut no_run: Option<crate::runtime::executor::RunFuture<'_>> = None;
    let _ = crate::runtime::executor::stop_program_work(stop, STOP_LIMIT, &mut no_run).await;
}

/// Print the interrupted line and exit with the signal's code. Writing to a
/// closed stderr is ignored, never a panic on the stop path.
pub fn interrupted_line(name: &str, kind: SignalKind) -> ! {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "interrupted by {}: {} stopped",
        kind.name(),
        name
    );
    std::process::exit(kind.code())
}

/// Lines from stdin read on one thread, one line per request from the loop, so
/// no read is outstanding while a handler runs and a wait still yields to a
/// signal. End of input closes the channel; read errors are handed to the loop.
pub struct StdinLines {
    request: std::sync::mpsc::Sender<()>,
    lines: tokio::sync::mpsc::UnboundedReceiver<std::io::Result<String>>,
}

impl StdinLines {
    /// Ask the thread for the next line and wait for it. `None` at end of
    /// input.
    pub async fn next_line(&mut self) -> Option<std::io::Result<String>> {
        self.request.send(()).ok()?;
        self.lines.recv().await
    }
}

/// Read stdin lines on its own thread, only when the loop asks for one.
pub fn stdin_lines() -> StdinLines {
    let (request_tx, request_rx) = std::sync::mpsc::channel::<()>();
    let (line_tx, line_rx) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut stdin = stdin.lock();
        while request_rx.recv().is_ok() {
            let mut line = String::new();
            match stdin.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {
                    if line.ends_with('\n') {
                        line.pop();
                        if line.ends_with('\r') {
                            line.pop();
                        }
                    }
                    if line_tx.send(Ok(line)).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = line_tx.send(Err(e));
                    return;
                }
            }
        }
    });
    StdinLines {
        request: request_tx,
        lines: line_rx,
    }
}

/// The stop target of an agent, sessions included.
pub fn agent_stop(
    agent: &crate::runtime::agent::AgentProcess,
) -> crate::runtime::executor::ProgramStop {
    let mut stop = agent.stop_handle();
    stop.sessions = true;
    stop
}

/// The common stop for an `AgentProcess` at a normal or error end.
pub async fn stop_agent_for_exit(agent: &crate::runtime::agent::AgentProcess) {
    stop_run_for_exit(&agent_stop(agent)).await;
}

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

/// Called on the signal thread before a second signal exits at once: kills
/// every known process group synchronously and refuses new starts.
pub fn kill_process_groups_sync() {
    crate::runtime::process_group::kill_all_groups();
}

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
