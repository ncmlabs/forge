//! Shared helpers for integration tests.

use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Child;

/// Wait until the server answers an HTTP request, not merely accepts a TCP
/// connection; a connection can succeed against another test's server or the
/// backlog. Any HTTP response proves the server is answering; early exit reports stderr.
pub async fn wait_for_http_answer(child: &mut Child, port: u16, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = AsyncReadExt::read_to_string(&mut err, &mut stderr).await;
                }
                panic!(
                    "forge serve exited before answering an HTTP request on port {port}: {status}; stderr: {stderr}"
                );
            }
            if reqwest::get(format!("http://127.0.0.1:{port}/__forge_probe"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for forge serve to answer an HTTP request");
}
