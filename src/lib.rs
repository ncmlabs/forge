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
/// errors are returned.
pub fn run_on_big_stack<Fut, T>(future: Fut) -> anyhow::Result<T>
where
    Fut: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("forge".to_string())
        .stack_size(256 * 1024 * 1024)
        .spawn(move || -> anyhow::Result<T> {
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.enable_all().thread_stack_size(64 * 1024 * 1024);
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
