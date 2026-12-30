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
/// Why these sizes: the existing limits already bound how deep a
/// program can nest — 64 bracket levels, 256 postfix operators on one
/// expression, and the parser's own stack limit — so no further limit
/// is needed; the stack is only too small for that bound. A debug
/// build needs far more than the default 8 MiB main-thread and 2 MiB
/// worker stacks to parse, check and run the deepest programs those
/// limits allow (measured: `check` of the deepest text touches about
/// 123 MiB in debug, 35 MiB in release). Only touched pages count, so
/// reserving the larger stacks costs small programs nothing in start
/// time, resident memory or speed.
pub fn run_on_big_stack<Fut, T>(future: Fut) -> T
where
    Fut: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("forge".to_string())
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(64 * 1024 * 1024)
                .build()
                .expect("failed to build the tokio runtime");
            runtime.block_on(future)
        })
        .expect("cannot start the forge runtime");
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
        assert_eq!(run_on_big_stack(async { 42 }), 42);
    }

    #[test]
    fn run_on_big_stack_resumes_a_panic_on_the_caller() {
        let result = std::panic::catch_unwind(|| {
            let _: () = run_on_big_stack(async { panic!("boom") });
        });
        assert!(result.is_err(), "panic must reach the calling thread");
    }
}
