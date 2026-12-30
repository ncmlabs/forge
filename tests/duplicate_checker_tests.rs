//! Real-binary checks for duplicate top-level declarations in one file (#807).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

fn scratch_dir() -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!(
            "duplicate-checker-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn forge(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(dir)
        .args(args)
        .env("HOME", dir)
        .env("FORGE_MOCK", "1")
        .env_remove("FORGE_CONFIG")
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .output()
        .expect("failed to execute forge binary")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn check_rejects_and_run_does_not_execute_duplicates() {
    let dir = scratch_dir();
    std::fs::write(
        dir.join("dup.forge"),
        "task greet\n  do\n    say \"EXECUTED\"\n\ntask greet\n  do\n    say \"EXECUTED TWICE\"\n\nfn main\n  greet()\n",
    )
    .expect("write program");

    let check = forge(&dir, &["check", "dup.forge"]);
    assert_eq!(check.status.code(), Some(1), "{}", stderr_of(&check));
    let stderr = stderr_of(&check);
    assert!(
        stderr.contains("[E170]")
            && stderr.contains("duplicate task `greet`")
            && stderr.contains("first declared at line 1"),
        "check stderr: {stderr}"
    );

    let run = forge(&dir, &["run", "dup.forge"]);
    assert_eq!(run.status.code(), Some(1), "{}", stderr_of(&run));
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        !stdout.contains("EXECUTED"),
        "run executed the refused program: {stdout}"
    );
    let stderr = stderr_of(&run);
    assert!(
        stderr.contains("[E170]") && stderr.contains("nothing was executed"),
        "run stderr: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_merge_names_a_same_file_conflict_once() {
    let dir = scratch_dir();
    std::fs::write(dir.join("dup.forge"), "system one\n\nsystem one\n").expect("write program");

    let output = forge(&dir, &["check", "--merge", "dup.forge"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr_of(&output));
    let stderr = stderr_of(&output);
    assert_eq!(
        stderr
            .matches("multiple `system` declarations found")
            .count(),
        1,
        "duplicate system reported more than once: {stderr}"
    );
    assert!(
        !stderr.contains("dup.forge and dup.forge"),
        "same file named twice: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
