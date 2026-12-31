#!/usr/bin/env bash
# Reproduction command for the engineering-team proof (#574, #586).
#
# Runs every checked-in fixture under tests/fixtures/engineering_team/ twice
# from fresh temporary directories, compares each program's JSON output with
# its expected file, checks the compile-time and parse diagnostics, inspects
# the team trace, runs the five step scripts in both passes, and verifies that
# both passes produced the same observations.  Mock provider only: no network
# or provider credentials.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"

self_test_case() {
  local label="$1" stub_dir="$2" out="$3" rc=0 last
  PATH="$stub_dir:$PATH" bash "$SELF" >"$out" 2>&1 || rc=$?
  last="$(tail -n 1 "$out")"
  printf 'self-test: %s: exit=%d last=%s\n' "$label" "$rc" "$last"
  if [ "$rc" -eq 0 ]; then
    if [ "$last" != "PROOF OK (99 checks, 2 passes)" ]; then
      echo "self-test: $label: exit 0 without complete PROOF OK" >&2
      return 1
    fi
    return 0
  fi
  if ! grep -q '^proof: ' "$out"; then
    echo "self-test: $label: non-zero exit without a clear proof: message" >&2
    return 1
  fi
  if grep -q '^PROOF OK' "$out"; then
    echo "self-test: $label: partial PROOF OK printed on failure" >&2
    return 1
  fi
  return 0
}

self_test() {
  local real_date out1 out2
  SELF_TEST_TMP="$(mktemp -d)"
  trap 'rm -rf "$SELF_TEST_TMP"' EXIT
  local tmp="$SELF_TEST_TMP"
  real_date="$(command -v date)"
  mkdir -p "$tmp/stub1003N" "$tmp/stubbsd"
  printf '#!/bin/sh\necho 1003N\n' > "$tmp/stub1003N/date"
  cat > "$tmp/stubbsd/date" <<EOF
#!/bin/sh
if [ "\$1" = "+%s%3N" ]; then
  printf '%s3N\\n' "\$("$real_date" +%s)"
  exit 0
fi
exec "$real_date" "\$@"
EOF
  chmod +x "$tmp/stub1003N/date" "$tmp/stubbsd/date"
  out1="$tmp/stub1003N.out"
  out2="$tmp/stubbsd.out"
  self_test_case "date=1003N" "$tmp/stub1003N" "$out1"
  self_test_case "date=BSD-mimic" "$tmp/stubbsd" "$out2"
  echo "SELF-TEST OK"
}

if [ "${1:-}" = "--self-test" ]; then
  self_test
  exit 0
fi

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
unset FORGE_MOCK FORGE_APP_CONFIG FORGE_BUDGET FORGE_PROVIDER FORGE_TRACE FORGE_STORAGE_ROOT FORGE_OUTPUT

TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT
mkdir -p "$TMP_ROOT/home"
export HOME="$TMP_ROOT/home"

COUNT=0
PASS_DIR=""
CURRENT_PASS=0

REQUIRED_CHECKS=(
  "check:errors/illegal-transition.forge"
  "check:errors/unchecked-command.forge"
  "check:errors/unguarded-transition.forge"
  "check:gaps/budget.forge"
  "check:gaps/gate-alias.forge"
  "check:gaps/gate-branch.forge"
  "check:gaps/gate-parameter.forge"
  "check:gaps/gate-template.forge"
  "check:gaps/task-board.forge"
  "check:knowledge/other-scope.forge"
  "check:knowledge/recall.forge"
  "check:knowledge/same-scope.forge"
  "check:knowledge/seed.forge"
  "check:recovery/ladder.forge"
  "check:recovery/resume.forge"
  "check:recovery/retry-cap.forge"
  "check:team.forge"
  "check:verification.forge"
  "check:limit-error.forge"
  "knowledge:seed"
  "knowledge:recall"
  "knowledge:other-scope"
  "knowledge:same-scope"
  "knowledge:noseed-recall-differs"
  "run:verification.forge"
  "test:verification.forge"
  "run:gaps/gate-branch.forge"
  "gate-blocked:gaps/gate-alias.forge"
  "gate-blocked:gaps/gate-parameter.forge"
  "gate-blocked:gaps/gate-template.forge"
  "budget:priced-error"
  "budget:plain-mock-six-calls"
  "resume:no-storage-fresh"
  "retry-cap:trace"
  "team:seed"
  "team:run-output"
  "team:usage-matches-summary"
  "team:trace-one-restart"
  "team:trace-no-disconnect"
  "team:trace-no-channel-full"
  "team:replay"
  "team:replay-usage-zero"
  "team:noseed-output"
  "team:fixtures-no-marker"
  "steps:recovery/ladder.steps.txt"
  "steps:recovery/retry-cap.steps.txt"
  "steps:recovery/resume.steps.txt"
  "steps:gaps/budget.steps.txt"
  "steps:gaps/task-board.steps.txt"
)

new_workdir() {
  mktemp -d "$PASS_DIR/cwd.XXXXXX"
}

slug() {
  printf '%s' "$1" | tr -c 'A-Za-z0-9_.-' '_'
}

now_ms() {
  local ms
  ms="$(python3 -c 'import time; print(int(time.time()*1000))')" || return 1
  case "$ms" in
    ''|*[!0-9]*)
      echo "proof: invalid millisecond clock: $ms" >&2
      return 1
      ;;
  esac
  printf '%s\n' "$ms"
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
  printf '%s\n' "$name" >>"$PASS_DIR/ran"
  if "$@" >"$log" 2>&1; then
    printf 'ok %s\n' "$name"
  else
    printf 'FAIL %s\n' "$name"
    printf 'proof: failed check: %s (pass %s)\n' "$name" "$CURRENT_PASS" >&2
    sed 's/^/  /' "$log" >&2 || true
    exit 1
  fi
}

check_pass_coverage() {
  local pass="$1"
  local ran="$TMP_ROOT/pass$pass/ran" name missing=""
  for name in "${REQUIRED_CHECKS[@]}"; do
    if [ ! -f "$ran" ] || ! grep -Fxq -- "$name" "$ran"; then
      missing="${missing:+$missing, }$name"
    fi
  done
  if [ -n "$missing" ]; then
    printf 'FAIL pass:%s:missing-checks\n' "$pass"
    printf 'proof: failed check: pass %s did not run required checks: %s\n' \
      "$pass" "$missing" >&2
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

check_gate_blocked() {
  local rel="$1" out rc=0 work
  work="$(new_workdir)"
  out="$PASS_DIR/run-$(slug "$rel").json"
  (cd "$work" && timeout 60 "$FORGE" run "$ET_DIR/$rel" --json) >"$out" 2>&1 || rc=$?
  if [ "$rc" -ne 1 ]; then
    cat "$out"
    echo "forge run exit=$rc; expected blocked exit 1"
    return 1
  fi
  python3 - "$out" <<'PY'
import json
import sys

doc = json.load(open(sys.argv[1]))
data = doc.get("data", {})
codes = [
    d.get("code")
    for d in data.get("diagnostics", [])
    if isinstance(d, dict)
]
ok = (
    doc.get("status") == "error"
    and data.get("blocked") is True
    and data.get("output") == []
    and codes.count("E150") >= 1
)
print(f"status={doc.get('status')} blocked={data.get('blocked')} diagnostics={codes}")
if not ok:
    sys.exit(1)
PY
}

check_budget_priced_error() {
  local out trace rc=0 work
  work="$(new_workdir)"
  out="$work/out.json"
  trace="$work/trace.txt"
  (cd "$work" && timeout 60 env FORGE_CONFIG="$ET_DIR/gaps/budget.config.toml" \
    FORGE_TRACE=1 "$FORGE" run "$ET_DIR/gaps/budget.forge" --json) \
    >"$out" 2>"$trace" || rc=$?
  if [ "$rc" -ne 1 ]; then
    cat "$out" "$trace"
    echo "forge run exit=$rc; expected budget error exit 1"
    return 1
  fi
  python3 - "$out" "$trace" <<'PY'
import json
import sys

doc = json.load(open(sys.argv[1]))
data = doc.get("data", {})
summary = data.get("summary", {})
message = doc.get("error", {}).get("message") or ""
trace = open(sys.argv[2], encoding="utf-8").read().splitlines()
llm_calls = sum('"event":"llm_response"' in line for line in trace)
budget_events = sum('"event":"budget_exceeded"' in line for line in trace)
budget_escalations = sum(
    '"event":"ward_action"' in line
    and '"failure_type":"Budget"' in line
    and '"response":"Escalate"' in line
    for line in trace
)
ok = (
    doc.get("status") == "error"
    and doc.get("error", {}).get("type") == "runtime"
    and "budget exceeded:" in message
    and data.get("output") == []
    and summary.get("llm_calls") == 1
    and summary.get("warden_events") == 1
    and llm_calls == 1
    and budget_events == 1
    and budget_escalations == 1
)
print(
    f"status={doc.get('status')} llm_calls={summary.get('llm_calls')} "
    f"budget_events={budget_events} budget_escalations={budget_escalations}"
)
if not ok:
    print(f"error={doc.get('error')} trace_llm_calls={llm_calls}")
    sys.exit(1)
PY
}

check_budget_plain_mock() {
  local out err rc=0 work
  work="$(new_workdir)"
  out="$work/out.json"
  err="$work/err.txt"
  (cd "$work" && timeout 60 env FORGE_CONFIG="$ET_DIR/mock.config.toml" \
    "$FORGE" run "$ET_DIR/gaps/budget.forge" --json) >"$out" 2>"$err" || rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$out" "$err"
    echo "forge run exit=$rc; expected success with plain mock config"
    return 1
  fi
  python3 - "$out" "$ET_DIR/gaps/budget.expected.txt" <<'PY'
import json
import sys

doc = json.load(open(sys.argv[1]))
data = doc.get("data", {})
expected = open(sys.argv[2]).read().splitlines()
ok = (
    doc.get("status") == "success"
    and data.get("output") == expected
    and data.get("summary", {}).get("llm_calls") == 6
)
print(
    f"status={doc.get('status')} llm_calls={data.get('summary', {}).get('llm_calls')} "
    f"output_matches_expected={'yes' if data.get('output') == expected else 'no'}"
)
if not ok:
    sys.exit(1)
PY
}

check_resume_without_storage() {
  local work1 work2 out1 out2 err1 err2 rc1=0 rc2=0
  work1="$(new_workdir)"
  work2="$(new_workdir)"
  out1="$PASS_DIR/resume-nostore1.json"
  out2="$PASS_DIR/resume-nostore2.json"
  err1="$PASS_DIR/resume-nostore1.err"
  err2="$PASS_DIR/resume-nostore2.err"
  (cd "$work1" && timeout 60 env -u FORGE_STORAGE_ROOT \
    "$FORGE" run "$ET_DIR/recovery/resume.forge" --json) >"$out1" 2>"$err1" || rc1=$?
  (cd "$work2" && timeout 60 env -u FORGE_STORAGE_ROOT \
    "$FORGE" run "$ET_DIR/recovery/resume.forge" --json) >"$out2" 2>"$err2" || rc2=$?
  if [ "$rc1" -ne 0 ] || [ "$rc2" -ne 0 ]; then
    cat "$out1" "$err1" "$out2" "$err2"
    echo "forge run without storage exited $rc1/$rc2; expected 0/0"
    return 1
  fi
  python3 - "$out1" "$out2" <<'PY'
import json
import sys

expected = [
    "RUN_RESTORED|objective=|verified=|completions=0|lifecycle_before=waiting",
    "RUN_WROTE|objective=X1|verified=X2|completions=1|lifecycle_before=waiting",
]
out1 = json.load(open(sys.argv[1]))["data"]["output"]
out2 = json.load(open(sys.argv[2]))["data"]["output"]
ok = out1 == expected and out2 == expected
print(f"first_fresh={'yes' if out1 == expected else 'no'} second_fresh={'yes' if out2 == expected else 'no'}")
if not ok:
    print(f"first={out1}")
    print(f"second={out2}")
    sys.exit(1)
PY
}

check_retry_cap_trace() {
  local out trace rc=0 work start_ms end_ms elapsed_ms restarts escalations probes
  work="$(new_workdir)"
  out="$work/out.json"
  trace="$work/trace.txt"
  start_ms="$(now_ms)" || return 1
  (cd "$work" && timeout 10 env FORGE_TRACE=1 \
    "$FORGE" run "$ET_DIR/recovery/retry-cap.forge" --json) >"$out" 2>"$trace" || rc=$?
  end_ms="$(now_ms)" || return 1
  elapsed_ms=$((end_ms - start_ms))
  if [ "$rc" -ne 1 ]; then
    cat "$out" "$trace"
    echo "forge run exit=$rc; expected retry-limit exit 1"
    return 1
  fi
  restarts="$(grep '"event":"ward_action"' "$trace" | grep -c '"response":"Restart"' || true)"
  escalations="$(grep '"event":"ward_action"' "$trace" | grep -c '"response":"Escalate"' || true)"
  probes="$(grep -c 'half-open recovery\|died during recovery' "$trace" || true)"
  python3 - "$out" "$restarts" "$escalations" "$probes" "$elapsed_ms" <<'PY'
import json
import sys

doc = json.load(open(sys.argv[1]))
restarts, escalations, probes, elapsed_ms = map(int, sys.argv[2:6])
expected = "warden 'foreman': agent 'worker' failed 2 times within 10s; escalated"
message = doc.get("error", {}).get("message", "")
ok = (
    doc.get("status") == "error"
    and message == expected
    and restarts == 1
    and escalations == 1
    and probes == 0
    and elapsed_ms < 5000
)
print(
    f"status={doc.get('status')} restarts={restarts} escalations={escalations} "
    f"probes={probes} under_5s={'yes' if elapsed_ms < 5000 else 'no'} "
    f"error_matches_retry_limit={'yes' if message == expected else 'no'}"
)
if not ok:
    print(f"elapsed_ms={elapsed_ms} error={doc.get('error')}")
    sys.exit(1)
PY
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
ward_actions = []
identity_events = []
with open(sys.argv[2], encoding="utf-8") as f:
    for line in f:
        line = line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        events.append(event)
        kind = event.get("event")
        if kind == "ward_action":
            ward_actions.append(event)
        if kind in {
            "llm_request",
            "llm_response",
            "AgentStarted",
            "HandlerStarted",
            "HandlerCompleted",
            "StateTransition",
            "AgentShutdown",
            "agent_state_restored",
            "ward_action",
        }:
            identity_events.append(event)
    responses = [event for event in events if event.get("event") == "llm_response"]
calls = len(responses)
tokens_in = sum(int(event.get("tokens_in", 0)) for event in responses)
tokens_out = sum(int(event.get("tokens_out", 0)) for event in responses)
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

rows = summary.get("by_agent")
outside = summary.get("outside_agent")
row_keys = {
    "agent",
    "instance_id",
    "attempt",
    "llm_calls",
    "tokens_in",
    "tokens_out",
    "cost_usd",
    "confidence",
    "warden_events",
}
outside_keys = {
    "llm_calls",
    "tokens_in",
    "tokens_out",
    "cost_usd",
    "confidence",
    "warden_events",
}
if (
    not isinstance(rows, list)
    or not isinstance(outside, dict)
    or any(not isinstance(row, dict) or set(row) != row_keys for row in rows)
    or set(outside) != outside_keys
):
    print(f"unexpected summary buckets: rows={rows!r} outside={outside!r}")
    sys.exit(1)

buckets = rows + [outside]
folded = {
    key: sum(int(bucket[key]) for bucket in buckets)
    for key in ["llm_calls", "tokens_in", "tokens_out", "warden_events"]
}
folded_cost = 0.0
for bucket in buckets:
    folded_cost += float(bucket["cost_usd"])
reconciles = (
    folded["llm_calls"] == summary["llm_calls"]
    and folded["tokens_in"] == summary["tokens_in"]
    and folded["tokens_out"] == summary["tokens_out"]
    and folded["warden_events"] == summary["warden_events"]
    and folded_cost == float(summary["cost_usd"])
)
print(f"by_agent_rows={len(rows)} outside_llm_calls={outside['llm_calls']}")
print(f"by_agent_warden_events={folded['warden_events']} reconciles={reconciles}")
if not reconciles or len(rows) != 6:
    print(f"per-agent reconciliation failed: folded={folded} cost={folded_cost}")
    sys.exit(1)

implementer_rows = {
    row["attempt"]: row for row in rows if row.get("agent") == "implementer"
}
if set(implementer_rows) != {1, 2}:
    print(f"implementer must have attempts 1 and 2: {implementer_rows!r}")
    sys.exit(1)
first_id = implementer_rows[1]["instance_id"]
second_id = implementer_rows[2]["instance_id"]
first_events = [
    event
    for event in identity_events
    if event.get("agent") == "implementer" and event.get("attempt") == 1
]
second_events = [
    event
    for event in identity_events
    if event.get("agent") == "implementer" and event.get("attempt") == 2
]
lineage_ok = (
    isinstance(first_id, str)
    and isinstance(second_id, str)
    and first_id != second_id
    and bool(first_events)
    and bool(second_events)
    and all(
        event.get("instance_id") == first_id
        and "previous_instance_id" not in event
        for event in first_events
    )
    and all(
        event.get("instance_id") == second_id
        and event.get("previous_instance_id") == first_id
        for event in second_events
    )
)
ward_actions_for_implementer = [
    event for event in ward_actions if event.get("agent") == "implementer"
]
ward_action_ok = (
    len(ward_actions_for_implementer) == 1
    and ward_actions_for_implementer[0].get("attempt") == 1
    and ward_actions_for_implementer[0].get("instance_id") == first_id
    and "previous_instance_id" not in ward_actions_for_implementer[0]
    and implementer_rows[1]["warden_events"] == 1
    and implementer_rows[2]["warden_events"] == 0
)
print(f"implementer_attempts={sorted(implementer_rows)}")
print(f"implementer_attempt_2_previous_matches={lineage_ok}")
print(
    "ward_action_implementer_attempt="
    f"{ward_actions_for_implementer[0].get('attempt') if ward_actions_for_implementer else None} "
    f"ward_action_first_instance={ward_action_ok}"
)
if not lineage_ok:
    print("restarted implementer lineage does not match attempt 1")
    sys.exit(1)
if not ward_action_ok:
    print(f"ward_action does not carry the first implementer instance: {ward_actions_for_implementer!r}")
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
      gaps/gate-alias.forge|gaps/gate-parameter.forge|gaps/gate-template.forge)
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
    gaps/gate-branch.forge
  do
    check "run:$rel" run_json_compare "$rel"
    if [ -f "$ET_DIR/$rel.fixtures.json" ]; then
      check "test:$rel" run_replay "$rel"
    fi
  done

  for rel in \
    gaps/gate-alias.forge \
    gaps/gate-parameter.forge \
    gaps/gate-template.forge
  do
    # Negative control: with the old gate bypass the run succeeded (exit 0)
    # and printed verified; it now fails as a blocked run.
    check "gate-blocked:$rel" check_gate_blocked "$rel"
  done
  check "budget:priced-error" check_budget_priced_error
  check "budget:plain-mock-six-calls" check_budget_plain_mock
  check "resume:no-storage-fresh" check_resume_without_storage
  check "retry-cap:trace" check_retry_cap_trace

  dir="$PASS_DIR/team"
  mkdir -p "$dir"
  check "team:seed" run_knowledge "$dir" seed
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
    recovery/retry-cap.steps.txt \
    recovery/resume.steps.txt \
    gaps/budget.steps.txt \
    gaps/task-board.steps.txt
  do
    check "steps:$rel" run_steps "$rel"
  done
}

run_pass 1
check_pass_coverage 1
run_pass 2
check_pass_coverage 2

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
