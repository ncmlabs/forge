#!/usr/bin/env bash
# Reproduction command for the engineering-team proof (#574, #586).
#
# Runs every checked-in fixture under tests/fixtures/engineering_team/ twice
# from fresh temporary directories, compares each program's JSON output with
# its expected file, checks the compile-time and parse diagnostics, inspects
# the team trace, runs the five step scripts (the 45-second retry-cap probe in
# the first pass only), and verifies that both passes produced the same
# observations.  Mock provider only: no network or provider credentials.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

ET_DIR="${ET_DIR:-$ROOT/tests/fixtures/engineering_team}"
FORGE="${FORGE:-$ROOT/target/debug/forge}"

if [ ! -d "$ET_DIR" ]; then
  echo "proof: ET_DIR does not exist: $ET_DIR" >&2
  exit 1
fi
ET_DIR="$(cd "$ET_DIR" && pwd)"

if [ ! -x "$FORGE" ]; then
  echo "proof: forge binary not found: $FORGE (run cargo build first)" >&2
  exit 1
fi
FORGE="$(cd "$(dirname "$FORGE")" && pwd)/$(basename "$FORGE")"
if [ ! -f "$ET_DIR/mock.config.toml" ]; then
  echo "proof: mock config not found: $ET_DIR/mock.config.toml" >&2
  exit 1
fi

export FORGE_CONFIG="$ET_DIR/mock.config.toml"
unset FORGE_MOCK FORGE_APP_CONFIG FORGE_BUDGET FORGE_PROVIDER FORGE_TRACE FORGE_STORAGE_ROOT

TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT
mkdir -p "$TMP_ROOT/home"
export HOME="$TMP_ROOT/home"

COUNT=0
PASS_DIR=""
CURRENT_PASS=0

new_workdir() {
  mktemp -d "$PASS_DIR/cwd.XXXXXX"
}

slug() {
  printf '%s' "$1" | tr -c 'A-Za-z0-9_.-' '_'
}

# One small check helper: run the predicate with output captured for the
# two-pass comparison, print ok/FAIL, and stop on the first failure.
check() {
  local name="$1"
  shift
  local key log
  key="$(slug "$name")"
  log="$PASS_DIR/obs/$key"
  COUNT=$((COUNT + 1))
  if "$@" >"$log" 2>&1; then
    printf 'ok %s\n' "$name"
  else
    printf 'FAIL %s\n' "$name"
    printf 'proof: failed check: %s (pass %s)\n' "$name" "$CURRENT_PASS" >&2
    sed 's/^/  /' "$log" >&2 || true
    exit 1
  fi
}

compare_json_to_file() {
  python3 - "$1" "$2" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    doc = json.load(f)
out = doc.get("data", {}).get("output")
if not isinstance(out, list) or not all(isinstance(line, str) for line in out):
    print(f"unexpected data.output: {out!r}")
    sys.exit(1)
actual = "\n".join(out) + ("\n" if out else "")
with open(sys.argv[2], encoding="utf-8") as f:
    expected = f.read()
if actual != expected:
    print("expected:")
    print(expected, end="")
    print("actual:")
    print(actual, end="")
    print(f"expected_repr={expected!r}")
    print(f"actual_repr={actual!r}")
    sys.exit(1)
print(actual, end="")
PY
}

check_file_ok() {
  local rel="$1" out rc=0 work
  work="$(new_workdir)"
  out="$PASS_DIR/check-$(slug "$rel").log"
  (cd "$work" && timeout 60 "$FORGE" check "$ET_DIR/$rel") >"$out" 2>&1 || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$out"
    echo "forge check exit=$rc"
    return 1
  fi
  echo "rc=0"
}

check_file_error() {
  local rel="$1" expected out rc=0 work
  expected="$(head -n 1 "$ET_DIR/$rel" | grep -oE 'E[0-9]{3}' | head -n 1 || true)"
  if [ -z "$expected" ]; then
    echo "no E-code named in the header of $rel"
    return 1
  fi
  work="$(new_workdir)"
  out="$PASS_DIR/check-$(slug "$rel").log"
  (cd "$work" && timeout 60 "$FORGE" check "$ET_DIR/$rel") >"$out" 2>&1 || rc=$?
  if [ "$rc" -ne 1 ]; then
    cat "$out"
    echo "forge check exited $rc; expected exit 1 with [$expected]"
    return 1
  fi
  if ! grep -q "\[$expected\]" "$out"; then
    cat "$out"
    echo "expected diagnostic [$expected], exit=$rc"
    return 1
  fi
  echo "rc=$rc code=$expected"
}

check_resume() {
  local out="$PASS_DIR/check-resume.log" rc=0 codes work
  work="$(new_workdir)"
  (cd "$work" && timeout 60 "$FORGE" check "$ET_DIR/recovery/resume.forge") >"$out" 2>&1 || rc=$?
  if [ "$rc" -ne 2 ]; then
    cat "$out"
    echo "expected exit 2 with W041, got $rc"
    return 1
  fi
  codes="$(grep -oE '\[(E|W)[0-9]{3}\]' "$out" | sort -u | tr '\n' ' ' || true)"
  if [ "$codes" != "[W041] " ]; then
    cat "$out"
    echo "expected only [W041], got: $codes"
    return 1
  fi
  echo "rc=2 warning=W041"
}

check_limit_error() {
  local copy out rc=0 work
  work="$(new_workdir)"
  copy="$work/limit-error.forge"
  out="$PASS_DIR/limit-error.out"
  cp "$ET_DIR/knowledge/limit-error.forge.txt" "$copy"
  (cd "$work" && timeout 60 "$FORGE" check "$copy") >"$out" 2>&1 || rc=$?
  if [ "$rc" -ne 1 ]; then
    cat "$out"
    echo "forge check exited $rc; expected exit 1 with a parse error"
    return 1
  fi
  if ! grep -q 'parse error' "$out"; then
    cat "$out"
    echo "missing parse error (exit=$rc)"
    return 1
  fi
  echo "rc=$rc parse_error=yes"
}

fresh_store_cwd() {
  local store_root="$1" work
  work="$(new_workdir)"
  mkdir -p "$store_root/ks"
  ln -s "$store_root/ks" "$work/ks"
  printf '%s\n' "$work"
}

stage_team_cwd() {
  local dir="$1" with_store="$2" work
  work="$(new_workdir)"
  ln -s "$ET_DIR/artifacts" "$work/artifacts"
  if [ "$with_store" = yes ]; then
    mkdir -p "$dir/ks"
    ln -s "$dir/ks" "$work/ks"
  fi
  printf '%s\n' "$work"
}

run_knowledge() {
  local dir="$1" name="$2" rc=0 out err work
  out="$dir/$name.json"
  err="$dir/$name.err"
  work="$(fresh_store_cwd "$dir")"
  (cd "$work" && timeout 60 "$FORGE" run "$ET_DIR/knowledge/$name.forge" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "forge run exit=$rc"
    return 1
  fi
  compare_json_to_file "$out" "$ET_DIR/knowledge/$name.expected.txt"
}

noseed_recall_differs() {
  local dir="$1" rc=0 out err work
  out="$dir/recall.json"
  err="$dir/recall.err"
  work="$(new_workdir)"
  (cd "$work" && timeout 60 "$FORGE" run "$ET_DIR/knowledge/recall.forge" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "forge run exit=$rc"
    return 1
  fi
  python3 - "$out" "$ET_DIR/knowledge/recall.expected.txt" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    doc = json.load(f)
out = doc.get("data", {}).get("output")
if not isinstance(out, list) or not all(isinstance(line, str) for line in out):
    print(f"unexpected data.output: {out!r}")
    sys.exit(1)
actual = "\n".join(out) + ("\n" if out else "")
with open(sys.argv[2], encoding="utf-8") as f:
    expected = f.read()
print(actual, end="")
if actual == expected:
    print("no-seed recall unexpectedly matches the seeded expectation")
    sys.exit(1)
PY
}

run_json_compare() {
  local rel="$1" rc=0 out err work
  out="$PASS_DIR/run-$(slug "$rel").json"
  err="$PASS_DIR/run-$(slug "$rel").err"
  work="$(new_workdir)"
  (cd "$work" && timeout 60 "$FORGE" run "$ET_DIR/$rel" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "forge run exit=$rc"
    return 1
  fi
  compare_json_to_file "$out" "$ET_DIR/${rel%.forge}.expected.txt"
}

run_replay() {
  local rel="$1" out rc=0 work
  out="$PASS_DIR/test-$(slug "$rel").out"
  work="$(new_workdir)"
  (cd "$work" && timeout 60 "$FORGE" test "$ET_DIR/$rel" \
    --expect "$ET_DIR/${rel%.forge}.expected.txt") >"$out" 2>&1 || rc=$?
  cat "$out"
  if [ "$rc" -ne 0 ]; then
    echo "forge test exit=$rc"
    return 1
  fi
}

team_seed() {
  local dir="$1" rc=0 out="$1/seed.json" err="$1/seed.err" work
  work="$(fresh_store_cwd "$dir")"
  (cd "$work" && timeout 60 "$FORGE" run "$ET_DIR/knowledge/seed.forge" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "seed exit=$rc"
    return 1
  fi
  compare_json_to_file "$out" "$ET_DIR/knowledge/seed.expected.txt"
}

team_run_with_trace() {
  local dir="$1" rc=0 out="$1/team.json" err="$1/trace.txt" work
  work="$(stage_team_cwd "$dir" yes)"
  (cd "$work" && env FORGE_TRACE=1 timeout 60 "$FORGE" run "$ET_DIR/team.forge" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "team run exit=$rc"
    return 1
  fi
  compare_json_to_file "$out" "$ET_DIR/team.expected.txt"
}

team_usage_reconciles() {
  local dir="$1"
  python3 - "$dir/team.json" "$dir/trace.txt" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    summary = json.load(f)["data"]["summary"]
events = []
with open(sys.argv[2], encoding="utf-8") as f:
    for line in f:
        line = line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("event") == "llm_response":
            events.append(event)
calls = len(events)
tokens_in = sum(int(event.get("tokens_in", 0)) for event in events)
tokens_out = sum(int(event.get("tokens_out", 0)) for event in events)
print(f"trace_calls={calls} summary_llm_calls={summary['llm_calls']}")
print(f"trace_tokens_in={tokens_in} summary_tokens_in={summary['tokens_in']}")
print(f"trace_tokens_out={tokens_out} summary_tokens_out={summary['tokens_out']}")
if (
    calls != summary["llm_calls"]
    or tokens_in != summary["tokens_in"]
    or tokens_out != summary["tokens_out"]
    or calls == 0
    or tokens_in == 0
    or tokens_out == 0
):
    print("fresh team usage mismatch or zero tokens")
    sys.exit(1)
PY
}

team_trace_restarts() {
  local trace="$1/trace.txt" count
  count="$(grep '"event":"ward_action"' "$trace" \
    | grep -c '"response":"Restart"' || true)"
  echo "ward_restart=$count"
  [ "$count" -eq 1 ]
}

team_trace_no_disconnect() {
  local trace="$1/trace.txt" count
  count="$(grep -c 'subscriber disconnected' "$trace" || true)"
  echo "subscriber_disconnected=$count"
  [ "$count" -eq 0 ]
}

team_trace_no_channel_full() {
  local trace="$1/trace.txt" count
  count="$(grep -c 'channel full' "$trace" || true)"
  echo "channel_full=$count"
  [ "$count" -eq 0 ]
}

team_replay() {
  local dir="$1" rc=0 out="$1/replay.out" work
  work="$(stage_team_cwd "$dir" yes)"
  (cd "$work" && timeout 60 "$FORGE" test "$ET_DIR/team.forge" \
    --expect "$ET_DIR/team.expected.txt") >"$out" 2>&1 || rc=$?
  cat "$out"
  if [ "$rc" -ne 0 ]; then
    echo "team replay exit=$rc"
    return 1
  fi
}

team_replay_usage_zero() {
  local dir="$1" rc=0 out="$1/replay-usage.json" err="$1/replay-usage.err" work
  work="$(stage_team_cwd "$dir" yes)"
  (cd "$work" && timeout 60 "$FORGE" test "$ET_DIR/team.forge" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "team replay usage run exit=$rc"
    return 1
  fi
  python3 - "$out" "$ET_DIR/team.expected.txt" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    doc = json.load(f)
data = doc.get("data", {})
summary = data.get("summary")
if not isinstance(summary, dict):
    print(f"replay output does not expose data.summary: {doc!r}")
    sys.exit(1)
output = data.get("output")
if not isinstance(output, list) or not all(isinstance(line, str) for line in output):
    print(f"unexpected data.output: {output!r}")
    sys.exit(1)
actual = "\n".join(output) + ("\n" if output else "")
with open(sys.argv[2], encoding="utf-8") as f:
    expected = f.read()
if actual != expected:
    print("replay output mismatch")
    print(f"expected={expected!r}")
    print(f"actual={actual!r}")
    sys.exit(1)
print(f"replay_llm_calls={summary['llm_calls']}")
print(f"replay_tokens_in={summary['tokens_in']}")
print(f"replay_tokens_out={summary['tokens_out']}")
print(f"replay_cost_usd={summary['cost_usd']}")
if (
    summary["llm_calls"] <= 0
    or summary["tokens_in"] != 0
    or summary["tokens_out"] != 0
    or summary["cost_usd"] != 0
):
    print("replay usage must report zero tokens and cost with at least one call")
    sys.exit(1)
PY
}

team_noseed() {
  local dir="$1" rc=0 out="$1/team.json" err="$1/err" work
  mkdir -p "$dir"
  work="$(stage_team_cwd "$dir" no)"
  (cd "$work" && timeout 60 "$FORGE" run "$ET_DIR/team.forge" --json) \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$err"
    echo "noseed team run exit=$rc"
    return 1
  fi
  compare_json_to_file "$out" "$ET_DIR/team.noseed.expected.txt"
}

team_fixtures_no_marker() {
  if grep -q 'ZX-MARKER-574' "$ET_DIR/team.forge.fixtures.json"; then
    echo "found ZX-MARKER-574 in team.forge.fixtures.json"
    return 1
  fi
  echo "marker_absent=yes"
}

run_steps() {
  local rel="$1" out rc=0
  out="$(ET_DIR="$ET_DIR" FORGE="$FORGE" timeout 120 bash "$ET_DIR/$rel" 2>&1)" || rc=$?
  printf '%s\n' "$out"
  if [ "$rc" -ne 0 ]; then
    echo "steps exit=$rc"
    return 1
  fi
}

run_pass() {
  local pass="$1" file rel name dir
  CURRENT_PASS="$pass"
  PASS_DIR="$TMP_ROOT/pass$pass"
  mkdir -p "$PASS_DIR/obs" "$PASS_DIR/knowledge" "$PASS_DIR/knowledge-noseed"
  printf '== pass %s ==\n' "$pass"

  while IFS= read -r file; do
    rel="${file#"$ET_DIR"/}"
    case "$rel" in
      errors/*.forge)
        check "check:$rel" check_file_error "$rel"
        ;;
      recovery/resume.forge)
        check "check:$rel" check_resume
        ;;
      *)
        check "check:$rel" check_file_ok "$rel"
        ;;
    esac
  done < <(find "$ET_DIR" -type f -name '*.forge' | sort)

  check "check:limit-error.forge" check_limit_error

  for name in seed recall other-scope same-scope; do
    check "knowledge:$name" run_knowledge "$PASS_DIR/knowledge" "$name"
  done
  check "knowledge:noseed-recall-differs" \
    noseed_recall_differs "$PASS_DIR/knowledge-noseed"

  for rel in \
    verification.forge \
    gaps/gate-alias.forge \
    gaps/gate-parameter.forge \
    gaps/gate-template.forge \
    gaps/gate-branch.forge
  do
    check "run:$rel" run_json_compare "$rel"
    if [ -f "$ET_DIR/$rel.fixtures.json" ]; then
      check "test:$rel" run_replay "$rel"
    fi
  done

  dir="$PASS_DIR/team"
  mkdir -p "$dir"
  check "team:seed" team_seed "$dir"
  check "team:run-output" team_run_with_trace "$dir"
  check "team:usage-matches-summary" team_usage_reconciles "$dir"
  check "team:trace-one-restart" team_trace_restarts "$dir"
  check "team:trace-no-disconnect" team_trace_no_disconnect "$dir"
  check "team:trace-no-channel-full" team_trace_no_channel_full "$dir"
  check "team:replay" team_replay "$dir"
  check "team:replay-usage-zero" team_replay_usage_zero "$dir"
  check "team:noseed-output" team_noseed "$PASS_DIR/team-noseed"
  check "team:fixtures-no-marker" team_fixtures_no_marker

  for rel in \
    recovery/ladder.steps.txt \
    recovery/resume.steps.txt \
    gaps/budget.steps.txt \
    gaps/task-board.steps.txt
  do
    check "steps:$rel" run_steps "$rel"
  done
  if [ "$pass" -eq 1 ]; then
    check "steps:recovery/retry-cap.steps.txt" run_steps "recovery/retry-cap.steps.txt"
  else
    printf 'skip steps:recovery/retry-cap.steps.txt (first pass only; ~45 s)\n'
  fi
}

run_pass 1
run_pass 2

COMPARE_FAILED=0
for f in "$TMP_ROOT/pass1/obs/"*; do
  b="$(basename "$f")"
  [ -f "$TMP_ROOT/pass2/obs/$b" ] || continue
  if ! cmp -s "$f" "$TMP_ROOT/pass2/obs/$b"; then
    printf 'FAIL two-pass:%s\n' "$b"
    diff -u "$f" "$TMP_ROOT/pass2/obs/$b" >&2 || true
    COMPARE_FAILED=1
  fi
done
if [ "$COMPARE_FAILED" -ne 0 ]; then
  printf 'proof: failed check: two passes produced different outputs\n' >&2
  exit 1
fi
COUNT=$((COUNT + 1))
printf 'ok two-pass:outputs-match\n'
printf 'PROOF OK (%d checks, 2 passes)\n' "$COUNT"
