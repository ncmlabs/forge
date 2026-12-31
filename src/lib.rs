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

/// Run `future` on a 256 MiB thread with a tokio runtime whose workers have
/// 64 MiB stacks; a panic in `future` resumes on the caller. The stacks cover
/// the deepest programs the parser limits allow: debug `check` touches about
/// 123 MiB (35 MiB release), evaluation grows on demand, and 64 MiB gives at
/// least 2x the 23 MiB debug non-growing work reachable on a worker. Startup
/// errors are returned; spawning the same workers first avoids tokio's panic
/// and shutdown hang when a worker cannot start.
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
            if let Some(workers) = workers {
                check_runtime_worker_threads(workers, 64 * 1024 * 1024).map_err(|e| {
                    anyhow::anyhow!(
                        "failed to start {workers} runtime worker threads with 64 MiB stacks: {e}"
                    )
                })?;
            }
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.enable_all().thread_stack_size(64 * 1024 * 1024);
            if let Some(workers) = workers {
                builder.worker_threads(workers);
            }
            let runtime = builder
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

/// Under a finite address-space limit on glibc, cap malloc arenas so the
/// startup check sees the same reservation the runtime will use; without a
/// limit, leave the allocator's default parallelism alone.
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

/// Tokio's worker count rule: `TOKIO_WORKER_THREADS` first, else
/// `available_parallelism`. `None` lets tokio reject an invalid value itself.
fn runtime_worker_threads() -> Option<usize> {
    std::env::var_os("TOKIO_WORKER_THREADS").map_or_else(
        || Some(std::thread::available_parallelism().map_or(1, |n| n.get())),
        |value| value.to_str()?.parse().ok().filter(|&n| n > 0),
    )
}

/// Spawn `workers` threads with `stack_size`; each allocates a small heap
/// block and blocks on the read lock until all spawns finish and the write
/// guard drops. The scope joins every started thread, including on failure.
fn check_runtime_worker_threads(workers: usize, stack_size: usize) -> std::io::Result<()> {
    let lock = std::sync::RwLock::new(());
    std::thread::scope(|scope| -> std::io::Result<()> {
        let guard = lock.write().unwrap();
        let handles: std::io::Result<Vec<_>> = (0..workers)
            .map(|index| {
                std::thread::Builder::new()
                    .name(format!("forge-worker-check-{index}"))
                    .stack_size(stack_size)
                    .spawn_scoped(scope, || {
                        let heap = vec![0u8; 64 * 1024];
                        std::hint::black_box(heap.len());
                        let _read = lock.read().unwrap();
                    })
            })
            .collect();
        drop(guard);
        handles.map(|_| ())
    })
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
