pub mod ast;
pub mod build;
pub mod checker;
pub mod cli_output;
pub mod cli_schema;
pub mod cli_signal;
pub mod compose;
pub mod config;
pub mod cost_estimator;
pub mod diagnostic;
pub mod diagnostic_codes;
pub mod fleet;
pub mod init;
pub mod llm;
pub mod manifest;
pub mod parser;
pub mod planner;
pub mod portability;
pub mod resolver;
pub mod runtime;
pub mod skill_lock;
pub mod tracer;
pub mod types;

/// Run `future` on a thread with a 256 MiB stack and a multi-threaded
/// tokio runtime whose worker threads have 64 MiB stacks, returning its
/// output. A panic in the future is resumed on the calling thread, as
/// with `std::thread::join`.
///
/// Startup failures (the forge thread, a runtime worker thread, or the
/// runtime itself cannot be created) are returned as an error instead of
/// panicking. Before building the runtime, the worker threads are spawned
/// and held together once with the same stack size: tokio panics and then
/// blocks on shutdown if any worker cannot start, so checking first keeps
/// a low address-space limit a clean error (#833).
///
/// Why these sizes: the existing limits already bound how deep a
/// program can nest — 64 bracket levels, 256 postfix operators on one
/// expression, and the parser's own stack limit — so no further limit
/// is needed; the stack is only too small for that bound. A debug
/// build needs far more than the default 8 MiB main-thread and 2 MiB
/// worker stacks to parse, check and run the deepest programs those
/// limits allow (measured: `check` of the deepest text touches about
/// 123 MiB in debug, 35 MiB in release). Only touched pages count, so
/// reserving the larger stacks costs small programs nothing in start
/// time, resident memory or speed. A 64 MiB worker stack keeps a factor
/// of at least 2 over the deepest non-growing work that runs on a worker
/// in the stack-safety tests (23 MiB debug, 6 MiB release to parse, check
/// and drop the 16-deep server and pool programs; 13 MiB debug, 5 MiB
/// release to clone and drop them).
pub fn run_on_big_stack<Fut, T>(future: Fut) -> anyhow::Result<T>
where
    Fut: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    cap_malloc_arenas_for_low_address_space();
    let workers = runtime_worker_threads();
    let handle = std::thread::Builder::new()
        .name("forge".to_string())
        .stack_size(256 * 1024 * 1024)
        .spawn(move || -> anyhow::Result<T> {
            check_runtime_worker_threads(workers, 64 * 1024 * 1024).map_err(|e| {
                anyhow::anyhow!(
                    "failed to start {workers} runtime worker threads with 64 MiB stacks: {e}"
                )
            })?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(workers)
                .thread_stack_size(64 * 1024 * 1024)
                .build()
                .map_err(|e| anyhow::anyhow!("failed to build the tokio runtime: {e}"))?;
            Ok(runtime.block_on(future))
        })
        .map_err(|e| anyhow::anyhow!("failed to start the forge thread: {e}"))?;
    match handle.join() {
        Ok(result) => result,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// The number of tokio runtime workers, matching tokio's default.
fn runtime_worker_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// On glibc, with a finite address-space limit each worker thread would add a
/// 64 MiB malloc arena to the reservation (a dozen workers add ~640 MiB on
/// top of their stacks). Cap the arenas while a limit is active so the
/// startup check below accounts for the same mapping the runtime will use;
/// with no limit, leave the allocator's default parallelism alone.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn cap_malloc_arenas_for_low_address_space() {
    // SAFETY: `getrlimit` and `mallopt` only read/write process-global values.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_AS, &mut limit) == 0
            && limit.rlim_cur != libc::RLIM_INFINITY
        {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn cap_malloc_arenas_for_low_address_space() {}

/// Spawn `workers` threads with `stack_size` and hold all of them at once
/// until every spawn has succeeded and every thread has allocated, then
/// release and join them. A runtime needs that many worker stacks and its
/// per-worker heap arenas at the same time; proving the OS can give them
/// before building the tokio runtime keeps its panic and shutdown hang
/// unreachable.
fn check_runtime_worker_threads(workers: usize, stack_size: usize) -> std::io::Result<()> {
    use std::sync::{Condvar, Mutex};

    struct Gate {
        ready: usize,
        released: bool,
    }

    let gate = std::sync::Arc::new((
        Mutex::new(Gate {
            ready: 0,
            released: false,
        }),
        Condvar::new(),
    ));
    let mut handles = Vec::with_capacity(workers);
    let mut failure = None;
    for index in 0..workers {
        let gate = gate.clone();
        match std::thread::Builder::new()
            .name(format!("forge-worker-check-{index}"))
            .stack_size(stack_size)
            .spawn(move || {
                // Touch stack and heap while every worker is held, so the
                // check covers the runtime's own per-thread allocations.
                let mut stack = [0u8; 4096];
                stack[0] = std::hint::black_box(1);
                let heap = vec![0u8; 64 * 1024];
                let (lock, cv) = &*gate;
                let mut gate = lock.lock().unwrap();
                gate.ready += 1;
                cv.notify_all();
                while !gate.released {
                    gate = cv.wait(gate).unwrap();
                }
                std::hint::black_box((stack[0], heap.len()));
            }) {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    {
        let (lock, cv) = &*gate;
        let mut gate = lock.lock().unwrap();
        if failure.is_none() {
            while gate.ready < workers {
                gate = cv.wait(gate).unwrap();
            }
        }
        gate.released = true;
        cv.notify_all();
    }
    for handle in handles {
        let _ = handle.join();
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::run_on_big_stack;

    #[test]
    fn run_on_big_stack_returns_the_future_output() {
        assert_eq!(run_on_big_stack(async { 42 }).unwrap(), 42);
    }

    #[test]
    fn run_on_big_stack_resumes_a_panic_on_the_caller() {
        let result = std::panic::catch_unwind(|| {
            let _: anyhow::Result<()> = run_on_big_stack(async { panic!("boom") });
        });
        assert!(result.is_err(), "panic must reach the calling thread");
    }
}
