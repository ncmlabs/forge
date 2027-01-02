// File and process operations of an isolated agent run in its worktree (#902).
//
// Each path runs the real `forge` binary in a temporary git project. The
// isolated child writes or reads through one operation, and the test checks
// that the file lands in the worktree (never the main checkout). A control
// test without `isolate` checks the same operations keep using the main
// checkout.

use std::path::Path;
use std::process::{Command, Output};

const ADAPTER: &str = r#"[adapter]
name = "fixture"
command = "sh"
args = ['-c', 'printf session > session-marker.txt && printf "{\"result\":\"%s\"}" "$(pwd -P)"']
output_format = "json"
prompt_delivery = "stdin"

[adapter.result_mapping]
plan = "result"
"#;

fn write_project(program: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir_all(dir.path().join("sub")).expect("create sub dir");
    std::fs::write(dir.path().join("sub/keep.txt"), "keep").expect("write sub file");
    let adapter_dir = dir.path().join("adapters/fixture");
    std::fs::create_dir_all(&adapter_dir).expect("create adapter dir");
    std::fs::write(adapter_dir.join("ADAPTER.toml"), ADAPTER).expect("write adapter");
    std::fs::write(
        dir.path().join("forge.project.toml"),
        "[project]\nname = \"isolated-worktree-fixture\"\nversion = \"0.1.0\"\n\n\
         [build]\nentry = \"main.forge\"\n",
    )
    .expect("write manifest");
    std::fs::write(dir.path().join("main.forge"), program).expect("write program");
    std::fs::write(
        dir.path().join("forge.config.toml"),
        "[llm]\ndefault = \"mock\"\n\n[providers.mock]\ntype = \"mock\"\n",
    )
    .expect("write config");
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "forge-test@example.invalid"]);
    run_git(dir, &["config", "user.name", "forge test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "seed"]);
}

fn run_forge(dir: &Path) -> Output {
    let config = dir.join("forge.config.toml");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(dir)
        .args(["run", "--json", "--manifest", "forge.project.toml"])
        .env("HOME", dir)
        .env("FORGE_CONFIG", &config)
        .env_remove("FORGE_APP_CONFIG")
        .env_remove("FORGE_MOCK")
        .env_remove("FORGE_BUDGET")
        .env_remove("FORGE_PROVIDER")
        .env_remove("FORGE_OUTPUT")
        .env_remove("FORGE_TRACE")
        .env_remove("FORGE_STORAGE_ROOT");
    cmd.output().expect("run forge binary")
}

fn assert_success(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "run failed\nstdout: {stdout}\nstderr: {stderr}"
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON envelope ({e}): {stdout}"))
}

fn output_lines(doc: &serde_json::Value) -> Vec<String> {
    doc["data"]["output"]
        .as_array()
        .expect("output array")
        .iter()
        .filter_map(|line| line.as_str().map(str::to_string))
        .collect()
}

/// Whether `line` is `prefix` and then the path of `branch`'s worktree directly
/// under the main checkout. The path itself is not compared, because a shell on
/// Windows spells it differently.
fn is_worktree_line(line: &str, prefix: &str, branch: &str) -> bool {
    line.starts_with(prefix)
        && line.ends_with(&format!("/.forge-data/worktrees/{branch}"))
        && line.matches("/worktrees/").count() == 1
}

fn assert_has_line(doc: &serde_json::Value, expected: &str) {
    let lines = output_lines(doc);
    assert!(
        lines.iter().any(|line| line == expected),
        "missing output line {expected:?} in {lines:?}: {doc}"
    );
}

#[test]
fn command_and_relative_in_run_in_the_worktree() {
    let program = r#"agent child
  on start
    a = command ["sh", "-c", "touch command-marker.txt"]
    b = command ["sh", "-c", "touch relative-in.txt"] in "sub"
    check = command ["sh", "-c", "test -f command-marker.txt && test -f sub/relative-in.txt && printf ok"]
    say "command:{check.stdout}"

fn main
  spawn child as "c"
      isolate worktree "902-command-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "command:ok");
    assert!(
        !dir.path().join("command-marker.txt").exists(),
        "command wrote its marker in the main checkout"
    );
    assert!(
        !dir.path().join("sub/relative-in.txt").exists(),
        "`in \"sub\"` wrote relative to the main checkout"
    );
}

#[test]
fn exec_runs_in_the_worktree() {
    let program = r#"agent child
  on start
    r = exec "printf exec > exec-marker.txt"
    check = command ["sh", "-c", "test -f exec-marker.txt && printf ok"]
    say "exec:{check.stdout}"

fn main
  spawn child as "c"
      isolate worktree "902-exec-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "exec:ok");
    assert!(
        !dir.path().join("exec-marker.txt").exists(),
        "exec wrote its marker in the main checkout"
    );
}

#[test]
fn file_read_resolves_in_the_worktree_and_keeps_the_written_path_in_errors() {
    let program = r#"#! boundary: server

use
  file.read

agent child
  on start
    setup = command ["sh", "-c", "printf from-worktree > read-marker.txt"]
    text = file.read("read-marker.txt")
    missing = file.read("absent-902.txt")
    say "read:{text}"
    say "missing:{missing}"

fn main
  spawn child as "c"
      isolate worktree "902-file-read-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "read:from-worktree");
    assert!(
        !dir.path().join("read-marker.txt").exists(),
        "file.read resolved its marker in the main checkout"
    );
    let lines = output_lines(&doc);
    let missing = lines
        .iter()
        .find(|line| line.starts_with("missing:"))
        .unwrap_or_else(|| panic!("missing line in {lines:?}"));
    assert!(
        missing.contains("file.read('absent-902.txt')"),
        "error must show the path as written: {missing}"
    );
    assert!(
        !missing.contains("worktrees"),
        "error must not leak the resolved worktree path: {missing}"
    );
}

#[test]
fn file_write_resolves_in_the_worktree_and_absolute_paths_stay_unchanged() {
    let dir = write_project("");
    init_git_repo(dir.path());
    let absolute = dir
        .path()
        .join("absolute-marker.txt")
        .to_string_lossy()
        .replace('\\', "/");
    let program = format!(
        r#"#! boundary: server

use
  file.write

agent child
  on start
    r = file.write("write-marker.txt", "written")
    abs = file.write("{absolute}", "absolute")
    check = command ["sh", "-c", "cat write-marker.txt && printf ok"]
    say "write:{{r}}:{{abs}}:{{check.stdout}}"

fn main
  spawn child as "c"
      isolate worktree "902-file-write-worktree"
"#
    );
    std::fs::write(dir.path().join("main.forge"), program).expect("write program");
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "write:ok:ok:writtenok");
    assert!(
        !dir.path().join("write-marker.txt").exists(),
        "file.write wrote its relative marker in the main checkout"
    );
    assert!(
        dir.path().join("absolute-marker.txt").exists(),
        "an absolute path must stay as written"
    );
}

#[test]
fn task_called_by_isolated_agent_writes_in_the_worktree() {
    let program = r#"#! boundary: server

use
  file.write

task write_task
  do
    r = file.write("task-marker.txt", "task")
    say "task:{r}"
    give "task-done"

agent parent
  on start
    result = write_task()
    say "parent-task:{result}"

fn main
  spawn parent as "p"
      isolate worktree "902-task-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "task:ok");
    assert_has_line(&doc, "parent-task:task-done");
    assert!(
        !dir.path().join("task-marker.txt").exists(),
        "task file.write wrote in the main checkout"
    );
}

#[test]
fn pool_task_called_by_isolated_agent_writes_in_the_worktree() {
    let program = r#"#! boundary: server

use
  file.write

task pool_task
  do
    r = file.write("pool-marker.txt", "pool")
    say "pool-task:{r}"
    give "pool-done"

pool workers
  workers: pool_task * 1
  strategy: fastest

agent parent
  on start
    result = workers("run")
    say "parent-pool:{result}"

fn main
  spawn parent as "p"
      isolate worktree "902-pool-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "pool-task:ok");
    assert_has_line(&doc, "parent-pool:pool-done");
    assert!(
        !dir.path().join("pool-marker.txt").exists(),
        "pool task file.write wrote in the main checkout"
    );
}

#[test]
fn pool_agent_worker_of_isolated_agent_writes_in_the_worktree() {
    let program = r#"#! boundary: server

use
  file.write

agent worker
  on run
    r = file.write("pool-agent-marker.txt", "worker")
    say "pool-agent:{r}"
    give "pool-agent-done"

pool workers
  workers: worker * 1
  strategy: fastest

agent parent
  on start
    result = workers.send("run")
    say "parent-pool-agent:{result}"

fn main
  spawn parent as "p"
      isolate worktree "902-pool-agent-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "pool-agent:ok");
    assert_has_line(&doc, "parent-pool-agent:pool-agent-done");
    assert!(
        !dir.path().join("pool-agent-marker.txt").exists(),
        "pool agent worker file.write wrote in the main checkout"
    );
}

#[test]
fn session_without_isolate_inherits_the_worktree() {
    let program = r#"agent parent
  on start
    r = session "s" agent "fixture" prompt "p"
    say "session:{r}"

fn main
  spawn parent as "p"
      isolate worktree "902-session-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert!(
        output_lines(&doc).iter().any(|line| is_worktree_line(
            line,
            "session:",
            "902-session-worktree"
        )),
        "the session must run in the worktree: {doc}"
    );
    assert!(
        !dir.path().join("session-marker.txt").exists(),
        "session adapter wrote its marker in the main checkout"
    );
}

#[test]
fn spawned_child_without_isolate_inherits_the_worktree() {
    let program = r#"#! boundary: server

use
  file.write

agent grandchild
  on start
    r = file.write("grandchild-marker.txt", "grandchild")
    say "grandchild:{r}"
    d = file.write("grandchild.done", "done")

agent parent
  on start
    spawn grandchild as "g"
    wait_cmd = command ["sh", "-c", "i=0; while [ ! -f grandchild.done ] && [ $i -lt 40 ]; do sleep 0.05; i=$((i+1)); done; test -f grandchild.done && printf ready"] timeout 10s
    check = command ["sh", "-c", "test -f grandchild-marker.txt && printf ok"]
    keep = file.write("parent-marker.txt", "parent")
    check2 = command ["sh", "-c", "test -f .git && test -f parent-marker.txt && printf kept"]
    say "parent:{check.stdout}:{check2.stdout}"

fn main
  spawn parent as "p"
      isolate worktree "902-spawn-inherit-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "grandchild:ok");
    assert_has_line(&doc, "parent:ok:kept");
    assert!(
        !dir.path().join("grandchild-marker.txt").exists(),
        "inherited child file.write wrote in the main checkout"
    );
    assert!(
        !dir.path().join("parent-marker.txt").exists(),
        "parent file.write wrote in the main checkout"
    );
}

#[test]
fn nested_isolate_still_creates_its_worktree_under_the_main_checkout() {
    let program = r#"#! boundary: server

use
  file.write

agent inner
  on start
    r = file.write("nested-marker.txt", "nested")
    c = command ["sh", "-c", "pwd -P"]
    say "inner:{r}:{c.stdout}"

agent outer
  on start
    spawn inner as "i"
      isolate worktree "902-nested-isolate-inner"

fn main
  spawn outer as "o"
      isolate worktree "902-nested-isolate-outer"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert!(
        output_lines(&doc).iter().any(|line| is_worktree_line(
            line,
            "inner:ok:",
            "902-nested-isolate-inner"
        )),
        "the nested worktree must be directly under the main checkout: {doc}"
    );
    assert!(
        !dir.path().join("nested-marker.txt").exists(),
        "nested isolated child file.write wrote in the main checkout"
    );
}

#[test]
fn background_command_runs_in_the_worktree() {
    let program = r#"agent child
  on start
    handle = command ["sh", "-c", "touch background.txt"] in "sub" background true timeout 10s
    check = command ["sh", "-c", "i=0; until test -f sub/background.txt || test $i -ge 100; do sleep 0.1; i=$((i+1)); done; test -f sub/background.txt && printf ok"]
    say "background:{check.stdout}"

fn main
  spawn child as "c"
      isolate worktree "902-background-worktree"
"#;
    let dir = write_project(program);
    init_git_repo(dir.path());
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "background:ok");
    assert!(
        !dir.path().join("sub/background.txt").exists(),
        "the background command ran in the main checkout"
    );
}

/// The document is the worktree's; the store and the export on retire stay
/// where the program was started.
#[test]
fn learned_document_is_the_worktrees_and_the_export_outlives_it() {
    let program = r#"agent child
  knowledge store: "ks"
  on start
    c = command ["sh", "-c", "printf from-worktree > doc.txt"]
    learn from document("doc.txt")
    retire
      with knowledge export: "export.json"

fn main
  spawn child as "c"
      isolate worktree "902-document-worktree"
"#;
    let dir = write_project(program);
    std::fs::write(dir.path().join("doc.txt"), "from-main").expect("write document");
    init_git_repo(dir.path());
    assert_success(&run_forge(dir.path()));
    let export = std::fs::read_to_string(dir.path().join("export.json")).expect("read export");
    assert!(export.contains("from-worktree"), "{export}");
    assert!(!export.contains("from-main"), "{export}");
    assert!(
        export.contains("\"doc.txt\""),
        "the source is the path as written: {export}"
    );
}

#[test]
fn without_isolate_operations_stay_in_the_main_checkout() {
    let dir = write_project("");
    init_git_repo(dir.path());
    let program = r#"#! boundary: server

use
  file.read
  file.write

agent child
  on start
    w = file.write("control-write.txt", "control")
    back = file.read("control-write.txt")
    e = exec "printf control > control-exec.txt && printf done"
    c = command ["sh", "-c", "touch control-command.txt && printf ok"]
    s = session "s" agent "fixture" prompt "p"
    say "control:write:{w}:{back}"
    say "control:exec:{e}"
    say "control:command:{c.stdout}"
    say "control:session:{s}"

fn main
  spawn child as "c"
"#;
    std::fs::write(dir.path().join("main.forge"), program).expect("write program");
    let doc = assert_success(&run_forge(dir.path()));
    assert_has_line(&doc, "control:write:ok:control");
    assert_has_line(&doc, "control:exec:done");
    assert_has_line(&doc, "control:command:ok");
    assert!(
        !doc.to_string().contains(".forge-data/worktrees"),
        "nothing may run in a worktree without isolate: {doc}"
    );
    for name in [
        "control-write.txt",
        "control-exec.txt",
        "control-command.txt",
        "session-marker.txt",
    ] {
        assert!(
            dir.path().join(name).exists(),
            "without isolate {name} must stay in the main checkout"
        );
    }
}
