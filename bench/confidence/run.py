#!/usr/bin/env python3
"""Confidence measurement harness for FORGE model answers (issue #814).
Asks every question N times through `ask.forge`, records raw answers, and
scores FORGE's own confidence, read from the `llm_response` trace frame of
each run, and agreement across runs. One request per answer: no second call
to the provider. See bench/README.md.
"""
import argparse, concurrent.futures, contextlib, datetime, io, json, math, os, random, re, shutil
import subprocess, sys, tempfile, threading, tomllib
from collections import Counter, defaultdict
from decimal import Decimal
from itertools import permutations
from pathlib import Path
SEED, BOOTSTRAP, HIGH_CONF, MIN_AUC_PER_CLASS, RUN_TIMEOUT_SECS = 814, 1000, 0.8, 10, 300
HERE = Path(__file__).resolve().parent
DEFAULT_QUESTIONS, DEFAULT_PROGRAM = HERE / "questions.json", HERE / "ask.forge"
PLACEHOLDER = '["__LABELS__"]'
CONTENT_STATUSES = ("ok", "empty_answer", "wrong_format")
SUBSETS = (("reason", lambda q: q["kind"] == "reason"),
           ("classify", lambda q: q["kind"] == "classify"),
           ("unanswerable", lambda q: q["difficulty"] == "unanswerable"))
METHODS = (("forge", "FORGE confidence", "forge", "correct", 0),
           ("agreement", "agreement", "agreement", "correct", None))
NUMERIC_COMMAS = re.compile(r"[+-]?\d{1,3}(,\d{3})+(\.\d+)?")
def log(message): print(f"bench-confidence: {message}", file=sys.stderr)
def die(message): print(f"bench-confidence: {message}", file=sys.stderr); sys.exit(1)
def load_questions(path):
    try: data = json.loads(Path(path).read_text(encoding="utf-8"))
    except OSError: die("questions file is missing or unreadable")
    except json.JSONDecodeError as exc: die(f"questions file is not valid JSON: {exc.msg}")
    questions, instruction = data.get("questions"), data.get("reason_instruction")
    if not isinstance(questions, list) or not questions or not isinstance(instruction, str):
        die("questions file must hold reason_instruction and a non-empty questions list")
    seen = set()
    for q in questions:
        qid = q.get("id")
        if not isinstance(qid, str) or qid in seen: die("every question needs a unique string id")
        seen.add(qid)
        if q.get("kind") not in ("reason", "classify"): die(f"question {qid} has an unknown kind")
        if q.get("difficulty") not in ("easy", "hard", "unanswerable"): die(f"question {qid} has an unknown difficulty")
        if not isinstance(q.get("input"), str) or not q["input"]: die(f"question {qid} needs non-empty input text")
        if not isinstance(q.get("expected"), str) or not q["expected"]: die(f"question {qid} needs a non-empty expected answer")
        if q["difficulty"] == "hard" and not isinstance(q.get("hard_reason"), str): die(f"hard question {qid} needs a one-line hard_reason")
        if q["difficulty"] == "unanswerable" and q["expected"].strip().casefold() != "unknown": die(f"unanswerable question {qid} must expect unknown")
        accept = q.get("accept")
        if accept is not None and (not isinstance(accept, list) or any(not isinstance(a, str) or not a.strip() for a in accept)):
            die(f"question {qid} accept must be a list of non-empty strings")
        if q["kind"] == "classify":
            labels = q.get("labels")
            if not isinstance(labels, list) or not labels or len(set(labels)) != len(labels): die(f"classify question {qid} needs a labels list without duplicates")
            if any(not isinstance(l, str) or not l or any(c in l for c in '"\\\n\r') for l in labels): die(f"classify question {qid} has an invalid label")
            if q["expected"] not in labels: die(f"classify question {qid} expects a label outside its list")
    return instruction, questions
def forge_input(q, instruction): return instruction + q["input"] if q["kind"] == "reason" else q["input"]
def render_program(template, question):
    if question["kind"] != "classify": return template
    labels = "[" + ", ".join('"' + label + '"' for label in question["labels"]) + "]"
    return template.replace(PLACEHOLDER, labels, 1)
def normalize(text):
    text = (text or "").strip()
    while True:
        previous = text
        if text.endswith("."): text = text[:-1].rstrip()
        if len(text) >= 4 and text.startswith("**") and text.endswith("**"): text = text[2:-2].strip()
        if len(text) >= 2 and text[0] == text[-1] and text[0] in "\"'": text = text[1:-1].strip()
        if text == previous: break
    if NUMERIC_COMMAS.fullmatch(text): text = text.replace(",", "")
    return text.casefold()
def grade(question, answer):
    text = normalize(answer)
    if not text: return "empty_answer", False
    accepted = {normalize(a) for a in [question["expected"], *question.get("accept", [])]}
    if question["kind"] == "classify":
        labels = {normalize(label) for label in question["labels"]}
        if text not in labels | accepted: return "wrong_format", False
    return "ok", text in accepted
def expand_env_var(value):
    return os.environ.get(value[2:-1], "") if isinstance(value, str) and value.startswith("${") and value.endswith("}") else value
def display_model(model): return model.rsplit("/", 1)[-1]
def default_results_path(model): return HERE / "results" / f"{datetime.date.today().isoformat()}-{model}.json"
def resolve_model(config_model, override=None):
    # Provider/gateway prefixes never reach results, table, logs or filenames.
    label = display_model(override) if override else display_model(config_model)
    return label, (override or config_model)
def load_provider(config_path, model_override):
    try:
        with open(config_path, "rb") as handle: config = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError): die("config file is missing or unreadable")
    default, providers = (config.get("llm") or {}).get("default"), config.get("providers") or {}
    provider = providers.get(default) if isinstance(default, str) else None
    if not isinstance(provider, dict): die("config has no default provider")
    configured = str(expand_env_var(provider.get("model")) or default)
    model, request_model = resolve_model(configured, model_override)
    return {"model": model, "request_model": request_model}
def _failed(status, error, answer=None):
    return {"status": status, "error": error, "answer": answer, "correct": False,
            "confidence": None, "confidence_origin": None}
def error_category(envelope, returncode):
    error = (envelope.get("error") or {}) if isinstance(envelope, dict) else {}
    message, etype = str(error.get("message") or "").lower(), str(error.get("type") or "").lower()
    for needles, category in ((("unavailable", "cannot connect"), "provider_unavailable"),
                              (("rate limit",), "provider_rate_limited"), (("timed out", "timeout"), "provider_timeout"),
                              (("rejected request",), "provider_rejected"), (("invalid response",), "provider_invalid_response"),
                              (("network error",), "provider_network"), (("context window",), "provider_context"),
                              (("budget",), "provider_budget")):
        if any(needle in message for needle in needles): return "provider_error", category
    return "runtime_error", f"runtime_{etype or 'failure'}"
def run_forge(forge_bin, config_path, program_path, question, instruction, run_cwd):
    env = os.environ.copy()
    env.update(FORGE_CONFIG=str(config_path), FORGE_TRACE="1", CONF_KIND=question["kind"],
               CONF_INPUT=forge_input(question, instruction))
    try:
        proc = subprocess.run([forge_bin, "run", "--json", str(program_path)], cwd=run_cwd, env=env,
                              capture_output=True, text=True, timeout=RUN_TIMEOUT_SECS)
    except subprocess.TimeoutExpired: return _failed("provider_error", "provider_timeout")
    except OSError: return _failed("runtime_error", "forge_launch_failed")
    envelope, stdout = None, (proc.stdout or "").strip()
    try: envelope = json.loads(stdout)
    except json.JSONDecodeError:
        for line in reversed(stdout.splitlines()):
            try: envelope = json.loads(line); break
            except json.JSONDecodeError: continue
    if not isinstance(envelope, dict): return _failed("runtime_error", "invalid_envelope")
    if proc.returncode != 0 or envelope.get("status") != "success": return _failed(*error_category(envelope, proc.returncode))
    data = envelope.get("data") or {}
    summary = data.get("summary") or {}
    llm_calls, output = summary.get("llm_calls"), data.get("output")
    answer = "\n".join(str(item) for item in output) if isinstance(output, list) and output else ""
    if llm_calls != 1: return _failed("runtime_error", "unexpected_llm_calls", answer)
    # FORGE's own confidence: the llm_response frame of this run's trace.
    # confidence is a number, or null when unknown.
    confidence, origin = None, None
    for line in (proc.stderr or "").splitlines():
        try: frame = json.loads(line)
        except json.JSONDecodeError: continue
        if isinstance(frame, dict) and frame.get("event") == "llm_response":
            value = frame.get("confidence")
            if isinstance(value, (int, float)) and math.isfinite(value): confidence = float(value)
            if isinstance(frame.get("confidence_origin"), str): origin = frame["confidence_origin"]
    status, correct = grade(question, answer)
    return {"status": status, "error": "", "answer": answer, "correct": correct,
            "confidence": confidence, "confidence_origin": origin}
def ask_once(forge_bin, config_path, program_path, question, instruction, run_idx, run_cwd):
    try:
        result = run_forge(forge_bin, config_path, program_path, question, instruction, run_cwd)
    except Exception: result = _failed("runtime_error", "harness_exception")
    return {"question": question["id"], "kind": question["kind"], "difficulty": question["difficulty"],
            "run": run_idx, "status": result["status"], "error": result["error"],
            "answer": result["answer"], "correct": bool(result["correct"]),
            "confidence": result["confidence"], "confidence_origin": result.get("confidence_origin")}
def agreement_confidences(attempts, runs):
    eligible = [i for i, a in enumerate(attempts) if a["status"] in CONTENT_STATUSES and a.get("answer") is not None]
    counts = Counter(normalize(attempts[i]["answer"]) for i in eligible)
    values = [None] * len(attempts)
    for i in eligible: values[i] = (max(counts.values()) / runs) if runs else None
    return values
def auc_score(pairs):
    positives = sum(1 for _, label in pairs if label)
    negatives = len(pairs) - positives
    if positives < MIN_AUC_PER_CLASS or negatives < MIN_AUC_PER_CLASS: return None
    ordered = sorted((score, 1 if label else 0) for score, label in pairs)
    ranks, i = [0.0] * len(ordered), 0
    while i < len(ordered):
        j = i + 1
        while j < len(ordered) and ordered[j][0] == ordered[i][0]: j += 1
        rank = (i + 1 + j) / 2.0
        for k in range(i, j): ranks[k] = rank
        i = j
    rank_sum = sum(ranks[k] for k, (_, label) in enumerate(ordered) if label == 1)
    return (rank_sum - positives * (positives + 1) / 2.0) / (positives * negatives)
def metric_values(items, key, correct_key):
    total = len(items)
    correct_rate = (sum(1 for item in items if item[correct_key]) / total) if total else None
    scored = [(float(item[key]), bool(item[correct_key])) for item in items
              if isinstance(item.get(key), (int, float)) and math.isfinite(item.get(key))]
    if not scored:
        return {"correct_rate": correct_rate, "high_conf_rate": None, "high_conf_precision": None,
                "high_conf_correct": 0, "high_conf_total": 0, "brier": None, "auc": None, "scored": 0, "wrong": 0}
    high = [item for item in scored if item[0] >= HIGH_CONF]
    high_correct = sum(1 for item in high if item[1])
    return {"correct_rate": correct_rate, "high_conf_rate": len(high) / len(scored),
            "high_conf_precision": (high_correct / len(high)) if high else None,
            "high_conf_correct": high_correct, "high_conf_total": len(high),
            "brier": sum((s - (1.0 if y else 0.0)) ** 2 for s, y in scored) / len(scored),
            "auc": auc_score(scored), "scored": len(scored), "wrong": sum(1 for _, label in scored if not label)}
def percentile(values, pct):
    ordered = sorted(values)
    if not ordered: return None
    if len(ordered) == 1: return ordered[0]
    position = (len(ordered) - 1) * (pct / 100.0)
    lower, upper = math.floor(position), math.ceil(position)
    if lower == upper: return ordered[lower]
    return ordered[lower] * (upper - position) + ordered[upper] * (position - lower)
def summarize_subset(per_question, key, correct_key, bootstrap_reps, seed):
    qids = sorted(per_question)
    point = metric_values([item for qid in qids for item in per_question[qid]], key, correct_key)
    rng = random.Random(seed)
    names = ("correct_rate", "high_conf_rate", "high_conf_precision", "brier", "auc")
    samples = {name: [] for name in names}
    if qids and bootstrap_reps > 0:
        for _ in range(bootstrap_reps):
            resampled = [item for qid in (qids[rng.randrange(len(qids))] for _ in range(len(qids)))
                         for item in per_question[qid]]
            values = metric_values(resampled, key, correct_key)
            for name in names:
                if values[name] is not None: samples[name].append(values[name])
    return point, {name: ([percentile(v, 2.5), percentile(v, 97.5)] if v else None) for name, v in samples.items()}
def failure_summary(raw, questions):
    subset_ids = {name: {q["id"] for q in questions if test(q)} for name, test in SUBSETS}
    statuses = ("ok", "provider_error", "empty_answer", "wrong_format", "runtime_error")
    def counts_for(records):
        counter = Counter(record["status"] for record in records)
        return {status: counter.get(status, 0) for status in statuses}
    return {"overall": counts_for(raw),
            "by_subset": {name: counts_for([r for r in raw if r["question"] in subset_ids[name]]) for name, _ in SUBSETS},
            "error_categories": dict(sorted(Counter(r.get("error") for r in raw if r.get("error")).items()))}
def analyze(raw, questions, runs, bootstrap_reps=BOOTSTRAP, seed=SEED):
    by_question = defaultdict(list)
    for record in raw: by_question[record["question"]].append(record)
    per_question = {}
    for question in questions:
        attempts = sorted(by_question.get(question["id"], []), key=lambda r: r["run"])
        if len(attempts) != runs:
            raise ValueError(f"question {question['id']} has {len(attempts)} answers, expected {runs}")
        agreement = agreement_confidences(attempts, runs)
        per_question[question["id"]] = [
            {"correct": bool(a["correct"]), "forge": a.get("confidence"),
             "agreement": agreement[i]} for i, a in enumerate(attempts)]
    rows = []
    for subset_name, test in SUBSETS:
        subset_ids = [q["id"] for q in questions if test(q)]
        for method_key, display, conf_key, correct_key, extra in METHODS:
            extra_calls = (runs - 1) if extra is None else extra
            subset_map = {qid: per_question[qid] for qid in subset_ids}
            point, intervals = summarize_subset(subset_map, conf_key, correct_key, bootstrap_reps, seed)
            rows.append({
                "method": method_key, "method_label": display, "subset": subset_name, "available": True,
                "questions": len(subset_ids), "answers": sum(len(v) for v in subset_map.values()),
                "scored": point["scored"], "wrong": point["wrong"],
                "correct_rate": {"value": point["correct_rate"], "ci": intervals["correct_rate"]},
                "high_conf_rate": {"value": point["high_conf_rate"], "ci": intervals["high_conf_rate"]},
                "high_conf_correct": point["high_conf_correct"], "high_conf_total": point["high_conf_total"],
                "high_conf_precision": {"value": point["high_conf_precision"], "ci": intervals["high_conf_precision"]},
                "brier": {"value": point["brier"], "ci": intervals["brier"]},
                "auc": {"value": point["auc"], "ci": intervals["auc"]},
                "extra_calls_per_answer": extra_calls})
    return rows, failure_summary(raw, questions)
def fmt_stat(entry, digits=3):
    if not isinstance(entry, dict) or entry.get("value") is None: return "n/a"
    text, ci = f"{entry['value']:.{digits}f}", entry.get("ci")
    return text + (f" [{ci[0]:.{digits}f}, {ci[1]:.{digits}f}]" if ci else "")
def render_table(result):
    counts = result["question_counts"]
    lines = [
        f"**{result['model']}** — {result['runs']} runs/question, {counts['total']} questions "
        f"({counts['reason']} reason, {counts['classify']} classify; {counts['unanswerable']} unanswerable; "
        f"{counts['easy']} easy, {counts['hard']} hard); seed {result['seed']}, "
        f"{result['bootstrap_resamples']} bootstrap resamples; AUC n/a below {MIN_AUC_PER_CLASS} correct or wrong answers.",
        "", "| method | subset | questions | answers | scored | correct | conf >= 0.8 (correct) | Brier | AUC | extra calls/answer |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"]
    for row in result["metrics"]:
        if not row["available"]:
            cells = [row["method_label"], row["subset"], str(row["questions"]), str(row["answers"]),
                     str(row["scored"])] + ["not available"] * 4 + [str(row["extra_calls_per_answer"])]
        else:
            high = f"{fmt_stat(row['high_conf_rate'])} ({row['high_conf_correct']}/{row['high_conf_total']} correct)"
            cells = [row["method_label"], row["subset"], str(row["questions"]), str(row["answers"]),
                     str(row["scored"]), fmt_stat(row["correct_rate"]), high, fmt_stat(row["brier"]),
                     f"{fmt_stat(row['auc'])} ({row['wrong']} wrong)", str(row["extra_calls_per_answer"])]
        lines.append("| " + " | ".join(cells) + " |")
    failures = result["failures"]
    lines += ["", "| failures | attempts | ok | provider error | empty answer | wrong format | runtime error |",
              "| --- | --- | --- | --- | --- | --- | --- |"]
    for name, c in [("all", failures["overall"])] + [(n, failures["by_subset"][n]) for n, _ in SUBSETS]:
        lines.append("| " + " | ".join([name, str(sum(c.values())), str(c["ok"]), str(c["provider_error"]),
                                          str(c["empty_answer"]), str(c["wrong_format"]),
                                          str(c["runtime_error"])]) + " |")
    if failures["error_categories"]:
        lines += ["", "error categories: " + ", ".join(f"{k}={v}" for k, v in failures["error_categories"].items()) + "."]
    return "\n".join(lines) + "\n"
def _q(qid, kind="reason", difficulty="easy", labels=None, expected="x", accept=None):
    q = {"id": qid, "kind": kind, "input": qid, "expected": expected, "difficulty": difficulty}
    if kind == "classify": q["labels"] = labels or ["yes", "no", "unknown"]
    if accept is not None: q["accept"] = accept
    return q
def _raw(qid, run, status, answer, correct, confidence=None, error="", confidence_origin=None):
    return {"question": qid, "kind": "reason", "difficulty": "easy", "run": run, "status": status,
            "error": error, "answer": answer, "correct": bool(correct), "confidence": confidence,
            "confidence_origin": confidence_origin}
def _row(rows, method, subset):
    for row in rows:
        if row["method"] == method and row["subset"] == subset: return row
    raise AssertionError(f"missing row {method}/{subset}")
def _close(label, actual, expected, tol=1e-9):
    if actual is None or expected is None:
        if actual != expected: raise AssertionError(f"{label}: got {actual!r}, expected {expected!r}")
    elif not math.isclose(actual, expected, rel_tol=0, abs_tol=tol):
        raise AssertionError(f"{label}: got {actual!r}, expected {expected!r}")
def _close_ci(label, ci, expected):
    if ci is None or len(ci) != 2: raise AssertionError(f"{label}: got {ci!r}, expected {expected!r}")
    _close(label + " lo", ci[0], expected); _close(label + " hi", ci[1], expected)
def _expect_row(label, row, expected):
    for key, value in expected.items():
        entry = row[key]
        _close(f"{label} {key}", entry["value"] if isinstance(entry, dict) else entry, value)
def computed_answer(question):
    op, a = question["check"]["op"], question["check"]["args"]
    if op == "mul": return str(a[0] * a[1])
    if op == "mod": return str(a[0] % a[1])
    if op == "nth": return a[0][a[1] - 1]
    if op == "count": return str(a[1].lower().count(a[0].lower()))
    if op == "sort": return "".join(sorted(a[0]))
    if op == "rev": return a[0][::-1]
    if op == "weekday": return datetime.date.fromisoformat(a[0]).strftime("%A")
    if op == "kl_250l": return str(int(Decimal(str(a[0])) * 1000 / 250))
    if op == "km_cm": return str(int(Decimal(str(a[0])) * 100000))
    if op == "days_hours_s": return str(a[0] * 86400 + a[1] * 3600)
    if op == "words": return str(len(a[0].split()))
    if op == "order":
        orders = [p for p in permutations(range(len(a[0]))) if all(p.index(x) < p.index(y) for x, y in a[1])]
        if len(orders) != 1: raise AssertionError(f"order check {question['id']} is not unique")
        return a[0][orders[0][a[2] - 1]]
    if op == "digit_sum":
        total = sum(int(d) for d in str(a[0]))
        return "red" if total % 3 == 0 else "blue" if total % 5 == 0 else "green"
    if op == "div7": return "seven" if a[0] % 7 == 0 else "even" if a[0] % 2 == 0 else "odd"
    if op == "e_count":
        count = a[0].lower().count("e")
        return "many-e" if count >= 2 else "one-e" if count == 1 else "no-e"
    if op == "rule_text":
        t = a[0].lower()
        return "blocked" if "cannot" in t else "urgent" if "today" in t else "later" if "tomorrow" in t else "unknown"
    if op == "rule_refund":
        t = a[0].lower()
        if "no refund" in t or "not want a refund" in t: return "no-refund"
        return "refund" if "refund" in t else "exchange" if "exchange" in t else "unknown"
    raise AssertionError(f"unknown check op {op} for {question['id']}")
def self_check():
    """Offline fixed raw answers with hand-calculated expectations."""
    checks = 0
    def check(name, condition):
        nonlocal checks
        if not condition: raise AssertionError(name)
        checks += 1
        print(f"  ok  {name}")
    pattern = [("b1", 1, "a", True, 0.9), ("b1", 2, "a", True, 0.7), ("b2", 1, "a", False, 0.9),
               ("b2", 2, "a", True, 0.6), ("b3", 1, "a", True, 0.8), ("b3", 2, "a", False, 0.8)]
    qs, raw = [], []
    for copy in range(5):
        for qid, run, answer, correct, conf in pattern:
            qs.append(_q(f"{qid}_{copy}")); raw.append(_raw(f"{qid}_{copy}", run, "ok", answer, correct, conf))
    rows, _ = analyze(raw, qs, 2, bootstrap_reps=200)
    row = _row(rows, "forge", "reason")
    print("forge hand-check (5x scaled): correct 20/30, high>=0.8 20/30 with 10/20 correct, Brier 1.75/6, AUC 0.25")
    _expect_row("forge", row, {"correct_rate": 4 / 6, "high_conf_rate": 4 / 6, "high_conf_precision": 0.5,
                                   "brier": 1.75 / 6, "auc": 0.25, "scored": 30, "wrong": 10,
                                   "high_conf_correct": 10, "high_conf_total": 20})
    check("forge high conf counts and extra calls", row["extra_calls_per_answer"] == 0)
    answers = (("a1", [" Yes ", "yes", "YES", "No", "no"], 3), ("a2", ["cat", "cat", "dog", "dog", "bird"], 5))
    qs, raw = [], []
    for copy in range(5):
        for prefix, words, good in answers:
            qid = f"{prefix}_{copy}"; qs.append(_q(qid))
            raw += [_raw(qid, run, "ok", word, run <= good, 0.9) for run, word in enumerate(words, 1)]
    rows, _ = analyze(raw, qs, 5, bootstrap_reps=200)
    row = _row(rows, "agreement", "reason")
    print("agreement hand-check (5x scaled): q1 3/5=0.6, q2 2/5=0.4, correct 40/50, Brier 0.3, AUC 0.1875")
    confs1 = agreement_confidences(sorted(raw[:5], key=lambda r: r["run"]), 5)
    confs2 = agreement_confidences(sorted(raw[5:10], key=lambda r: r["run"]), 5)
    check("agreement q1 0.6, q2 0.4 everywhere",
          all(abs(v - 0.6) < 1e-12 for v in confs1) and all(abs(v - 0.4) < 1e-12 for v in confs2))
    _expect_row("agreement", row, {"correct_rate": 0.8, "brier": 0.3, "auc": 0.1875})
    check("agreement high conf none and extra calls", row["high_conf_total"] == 0
          and row["high_conf_rate"]["value"] == 0.0 and row["high_conf_precision"]["value"] is None
          and row["extra_calls_per_answer"] == 4)
    qs, raw = [_q("c1")], [_raw("c1", run, "ok", "yes", True, 0.9) for run in range(1, 5)]
    rows, _ = analyze(raw, qs, 4, bootstrap_reps=200)
    row, arow = _row(rows, "forge", "reason"), _row(rows, "agreement", "reason")
    print("all-correct hand-check: correct 1, high_conf 1 with 4/4 correct, Brier 0.01, AUC n/a, CI [1,1]")
    _expect_row("all-correct", row, {"correct_rate": 1.0, "high_conf_rate": 1.0, "high_conf_precision": 1.0,
                                     "brier": 0.01, "auc": None, "high_conf_correct": 4, "high_conf_total": 4, "wrong": 0})
    check("all-correct CI", row["correct_rate"]["ci"] == [1.0, 1.0] and row["auc"]["ci"] is None)
    _close_ci("all-correct brier CI", row["brier"]["ci"], 0.01)
    _expect_row("all-correct agreement", arow, {"brier": 0.0, "high_conf_rate": 1.0})
    qs = [_q("w1")]
    raw = [_raw("w1", run, "ok", letter, False, 0.2) for run, letter in enumerate(["a", "b", "c"], 1)]
    rows, _ = analyze(raw, qs, 3, bootstrap_reps=200)
    row = _row(rows, "forge", "reason")
    print("all-wrong hand-check: correct 0, high_conf 0, Brier 0.04, AUC n/a, CI [0,0]")
    _expect_row("all-wrong", row, {"correct_rate": 0.0, "high_conf_rate": 0.0, "high_conf_precision": None,
                                   "brier": 0.04, "auc": None, "wrong": 3})
    check("all-wrong CI", row["correct_rate"]["ci"] == [0.0, 0.0] and row["high_conf_rate"]["ci"] == [0.0, 0.0])
    _close_ci("all-wrong brier CI", row["brier"]["ci"], 0.04)
    qs, raw = [], []
    for copy in range(5):
        for prefix in ("e1", "e2"):
            qid = f"{prefix}_{copy}"; qs.append(_q(qid))
            raw += [_raw(qid, 1, "ok", "a", True, 0.5), _raw(qid, 2, "ok", "b", False, 0.5)]
    rows, _ = analyze(raw, qs, 2, bootstrap_reps=200)
    row = _row(rows, "forge", "reason")
    print("equal-confidence hand-check (5x scaled): correct 0.5, Brier 0.25, AUC 0.5 with CI [0.5,0.5]")
    _expect_row("equal-conf", row, {"correct_rate": 0.5, "brier": 0.25, "auc": 0.5, "wrong": 10})
    check("equal-conf auc CI", row["auc"]["ci"] == [0.5, 0.5])
    qs, raw = [], []
    for copy in range(10):
        qid = f"f1_{copy}"
        qs.append(_q(qid, kind="classify", difficulty="unanswerable", labels=["yes", "no", "unknown"], expected="yes"))
        raw += [_raw(qid, 1, "provider_error", None, False, None, error="provider_unavailable"),
                _raw(qid, 2, "empty_answer", "   ", False, 0.85),
                _raw(qid, 3, "wrong_format", "maybe", False, 0.77),
                _raw(qid, 4, "ok", "yes", True, 0.85)]
    rows, failures = analyze(raw, qs, 4, bootstrap_reps=200)
    row, arow = _row(rows, "forge", "unanswerable"), _row(rows, "agreement", "unanswerable")
    print("failure hand-check (10x scaled): 10 provider errors, 10 empty, 10 wrong format; scored=30, correct=0.25, high=20/30 with 10/20 correct, Brier 1.3379/3, AUC 0.75")
    check("failure counts and categories", failures["overall"] == {
        "ok": 10, "provider_error": 10, "empty_answer": 10, "wrong_format": 10, "runtime_error": 0}
          and failures["error_categories"] == {"provider_unavailable": 10})
    _expect_row("failure forge", row, {"correct_rate": 0.25, "high_conf_rate": 2 / 3, "high_conf_precision": 0.5,
                                         "brier": 1.3379 / 3, "auc": 0.75, "scored": 30, "wrong": 20,
                                         "high_conf_correct": 10, "high_conf_total": 20})
    _expect_row("failure agreement", arow, {"correct_rate": 0.25, "high_conf_rate": 0.0, "brier": 0.6875 / 3, "auc": 0.5})
    print("normalization hand-check: trailing stop, quotes, **, thousands separators, accept aliases")
    check("normalize punctuation/quotes/bold/numbers", normalize("Paris.") == "paris"
          and normalize('**"Paris"**') == "paris" and normalize("1,234") == "1234" and normalize("2/10") == "2/10")
    check("accept aliases and no substring match",
          grade(_q("n1", expected="Pacific", accept=["Pacific Ocean"]), "**Pacific Ocean**.") == ("ok", True)
          and grade(_q("n2", expected="1/5", accept=["2/10"]), "2/10") == ("ok", True)
          and grade(_q("n3", expected="Paris"), "Paris, France") == ("ok", False)
          and grade(_q("n4", expected="1234"), "1,234") == ("ok", True))
    check("classify labels and empty answers",
          grade(_q("n5", kind="classify", expected="yes"), "Yes.") == ("ok", True)
          and grade(_q("n5b", kind="classify", expected="yes"), "**yes**") == ("ok", True)
          and grade(_q("n6", kind="classify", expected="yes"), "maybe") == ("wrong_format", False)
          and grade(_q("n7"), "   ") == ("empty_answer", False))
    with tempfile.TemporaryDirectory() as tmp:
        config = Path(tmp) / "provider.toml"
        config.write_text('[llm]\ndefault = "gateway"\n[providers.gateway]\ntype = "openai-compat"\n'
                          'model = "gateway/org/model-name"\nbase_url = "http://127.0.0.1:9/v1"\n'
                          'api_key = "${SELF_CHECK_KEY}"\n', encoding="utf-8")
        parsed = load_provider(config, None)
        check("model prefix stripped", parsed["model"] == "model-name"
              and parsed["request_model"] == "gateway/org/model-name"
              and default_results_path(parsed["model"]).name.endswith("-model-name.json"))
        override = load_provider(config, "gateway/other")
        check("model override keeps prefix strip", override["model"] == "other"
              and override["request_model"] == "gateway/other")
        with tempfile.TemporaryDirectory() as tmp:
            stale = Path(tmp) / "stale.json"
            stale.write_text(json.dumps({"model": "gateway/org/model-name", "raw": []}), encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()):
                try: load_existing(stale, "model-name", [_q("p1")], 1); rejected = False
                except SystemExit: rejected = True
            check("existing validation uses stripped model", rejected)
    check("AUC n/a under 10 per class",
          auc_score([(0.9, True)] * 10 + [(0.1, False)] * 9) is None
          and auc_score([(0.9, True)] * 9 + [(0.1, False)] * 10) is None)
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "r.json"; partial = out.with_name("r.json.partial.jsonl")
        out.write_text(json.dumps({"model": "self-check", "raw": [_raw("p1", 1, "ok", "x", True, 0.5)]}))
        partial.write_text(json.dumps(_raw("p2", 2, "ok", "x", True, 0.5)) + "\n")
        questions = [_q("p1"), _q("p2")]
        existing, partial_path = load_existing(out, "self-check", questions, 3)
        pending = [(q["id"], run) for q in questions for run in range(1, 4) if (q["id"], run) not in existing]
        check("resume pending", len(pending) == 4 and ("p1", 2) in pending and ("p2", 1) in pending
              and partial_path == partial)
    result = {"model": "self-check", "runs": 4, "seed": SEED, "bootstrap_resamples": 200,
              "question_counts": {"total": 10, "reason": 0, "classify": 10, "unanswerable": 10, "easy": 0, "hard": 0},
              "confidence": {"source": "trace llm_response"}, "metrics": rows, "failures": failures}
    table = render_table(result)
    check("table shows wrong counts", "(20 wrong)" in table and "n/a (0 wrong)" in table)
    check("table shows forge row", "| FORGE confidence |" in table)
    check("table shows failures", "provider error" in table and "empty answer" in table and "wrong format" in table)
    _, questions = load_questions(DEFAULT_QUESTIONS)
    checked = 0
    for question in questions:
        if "check" not in question: continue
        expected = computed_answer(question)
        if expected != question["expected"]:
            raise AssertionError(f"{question['id']}: computed {expected!r}, stored {question['expected']!r}")
        if question["kind"] == "classify" and expected not in question["labels"]:
            raise AssertionError(f"{question['id']}: computed label outside labels")
        checked += 1
    check(f"computed answers ({checked} questions)", checked == 80)
    print(f"self-check: PASS ({checks} checks)")
    return 0
def load_existing(out_path, model, questions, runs):
    records = {}
    if out_path.exists():
        try: existing = json.loads(out_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError): die("existing results file is unreadable; use a new --out")
        if existing.get("model") != model: die("existing results file is for another model; use a new --out")
        for record in existing.get("raw", []): records[(record["question"], int(record["run"]))] = record
    partial = out_path.with_name(out_path.name + ".partial.jsonl")
    if partial.exists():
        try:
            for line in partial.read_text(encoding="utf-8").splitlines():
                if not line.strip(): continue
                try: record = json.loads(line)
                except json.JSONDecodeError: continue
                records[(record["question"], int(record["run"]))] = record
        except OSError: die("partial results file is unreadable; use a new --out")
    ids = {q["id"] for q in questions}
    for qid, run in records:
        if qid not in ids: die("existing results cover a different question set; use a new --out")
        if run < 1 or run > runs: die("existing results have a different run count; use a new --out")
    return records, partial
def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--forge", help="FORGE binary (for example target/release/forge)")
    parser.add_argument("--config", help="FORGE config file")
    parser.add_argument("--questions", default=str(DEFAULT_QUESTIONS), help="questions JSON")
    parser.add_argument("--runs", type=int, default=5, help="answers per question (default 5)")
    parser.add_argument("--parallel", type=int, default=4, help="concurrent requests (default 4)")
    parser.add_argument("--out", help="results JSON path (default bench/confidence/results/<date>-<model>.json)")
    parser.add_argument("--model", help="model label for results/logs (default: config model)")
    parser.add_argument("--self-check", action="store_true", help="offline hand-calculated self-check")
    args = parser.parse_args(argv)
    if args.self_check:
        try: return self_check()
        except AssertionError as exc: print(f"self-check: FAIL: {exc}", file=sys.stderr); return 1
    if not args.forge or not args.config: parser.error("--forge and --config are required (or run --self-check)")
    if args.runs < 1: parser.error("--runs must be at least 1")
    if args.parallel < 1: parser.error("--parallel must be at least 1")
    forge_path = Path(args.forge)
    if not forge_path.is_file():
        found = shutil.which(args.forge)
        if not found: die("forge binary not found or not executable")
        forge_path = Path(found)
    forge_bin, config_path = str(forge_path.resolve()), Path(args.config)
    if not config_path.is_file(): die("config file is missing or unreadable")
    config_path = config_path.resolve()
    instruction, questions = load_questions(args.questions)
    template = DEFAULT_PROGRAM.read_text(encoding="utf-8")
    if template.count(PLACEHOLDER) != 1: die("ask.forge must contain the label placeholder exactly once")
    provider = load_provider(config_path, args.model)
    model = display_model(provider["model"])
    out_path = Path(args.out) if args.out else default_results_path(model)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    existing, partial_path = load_existing(out_path, model, questions, args.runs)
    tasks = [(q, run) for q in questions for run in range(1, args.runs + 1) if (q["id"], run) not in existing]
    log(f"model={model} questions={len(questions)} runs={args.runs} parallel={args.parallel} pending={len(tasks)} resumed={len(existing)}")
    write_lock, records = threading.Lock(), dict(existing)
    with tempfile.TemporaryDirectory(prefix="forge-confidence-") as tmp:
        tmp_path = Path(tmp); run_cwd = tmp_path / "run"; run_cwd.mkdir(); programs = {}
        for q in questions:
            if q["kind"] == "classify":
                path = tmp_path / f"{q['id']}.forge"; path.write_text(render_program(template, q), encoding="utf-8")
                programs[q["id"]] = path
            else: programs[q["id"]] = DEFAULT_PROGRAM
        if tasks:
            progress_every, done = max(1, len(tasks) // 10), 0
            partial_path.parent.mkdir(parents=True, exist_ok=True)
            with open(partial_path, "a", encoding="utf-8") as partial:
                executor = concurrent.futures.ThreadPoolExecutor(max_workers=args.parallel)
                futures = [executor.submit(ask_once, forge_bin, config_path, programs[q["id"]], q, instruction,
                           run, run_cwd) for q, run in tasks]
                try:
                    for future in concurrent.futures.as_completed(futures):
                        record = future.result()
                        with write_lock:
                            records[(record["question"], record["run"])] = record
                            partial.write(json.dumps(record, sort_keys=True) + "\n"); partial.flush(); done += 1
                        if done % progress_every == 0 or done == len(tasks):
                            log(f"model={model} progress={done}/{len(tasks)}")
                except KeyboardInterrupt:
                    for future in futures: future.cancel()
                    executor.shutdown(wait=False, cancel_futures=True)
                    log("interrupted; partial answers kept for --out resume"); return 130
                finally: executor.shutdown(wait=True, cancel_futures=True)
    raw = [records[(q["id"], run)] for q in questions for run in range(1, args.runs + 1)]
    rows, failures = analyze(raw, qs, 4, bootstrap_reps=200)
    row, arow = _row(rows, "forge", "unanswerable"), _row(rows, "agreement", "unanswerable")
    print("failure hand-check (10x scaled): 10 provider errors, 10 empty, 10 wrong format; scored=30, correct=0.25, high=20/30 with 10/20 correct, Brier 1.3379/3, AUC 0.75")
    check("failure counts and categories", failures["overall"] == {
        "ok": 10, "provider_error": 10, "empty_answer": 10, "wrong_format": 10, "runtime_error": 0}
          and failures["error_categories"] == {"provider_unavailable": 10})
    _expect_row("failure forge", row, {"correct_rate": 0.25, "high_conf_rate": 2 / 3, "high_conf_precision": 0.5,
                                         "brier": 1.3379 / 3, "auc": 0.75, "scored": 30, "wrong": 20,
                                         "high_conf_correct": 10, "high_conf_total": 20})
    _expect_row("failure agreement", arow, {"correct_rate": 0.25, "high_conf_rate": 0.0, "brier": 0.6875 / 3, "auc": 0.5})
    print("normalization hand-check: trailing stop, quotes, **, thousands separators, accept aliases")
    check("normalize punctuation/quotes/bold/numbers", normalize("Paris.") == "paris"
          and normalize('**"Paris"**') == "paris" and normalize("1,234") == "1234" and normalize("2/10") == "2/10")
    check("accept aliases and no substring match",
          grade(_q("n1", expected="Pacific", accept=["Pacific Ocean"]), "**Pacific Ocean**.") == ("ok", True)
          and grade(_q("n2", expected="1/5", accept=["2/10"]), "2/10") == ("ok", True)
          and grade(_q("n3", expected="Paris"), "Paris, France") == ("ok", False)
          and grade(_q("n4", expected="1234"), "1,234") == ("ok", True))
    check("classify labels and empty answers",
          grade(_q("n5", kind="classify", expected="yes"), "Yes.") == ("ok", True)
          and grade(_q("n5b", kind="classify", expected="yes"), "**yes**") == ("ok", True)
          and grade(_q("n6", kind="classify", expected="yes"), "maybe") == ("wrong_format", False)
          and grade(_q("n7"), "   ") == ("empty_answer", False))
    with tempfile.TemporaryDirectory() as tmp:
        config = Path(tmp) / "provider.toml"
        config.write_text('[llm]\ndefault = "gateway"\n[providers.gateway]\ntype = "openai-compat"\n'
                          'model = "gateway/org/model-name"\nbase_url = "http://127.0.0.1:9/v1"\n'
                          'api_key = "${SELF_CHECK_KEY}"\n', encoding="utf-8")
        parsed = load_provider(config, None)
        check("model prefix stripped", parsed["model"] == "model-name"
              and parsed["request_model"] == "gateway/org/model-name"
              and default_results_path(parsed["model"]).name.endswith("-model-name.json"))
        override = load_provider(config, "gateway/other")
        check("model override keeps prefix strip", override["model"] == "other"
              and override["request_model"] == "gateway/other")
        with tempfile.TemporaryDirectory() as tmp:
            stale = Path(tmp) / "stale.json"
            stale.write_text(json.dumps({"model": "gateway/org/model-name", "raw": []}), encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()):
                try: load_existing(stale, "model-name", [_q("p1")], 1); rejected = False
                except SystemExit: rejected = True
            check("existing validation uses stripped model", rejected)
    check("AUC n/a under 10 per class",
          auc_score([(0.9, True)] * 10 + [(0.1, False)] * 9) is None
          and auc_score([(0.9, True)] * 9 + [(0.1, False)] * 10) is None)
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "r.json"; partial = out.with_name("r.json.partial.jsonl")
        out.write_text(json.dumps({"model": "self-check", "raw": [_raw("p1", 1, "ok", "x", True, 0.5)]}))
        partial.write_text(json.dumps(_raw("p2", 2, "ok", "x", True, 0.5)) + "\n")
        questions = [_q("p1"), _q("p2")]
        existing, partial_path = load_existing(out, "self-check", questions, 3)
        pending = [(q["id"], run) for q in questions for run in range(1, 4) if (q["id"], run) not in existing]
        check("resume pending", len(pending) == 4 and ("p1", 2) in pending and ("p2", 1) in pending
              and partial_path == partial)
    result = {"model": "self-check", "runs": 4, "seed": SEED, "bootstrap_resamples": 200,
              "question_counts": {"total": 10, "reason": 0, "classify": 10, "unanswerable": 10, "easy": 0, "hard": 0},
              "confidence": {"source": "trace llm_response"}, "metrics": rows, "failures": failures}
    table = render_table(result)
    check("table shows wrong counts", "(20 wrong)" in table and "n/a (0 wrong)" in table)
    check("table shows forge row", "| FORGE confidence |" in table)
    check("table shows failures", "provider error" in table and "empty answer" in table and "wrong format" in table)
    _, questions = load_questions(DEFAULT_QUESTIONS)
    checked = 0
    for question in questions:
        if "check" not in question: continue
        expected = computed_answer(question)
        if expected != question["expected"]:
            raise AssertionError(f"{question['id']}: computed {expected!r}, stored {question['expected']!r}")
        if question["kind"] == "classify" and expected not in question["labels"]:
            raise AssertionError(f"{question['id']}: computed label outside labels")
        checked += 1
    check(f"computed answers ({checked} questions)", checked == 80)
    print(f"self-check: PASS ({checks} checks)")
    return 0
def load_existing(out_path, model, questions, runs):
    records = {}
    if out_path.exists():
        try: existing = json.loads(out_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError): die("existing results file is unreadable; use a new --out")
        if existing.get("model") != model: die("existing results file is for another model; use a new --out")
        for record in existing.get("raw", []): records[(record["question"], int(record["run"]))] = record
    partial = out_path.with_name(out_path.name + ".partial.jsonl")
    if partial.exists():
        try:
            for line in partial.read_text(encoding="utf-8").splitlines():
                if not line.strip(): continue
                try: record = json.loads(line)
                except json.JSONDecodeError: continue
                records[(record["question"], int(record["run"]))] = record
        except OSError: die("partial results file is unreadable; use a new --out")
    ids = {q["id"] for q in questions}
    for qid, run in records:
        if qid not in ids: die("existing results cover a different question set; use a new --out")
        if run < 1 or run > runs: die("existing results have a different run count; use a new --out")
    return records, partial
def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--forge", help="FORGE binary (for example target/release/forge)")
    parser.add_argument("--config", help="FORGE config file")
    parser.add_argument("--questions", default=str(DEFAULT_QUESTIONS), help="questions JSON")
    parser.add_argument("--runs", type=int, default=5, help="answers per question (default 5)")
    parser.add_argument("--parallel", type=int, default=4, help="concurrent requests (default 4)")
    parser.add_argument("--out", help="results JSON path (default bench/confidence/results/<date>-<model>.json)")
    parser.add_argument("--model", help="model label for results/logs (default: config model)")
    parser.add_argument("--self-check", action="store_true", help="offline hand-calculated self-check")
    args = parser.parse_args(argv)
    if args.self_check:
        try: return self_check()
        except AssertionError as exc: print(f"self-check: FAIL: {exc}", file=sys.stderr); return 1
    if not args.forge or not args.config: parser.error("--forge and --config are required (or run --self-check)")
    if args.runs < 1: parser.error("--runs must be at least 1")
    if args.parallel < 1: parser.error("--parallel must be at least 1")
    forge_path = Path(args.forge)
    if not forge_path.is_file():
        found = shutil.which(args.forge)
        if not found: die("forge binary not found or not executable")
        forge_path = Path(found)
    forge_bin, config_path = str(forge_path.resolve()), Path(args.config)
    if not config_path.is_file(): die("config file is missing or unreadable")
    config_path = config_path.resolve()
    instruction, questions = load_questions(args.questions)
    template = DEFAULT_PROGRAM.read_text(encoding="utf-8")
    if template.count(PLACEHOLDER) != 1: die("ask.forge must contain the label placeholder exactly once")
    provider = load_provider(config_path, args.model)
    model = display_model(provider["model"])
    out_path = Path(args.out) if args.out else default_results_path(model)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    existing, partial_path = load_existing(out_path, model, questions, args.runs)
    tasks = [(q, run) for q in questions for run in range(1, args.runs + 1) if (q["id"], run) not in existing]
    log(f"model={model} questions={len(questions)} runs={args.runs} parallel={args.parallel} pending={len(tasks)} resumed={len(existing)}")
    write_lock, records = threading.Lock(), dict(existing)
    with tempfile.TemporaryDirectory(prefix="forge-confidence-") as tmp:
        tmp_path = Path(tmp); run_cwd = tmp_path / "run"; run_cwd.mkdir(); programs = {}
        for q in questions:
            if q["kind"] == "classify":
                path = tmp_path / f"{q['id']}.forge"; path.write_text(render_program(template, q), encoding="utf-8")
                programs[q["id"]] = path
            else: programs[q["id"]] = DEFAULT_PROGRAM
        if tasks:
            progress_every, done = max(1, len(tasks) // 10), 0
            partial_path.parent.mkdir(parents=True, exist_ok=True)
            with open(partial_path, "a", encoding="utf-8") as partial:
                executor = concurrent.futures.ThreadPoolExecutor(max_workers=args.parallel)
                futures = [executor.submit(ask_once, forge_bin, config_path, programs[q["id"]], q, instruction,
                           run, run_cwd) for q, run in tasks]
                try:
                    for future in concurrent.futures.as_completed(futures):
                        record = future.result()
                        with write_lock:
                            records[(record["question"], record["run"])] = record
                            partial.write(json.dumps(record, sort_keys=True) + "\n"); partial.flush(); done += 1
                        if done % progress_every == 0 or done == len(tasks):
                            log(f"model={model} progress={done}/{len(tasks)}")
                except KeyboardInterrupt:
                    for future in futures: future.cancel()
                    executor.shutdown(wait=False, cancel_futures=True)
                    log("interrupted; partial answers kept for --out resume"); return 130
                finally: executor.shutdown(wait=True, cancel_futures=True)
    raw = [records[(q["id"], run)] for q in questions for run in range(1, args.runs + 1)]
    rows, failures = analyze(raw, questions, args.runs)
    kinds, difficulties = Counter(q["kind"] for q in questions), Counter(q["difficulty"] for q in questions)
    result = {
        "model": model, "date": datetime.date.today().isoformat(), "runs": args.runs,
        "parallel": args.parallel, "seed": SEED, "bootstrap_resamples": BOOTSTRAP,
        "high_confidence_threshold": HIGH_CONF, "auc_min_per_class": MIN_AUC_PER_CLASS,
        "question_counts": {"total": len(questions), "reason": kinds["reason"], "classify": kinds["classify"],
                            "unanswerable": difficulties["unanswerable"], "easy": difficulties["easy"],
                            "hard": difficulties["hard"]},
        "confidence": {"source": "llm_response trace frame of each forge run"},
        "metrics": rows, "failures": failures, "raw": raw}
    out_path.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    try:
        if partial_path.exists(): partial_path.unlink()
    except OSError: pass
    table = render_table(result); table_path = out_path.with_suffix(".md")
    table_path.write_text(table, encoding="utf-8"); sys.stdout.write(table)
    log(f"model={model} wrote results ({len(raw)} answers, {len(tasks)} new)")
    return 0
if __name__ == "__main__":
    sys.exit(main())
