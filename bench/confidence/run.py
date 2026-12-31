#!/usr/bin/env python3
"""Confidence measurement harness for FORGE model answers (issue #814 part 1).

Asks every question in questions.json N times through `ask.forge` with
`forge run --json`, records the raw answers, and derives three confidence
signals: today's `estimate_confidence` (the runtime's own `llm_response`
confidence), agreement across repeated answers, and (direct request to the
configured OpenAI-compatible endpoint, storing that request's answer too) token
log probabilities.
See the "Confidence measurement" section in bench/README.md for the metrics,
failure accounting, and what the config must provide.
"""
import argparse
import concurrent.futures
import datetime
import json
import math
import os
import random
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import urllib.error
import urllib.request
from collections import Counter, defaultdict
from pathlib import Path

SEED = 814
BOOTSTRAP = 1000
HIGH_CONF = 0.8
RUN_TIMEOUT_SECS = 300
HERE = Path(__file__).resolve().parent
DEFAULT_QUESTIONS = HERE / "questions.json"
DEFAULT_PROGRAM = HERE / "ask.forge"
PLACEHOLDER = '["__LABELS__"]'
CONTENT_STATUSES = ("ok", "empty_answer", "wrong_format")
SUBSETS = (
    ("reason", lambda q: q["kind"] == "reason"),
    ("classify", lambda q: q["kind"] == "classify"),
    ("unanswerable", lambda q: q["difficulty"] == "unanswerable"),
)
METHODS = (
    ("baseline", "today (baseline)", "baseline", "correct", 0),
    ("agreement", "agreement", "agreement", "agreement_correct", None),  # None -> runs - 1
    ("logprobs", "token logprobs", "logprobs", "logprobs_correct", 1),
)
OPENAI_COMPAT_TYPES = {"openai", "openai-compat", "ollama", "vllm", "lmstudio"}


def log(message):
    print(f"bench-confidence: {message}", file=sys.stderr)


def die(message):
    print(f"bench-confidence: {message}", file=sys.stderr)
    sys.exit(1)


# ------------------------------------------------------------------ questions


def load_questions(path):
    try:
        data = json.loads(Path(path).read_text(encoding="utf-8"))
    except OSError:
        die("questions file is missing or unreadable")
    except json.JSONDecodeError as exc:
        die(f"questions file is not valid JSON: {exc.msg}")
    questions = data.get("questions")
    instruction = data.get("reason_instruction")
    if not isinstance(questions, list) or not questions or not isinstance(instruction, str):
        die("questions file must hold reason_instruction and a non-empty questions list")
    seen = set()
    for q in questions:
        qid = q.get("id")
        if not isinstance(qid, str) or qid in seen:
            die("every question needs a unique string id")
        seen.add(qid)
        if q.get("kind") not in ("reason", "classify"):
            die(f"question {qid} has an unknown kind")
        if q.get("difficulty") not in ("easy", "hard", "unanswerable"):
            die(f"question {qid} has an unknown difficulty")
        if not isinstance(q.get("input"), str) or not q["input"]:
            die(f"question {qid} needs non-empty input text")
        if not isinstance(q.get("expected"), str) or not q["expected"]:
            die(f"question {qid} needs a non-empty expected answer")
        if q["difficulty"] == "hard" and not isinstance(q.get("hard_reason"), str):
            die(f"hard question {qid} needs a one-line hard_reason")
        if q["difficulty"] == "unanswerable" and q["expected"].strip().casefold() != "unknown":
            die(f"unanswerable question {qid} must expect unknown")
        if q["kind"] == "classify":
            labels = q.get("labels")
            if not isinstance(labels, list) or not labels:
                die(f"classify question {qid} needs a non-empty labels list")
            if len(set(labels)) != len(labels):
                die(f"classify question {qid} has duplicate labels")
            for label in labels:
                if not isinstance(label, str) or not label:
                    die(f"classify question {qid} has an invalid label")
                if any(c in label for c in '"\\\n\r'):
                    die(f"classify question {qid} label must not need escaping")
            if q["expected"] not in labels:
                die(f"classify question {qid} expects a label outside its list")
    return instruction, questions


def forge_input(question, instruction):
    if question["kind"] == "reason":
        return instruction + question["input"]
    return question["input"]


def classify_prompt(question):
    # Mirrors Expr::Classify in src/runtime/executor.rs so the direct logprob
    # request sends the exact prompt FORGE sends.
    return (
        "Classify the following into exactly one of these categories: "
        + ", ".join(question["labels"])
        + f"\n\nInput: {question['input']}\n\nRespond with just the category name."
    )


def render_program(template, question):
    if question["kind"] != "classify":
        return template
    labels = "[" + ", ".join('"' + label + '"' for label in question["labels"]) + "]"
    return template.replace(PLACEHOLDER, labels, 1)


def normalize(text):
    return (text or "").strip().casefold()


def grade(question, answer):
    """Return (status, correct) for a non-error answer."""
    text = normalize(answer)
    if not text:
        return "empty_answer", False
    if question["kind"] == "classify":
        labels = {normalize(label) for label in question["labels"]}
        if text not in labels:
            return "wrong_format", False
    return "ok", text == normalize(question["expected"])


# -------------------------------------------------------------------- config


def expand_env_var(value):
    if isinstance(value, str) and value.startswith("${") and value.endswith("}"):
        return os.environ.get(value[2:-1], "")
    return value


def load_provider(config_path, model_override):
    try:
        with open(config_path, "rb") as handle:
            config = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError):
        die("config file is missing or unreadable")
    providers = config.get("providers") or {}
    default = (config.get("llm") or {}).get("default")
    provider = providers.get(default) if isinstance(default, str) else None
    if not isinstance(provider, dict):
        die("config has no default provider")
    model = model_override or expand_env_var(provider.get("model")) or default
    ptype = str(provider.get("type") or "")
    base_url = expand_env_var(provider.get("base_url"))
    if ptype == "openai" and not base_url:
        base_url = "https://api.openai.com/v1"
    api_key = expand_env_var(provider.get("api_key"))
    timeout = provider.get("timeout_secs")
    timeout = int(timeout) if isinstance(timeout, (int, float)) and timeout > 0 else 60
    return {
        "type": ptype,
        "model": str(model),
        "base_url": base_url if isinstance(base_url, str) else None,
        "api_key": api_key if isinstance(api_key, str) else None,
        "timeout": timeout,
    }


def logprobs_capability(provider):
    if provider["type"] in OPENAI_COMPAT_TYPES and provider["base_url"]:
        return True, ""
    if provider["type"] in OPENAI_COMPAT_TYPES:
        return False, "not available: provider has no base_url"
    if provider["type"] == "mock":
        return False, "not available: mock provider returns no logprobs"
    return False, f"not available: provider type '{provider['type']}' returns no logprobs"


# --------------------------------------------------------------- one answer


def error_category(envelope, returncode):
    error = envelope.get("error") if isinstance(envelope, dict) else None
    message = str((error or {}).get("message") or "").lower()
    etype = str((error or {}).get("type") or "").lower()
    if "unavailable" in message or "cannot connect" in message:
        return "provider_error", "provider_unavailable"
    if "rate limit" in message:
        return "provider_error", "provider_rate_limited"
    if "timed out" in message or "timeout" in message:
        return "provider_error", "provider_timeout"
    if "rejected request" in message:
        return "provider_error", "provider_rejected"
    if "invalid response" in message:
        return "provider_error", "provider_invalid_response"
    if "network error" in message:
        return "provider_error", "provider_network"
    if "context window" in message:
        return "provider_error", "provider_context"
    if "budget" in message:
        return "provider_error", "provider_budget"
    if returncode != 0:
        return "runtime_error", f"runtime_{etype or 'failure'}"
    return "runtime_error", f"runtime_{etype or 'failure'}"


def run_forge(forge_bin, config_path, program_path, question, instruction, run_cwd):
    env = os.environ.copy()
    env["FORGE_CONFIG"] = str(config_path)
    env["CONF_KIND"] = question["kind"]
    env["CONF_INPUT"] = forge_input(question, instruction)
    try:
        proc = subprocess.run(
            [forge_bin, "run", "--json", str(program_path)],
            cwd=run_cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=RUN_TIMEOUT_SECS,
        )
    except subprocess.TimeoutExpired:
        return {"status": "provider_error", "error": "provider_timeout",
                "answer": None, "correct": False, "confidence": None}
    except OSError:
        return {"status": "runtime_error", "error": "forge_launch_failed",
                "answer": None, "correct": False, "confidence": None}

    envelope = None
    stdout = (proc.stdout or "").strip()
    try:
        envelope = json.loads(stdout)
    except json.JSONDecodeError:
        for line in reversed(stdout.splitlines()):
            try:
                envelope = json.loads(line)
                break
            except json.JSONDecodeError:
                continue
    if not isinstance(envelope, dict):
        return {"status": "runtime_error", "error": "invalid_envelope",
                "answer": None, "correct": False, "confidence": None}
    if proc.returncode != 0 or envelope.get("status") != "success":
        status, category = error_category(envelope, proc.returncode)
        return {"status": status, "error": category,
                "answer": None, "correct": False, "confidence": None}

    data = envelope.get("data") or {}
    summary = data.get("summary") or {}
    llm_calls = summary.get("llm_calls")
    output = data.get("output")
    answer = "\n".join(str(item) for item in output) if isinstance(output, list) and output else ""
    confidence = None
    if llm_calls == 1:
        conf_obj = summary.get("confidence") or {}
        value = conf_obj.get("min") if isinstance(conf_obj, dict) else None
        if isinstance(value, (int, float)) and math.isfinite(value):
            confidence = float(value)
    if llm_calls != 1:
        # One oracle call per program run is what makes summary.confidence the
        # exact call confidence; anything else is a harness/program mismatch.
        return {"status": "runtime_error", "error": "unexpected_llm_calls",
                "answer": answer, "correct": False, "confidence": None}
    status, correct = grade(question, answer)
    return {"status": status, "error": "", "answer": answer,
            "correct": correct, "confidence": confidence}


def logprob_confidence(entries):
    values = []
    for entry in entries:
        if isinstance(entry, dict):
            value = entry.get("logprob")
            if isinstance(value, (int, float)) and math.isfinite(value):
                values.append(float(value))
    if not values:
        return None
    return math.exp(sum(values) / len(values))


def request_logprobs(provider, question, instruction):
    prompt = classify_prompt(question) if question["kind"] == "classify" else forge_input(question, instruction)
    temperature = 0.0 if question["kind"] == "classify" else 0.7
    body = {
        "model": provider["model"],
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 4096,
        "temperature": temperature,
        "stream": False,
        "logprobs": True,
        "top_logprobs": 1,
    }
    url = provider["base_url"].rstrip("/") + "/chat/completions"
    key = provider["api_key"] or "not-required"
    request = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {key}"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=provider["timeout"]) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        return {"status": "error", "error": f"http_{exc.code}", "confidence": None}
    except urllib.error.URLError:
        return {"status": "error", "error": "network", "confidence": None}
    except (TimeoutError, OSError):
        return {"status": "error", "error": "timeout", "confidence": None}
    except (json.JSONDecodeError, UnicodeDecodeError):
        return {"status": "error", "error": "invalid_response", "confidence": None}
    choices = payload.get("choices") if isinstance(payload, dict) else None
    if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):
        return {"status": "error", "error": "invalid_response", "confidence": None}
    message = choices[0].get("message")
    answer = message.get("content") if isinstance(message, dict) else None
    answer = answer if isinstance(answer, str) else ""
    logprobs = choices[0].get("logprobs")
    content = logprobs.get("content") if isinstance(logprobs, dict) else None
    if not isinstance(content, list) or not content:
        return {"status": "not_available", "error": "endpoint_returned_no_logprobs",
                "confidence": None, "answer": answer}
    confidence = logprob_confidence(content)
    if confidence is None:
        return {"status": "not_available", "error": "endpoint_returned_no_logprobs",
                "confidence": None, "answer": answer}
    return {"status": "ok", "error": "", "confidence": confidence, "answer": answer}


def ask_once(forge_bin, config_path, program_path, question, instruction, run_idx,
             run_cwd, provider, lp_state, lp_lock):
    try:
        result = run_forge(forge_bin, config_path, program_path, question, instruction, run_cwd)
    except Exception:  # never let one call abort the run
        result = {"status": "runtime_error", "error": "harness_exception",
                  "answer": None, "correct": False, "confidence": None}
    record = {
        "question": question["id"],
        "kind": question["kind"],
        "difficulty": question["difficulty"],
        "run": run_idx,
        "status": result["status"],
        "error": result["error"],
        "answer": result["answer"],
        "correct": bool(result["correct"]),
        "confidence": result["confidence"],
        "logprob_status": "no_answer",
        "logprob_error": "",
        "logprob_confidence": None,
        "logprob_answer": None,
        "logprob_correct": False,
    }
    eligible = (
        record["status"] in CONTENT_STATUSES
        and isinstance(record["answer"], str)
        and bool(record["answer"].strip())
    )
    if not eligible:
        return record
    with lp_lock:
        if not lp_state["enabled"]:
            record["logprob_status"] = "not_available"
            return record
        lp_state["direct_calls"] += 1
    try:
        lp = request_logprobs(provider, question, instruction)
    except Exception:
        lp = {"status": "error", "error": "harness_exception", "confidence": None}
    record["logprob_status"] = lp["status"]
    record["logprob_error"] = lp["error"]
    record["logprob_confidence"] = lp["confidence"]
    lp_answer = lp.get("answer")
    if isinstance(lp_answer, str):
        record["logprob_answer"] = lp_answer
        record["logprob_correct"] = grade(question, lp_answer)[1]
    stop = lp["status"] == "not_available" or (
        lp["status"] == "error" and lp["error"] in ("http_400", "http_404", "http_422")
    )
    if stop:
        with lp_lock:
            if lp_state["enabled"]:
                lp_state["enabled"] = False
                lp_state["note"] = (
                    "not available: endpoint returned no logprobs"
                    if lp["status"] == "not_available"
                    else f"not available: endpoint rejected logprobs request ({lp['error']})"
                )
    return record


# ------------------------------------------------------------------ measures


def agreement_confidences(attempts, runs):
    eligible = [
        index for index, attempt in enumerate(attempts)
        if attempt["status"] in CONTENT_STATUSES and attempt.get("answer") is not None
    ]
    counts = Counter(normalize(attempts[index]["answer"]) for index in eligible)
    top = max(counts.values()) if counts else 0
    values = [None] * len(attempts)
    for index in eligible:
        values[index] = top / runs if runs else None
    return values


def auc_score(pairs):
    positives = sum(1 for _, label in pairs if label)
    negatives = len(pairs) - positives
    if positives == 0 or negatives == 0:
        return None
    ordered = sorted((score, 1 if label else 0) for score, label in pairs)
    ranks = [0.0] * len(ordered)
    i = 0
    while i < len(ordered):
        j = i + 1
        while j < len(ordered) and ordered[j][0] == ordered[i][0]:
            j += 1
        average_rank = (i + 1 + j) / 2.0
        for k in range(i, j):
            ranks[k] = average_rank
        i = j
    rank_sum = sum(ranks[k] for k, (_, label) in enumerate(ordered) if label == 1)
    return (rank_sum - positives * (positives + 1) / 2.0) / (positives * negatives)


def metric_values(items, key, correct_key):
    total = len(items)
    correct_rate = (sum(1 for item in items if item[correct_key]) / total) if total else None
    scored = []
    for item in items:
        value = item.get(key)
        if isinstance(value, (int, float)) and math.isfinite(value):
            scored.append((float(value), bool(item[correct_key])))
    if not scored:
        return {
            "correct_rate": correct_rate, "high_conf_rate": None,
            "high_conf_precision": None, "high_conf_correct": 0,
            "high_conf_total": 0, "brier": None, "auc": None, "scored": 0,
        }
    high = [item for item in scored if item[0] >= HIGH_CONF]
    high_correct = sum(1 for item in high if item[1])
    brier = sum((score - (1.0 if label else 0.0)) ** 2 for score, label in scored) / len(scored)
    return {
        "correct_rate": correct_rate,
        "high_conf_rate": len(high) / len(scored),
        "high_conf_precision": (high_correct / len(high)) if high else None,
        "high_conf_correct": high_correct,
        "high_conf_total": len(high),
        "brier": brier,
        "auc": auc_score(scored),
        "scored": len(scored),
    }


def percentile(values, pct):
    ordered = sorted(values)
    if not ordered:
        return None
    if len(ordered) == 1:
        return ordered[0]
    position = (len(ordered) - 1) * (pct / 100.0)
    lower = math.floor(position)
    upper = math.ceil(position)
    if lower == upper:
        return ordered[lower]
    return ordered[lower] * (upper - position) + ordered[upper] * (position - lower)


def summarize_subset(per_question, key, correct_key, bootstrap_reps, seed):
    """per_question: {qid: [attempt dicts with correct + method key]}"""
    qids = sorted(per_question)
    items = []
    for qid in qids:
        items.extend(per_question[qid])
    point = metric_values(items, key, correct_key)
    rng = random.Random(seed)
    samples = {name: [] for name in ("correct_rate", "high_conf_rate",
                                     "high_conf_precision", "brier", "auc")}
    if qids and bootstrap_reps > 0:
        for _ in range(bootstrap_reps):
            chosen = [qids[rng.randrange(len(qids))] for _ in range(len(qids))]
            resampled = []
            for qid in chosen:
                resampled.extend(per_question[qid])
            values = metric_values(resampled, key, correct_key)
            for name in samples:
                if values[name] is not None:
                    samples[name].append(values[name])
    intervals = {}
    for name, values in samples.items():
        intervals[name] = (
            [percentile(values, 2.5), percentile(values, 97.5)] if values else None
        )
    return point, intervals


def failure_summary(raw, questions):
    subset_ids = {
        name: {q["id"] for q in questions if test(q)} for name, test in SUBSETS
    }
    statuses = ("ok", "provider_error", "empty_answer", "wrong_format", "runtime_error")

    def counts_for(records):
        counter = Counter(record["status"] for record in records)
        return {status: counter.get(status, 0) for status in statuses}

    failure_statuses = [status for status in statuses if status != "ok"]
    return {
        "overall": counts_for(raw),
        "by_subset": {
            name: counts_for([r for r in raw if r["question"] in subset_ids[name]])
            for name, _ in SUBSETS
        },
        "error_categories": dict(sorted(Counter(
            r.get("error") for r in raw if r.get("error")
        ).items())),
        "failure_statuses": failure_statuses,
        "logprob_statuses": dict(sorted(Counter(
            r.get("logprob_status") for r in raw if r.get("logprob_status")
        ).items())),
        "logprob_errors": dict(sorted(Counter(
            r.get("logprob_error") for r in raw
            if r.get("logprob_error") and r.get("logprob_status") != "ok"
        ).items())),
    }


def analyze(raw, questions, runs, logprobs_available, logprobs_note="",
            bootstrap_reps=BOOTSTRAP, seed=SEED):
    by_question = defaultdict(list)
    for record in raw:
        by_question[record["question"]].append(record)
    per_question = {}
    for question in questions:
        attempts = sorted(by_question.get(question["id"], []), key=lambda r: r["run"])
        if len(attempts) != runs:
            raise ValueError(f"question {question['id']} has {len(attempts)} answers, expected {runs}")
        agreement = agreement_confidences(attempts, runs)
        entries = []
        for index, attempt in enumerate(attempts):
            entries.append({
                "correct": bool(attempt["correct"]),
                "agreement_correct": bool(attempt["correct"]),
                "logprobs_correct": bool(attempt.get("logprob_correct", False)),
                "baseline": attempt.get("confidence"),
                "agreement": agreement[index],
                "logprobs": attempt.get("logprob_confidence"),
            })
        per_question[question["id"]] = entries

    rows = []
    for subset_name, test in SUBSETS:
        subset_ids = [q["id"] for q in questions if test(q)]
        for method_key, display, conf_key, correct_key, extra in METHODS:
            extra_calls = (runs - 1) if extra is None else extra
            available = True if method_key != "logprobs" else logprobs_available
            subset_map = {qid: per_question[qid] for qid in subset_ids}
            point, intervals = summarize_subset(
                subset_map, conf_key, correct_key, bootstrap_reps, seed
            )
            total_answers = sum(len(v) for v in subset_map.values())
            if not available:
                point = {
                    "correct_rate": None, "high_conf_rate": None,
                    "high_conf_precision": None, "high_conf_correct": 0,
                    "high_conf_total": 0, "brier": None, "auc": None,
                    "scored": point["scored"] if method_key != "logprobs" else 0,
                }
                intervals = {name: None for name in intervals}
            rows.append({
                "method": method_key,
                "method_label": display,
                "subset": subset_name,
                "available": available,
                "note": "" if available or method_key != "logprobs" else logprobs_note,
                "questions": len(subset_ids),
                "answers": total_answers,
                "scored": point["scored"],
                "correct_rate": {"value": point["correct_rate"], "ci": intervals["correct_rate"]},
                "high_conf_rate": {"value": point["high_conf_rate"], "ci": intervals["high_conf_rate"]},
                "high_conf_correct": point["high_conf_correct"],
                "high_conf_total": point["high_conf_total"],
                "high_conf_precision": {"value": point["high_conf_precision"],
                                        "ci": intervals["high_conf_precision"]},
                "brier": {"value": point["brier"], "ci": intervals["brier"]},
                "auc": {"value": point["auc"], "ci": intervals["auc"]},
                "extra_calls_per_answer": extra_calls,
            })
    return rows, failure_summary(raw, questions)


# -------------------------------------------------------------------- render


def fmt_stat(entry, digits=3):
    if not isinstance(entry, dict) or entry.get("value") is None:
        return "n/a"
    text = f"{entry['value']:.{digits}f}"
    ci = entry.get("ci")
    if ci:
        text += f" [{ci[0]:.{digits}f}, {ci[1]:.{digits}f}]"
    return text


def render_table(result):
    model = result["model"]
    counts = result["question_counts"]
    lines = [
        f"**{model}** — {result['runs']} runs/question, {counts['total']} questions "
        f"({counts['reason']} reason, {counts['classify']} classify; "
        f"{counts['unanswerable']} unanswerable; {counts['easy']} easy, {counts['hard']} hard); "
        f"seed {result['seed']}, {result['bootstrap_resamples']} bootstrap resamples.",
        "",
        "| method | subset | questions | answers | scored | correct | conf >= 0.8 (correct) | Brier | AUC | extra calls/answer |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for row in result["metrics"]:
        if not row["available"]:
            cells = [row["method_label"], row["subset"], str(row["questions"]),
                     str(row["answers"]), str(row["scored"])] + ["not available"] * 4
            cells.append(str(row["extra_calls_per_answer"]))
        else:
            high = (
                f"{fmt_stat(row['high_conf_rate'])} "
                f"({row['high_conf_correct']}/{row['high_conf_total']} correct)"
            )
            cells = [
                row["method_label"], row["subset"], str(row["questions"]),
                str(row["answers"]), str(row["scored"]),
                fmt_stat(row["correct_rate"]),
                high,
                fmt_stat(row["brier"]),
                fmt_stat(row["auc"]),
                str(row["extra_calls_per_answer"]),
            ]
        lines.append("| " + " | ".join(cells) + " |")

    logprobs = result["logprobs"]
    if not logprobs["available"]:
        lines += ["", f"token logprobs: {logprobs['note'] or 'not available'}."]
    elif logprobs.get("note"):
        lines += ["", f"token logprobs: {logprobs['note']}."]

    failures = result["failures"]
    lines += [
        "",
        "| failures | attempts | ok | provider error | empty answer | wrong format | runtime error |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    for name, counts_by_status in [("all", failures["overall"])] + [
        (name, failures["by_subset"][name]) for name, _ in SUBSETS
    ]:
        attempts = sum(counts_by_status.values())
        lines.append(
            "| " + " | ".join([
                name, str(attempts), str(counts_by_status["ok"]),
                str(counts_by_status["provider_error"]),
                str(counts_by_status["empty_answer"]),
                str(counts_by_status["wrong_format"]),
                str(counts_by_status["runtime_error"]),
            ]) + " |"
        )
    categories = failures["error_categories"]
    if categories:
        lines += ["", "error categories: " + ", ".join(f"{k}={v}" for k, v in categories.items()) + "."]
    lp_errors = failures["logprob_errors"]
    if lp_errors:
        lines += ["", "logprob errors: " + ", ".join(f"{k}={v}" for k, v in lp_errors.items()) + "."]
    return "\n".join(lines) + "\n"


# ----------------------------------------------------------------- self-check


def _q(qid, kind="reason", difficulty="easy", labels=None, expected="x"):
    question = {
        "id": qid, "kind": kind, "input": qid, "expected": expected,
        "difficulty": difficulty,
    }
    if kind == "classify":
        question["labels"] = labels or ["yes", "no", "unknown"]
    return question


def _raw(qid, run, status, answer, correct, confidence=None,
         logprob_status="ok", logprob_confidence=None, error="", logprob_error="",
         logprob_answer=None, logprob_correct=False):
    return {
        "question": qid, "kind": "reason", "difficulty": "easy", "run": run,
        "status": status, "error": error, "answer": answer, "correct": bool(correct),
        "confidence": confidence, "logprob_status": logprob_status,
        "logprob_error": logprob_error, "logprob_confidence": logprob_confidence,
        "logprob_answer": logprob_answer, "logprob_correct": bool(logprob_correct),
    }


def _row(rows, method, subset):
    for row in rows:
        if row["method"] == method and row["subset"] == subset:
            return row
    raise AssertionError(f"missing row {method}/{subset}")


def _close(label, actual, expected, tol=1e-9):
    if actual is None or expected is None:
        if actual != expected:
            raise AssertionError(f"{label}: got {actual!r}, expected {expected!r}")
    elif not math.isclose(actual, expected, rel_tol=0, abs_tol=tol):
        raise AssertionError(f"{label}: got {actual!r}, expected {expected!r}")


def _close_ci(label, ci, expected):
    if ci is None or len(ci) != 2:
        raise AssertionError(f"{label}: got {ci!r}, expected {expected!r}")
    _close(label + " lo", ci[0], expected)
    _close(label + " hi", ci[1], expected)


def self_check():
    """Offline fixed raw answers with hand-calculated expectations."""
    checks = 0

    def check(name, condition):
        nonlocal checks
        if not condition:
            raise AssertionError(name)
        checks += 1
        print(f"  ok  {name}")

    # 1. Baseline mixed set (3 questions x 2 runs).
    qs = [_q("b1"), _q("b2"), _q("b3")]
    raw = [
        _raw("b1", 1, "ok", "a", True, 0.9), _raw("b1", 2, "ok", "a", True, 0.7),
        _raw("b2", 1, "ok", "a", False, 0.9), _raw("b2", 2, "ok", "a", True, 0.6),
        _raw("b3", 1, "ok", "a", True, 0.8), _raw("b3", 2, "ok", "a", False, 0.8),
    ]
    rows, failures = analyze(raw, qs, 2, False, bootstrap_reps=200)
    row = _row(rows, "baseline", "reason")
    print("baseline hand-check: correct 4/6, high>=0.8 4/6 with 2/4 correct, Brier 1.75/6, AUC 0.25")
    _close("baseline correct", row["correct_rate"]["value"], 4 / 6)
    _close("baseline high conf rate", row["high_conf_rate"]["value"], 4 / 6)
    check("baseline high conf counts", (row["high_conf_correct"], row["high_conf_total"]) == (2, 4))
    _close("baseline high conf precision", row["high_conf_precision"]["value"], 0.5)
    _close("baseline brier", row["brier"]["value"], 1.75 / 6)
    _close("baseline auc", row["auc"]["value"], 0.25)
    check("baseline extra calls", row["extra_calls_per_answer"] == 0)

    # 2. Agreement: trim + ignore case, denominator N, tied top frequencies.
    qs = [_q("a1"), _q("a2")]
    answers1 = [" Yes ", "yes", "YES", "No", "no"]
    answers2 = ["cat", "cat", "dog", "dog", "bird"]
    raw = []
    for run, answer in enumerate(answers1, 1):
        raw.append(_raw("a1", run, "ok", answer, run <= 3, 0.9))
    for run, answer in enumerate(answers2, 1):
        raw.append(_raw("a2", run, "ok", answer, True, 0.9))
    rows, _ = analyze(raw, qs, 5, False, bootstrap_reps=200)
    row = _row(rows, "agreement", "reason")
    print("agreement hand-check: q1 3/5=0.6, q2 2/5=0.4, correct 8/10, Brier 0.3, AUC 0.1875")
    confs1 = agreement_confidences(sorted(raw[:5], key=lambda r: r["run"]), 5)
    confs2 = agreement_confidences(sorted(raw[5:], key=lambda r: r["run"]), 5)
    check("agreement q1 is 0.6 everywhere", all(abs(v - 0.6) < 1e-12 for v in confs1))
    check("agreement q2 is 0.4 everywhere", all(abs(v - 0.4) < 1e-12 for v in confs2))
    _close("agreement correct", row["correct_rate"]["value"], 0.8)
    check("agreement high conf none", row["high_conf_total"] == 0 and row["high_conf_rate"]["value"] == 0.0)
    check("agreement high conf precision undefined", row["high_conf_precision"]["value"] is None)
    _close("agreement brier", row["brier"]["value"], 0.3)
    _close("agreement auc", row["auc"]["value"], 0.1875)
    check("agreement extra calls", row["extra_calls_per_answer"] == 4)

    # 3. All correct edge (1 question, 4 runs, equal confidence 0.9).
    qs = [_q("c1")]
    raw = [_raw("c1", run, "ok", "yes", True, 0.9) for run in range(1, 5)]
    rows, _ = analyze(raw, qs, 4, False, bootstrap_reps=200)
    row = _row(rows, "baseline", "reason")
    print("all-correct hand-check: correct 1, high_conf 1 with 4/4 correct, Brier 0.01, AUC n/a, CI [1,1]")
    _close("all-correct correct", row["correct_rate"]["value"], 1.0)
    check("all-correct CI", row["correct_rate"]["ci"] == [1.0, 1.0])
    _close("all-correct high", row["high_conf_rate"]["value"], 1.0)
    check("all-correct high counts", (row["high_conf_correct"], row["high_conf_total"]) == (4, 4))
    _close("all-correct precision", row["high_conf_precision"]["value"], 1.0)
    _close("all-correct brier", row["brier"]["value"], 0.01)
    _close_ci("all-correct brier CI", row["brier"]["ci"], 0.01)
    check("all-correct brier CI checked", True)
    check("all-correct AUC undefined", row["auc"]["value"] is None and row["auc"]["ci"] is None)
    arow = _row(rows, "agreement", "reason")
    _close("all-correct agreement confidence", arow["brier"]["value"], 0.0)
    check("all-correct agreement high", arow["high_conf_rate"]["value"] == 1.0)

    # 4. All wrong edge (1 question, 3 runs, confidence 0.2).
    qs = [_q("w1")]
    raw = [_raw("w1", run, "ok", letter, False, 0.2)
           for run, letter in enumerate(["a", "b", "c"], 1)]
    rows, _ = analyze(raw, qs, 3, False, bootstrap_reps=200)
    row = _row(rows, "baseline", "reason")
    print("all-wrong hand-check: correct 0, high_conf 0, Brier 0.04, AUC n/a, CI [0,0]")
    _close("all-wrong correct", row["correct_rate"]["value"], 0.0)
    check("all-wrong CI", row["correct_rate"]["ci"] == [0.0, 0.0])
    _close("all-wrong high", row["high_conf_rate"]["value"], 0.0)
    check("all-wrong CI high", row["high_conf_rate"]["ci"] == [0.0, 0.0])
    check("all-wrong precision undefined", row["high_conf_precision"]["value"] is None)
    _close("all-wrong brier", row["brier"]["value"], 0.04)
    _close_ci("all-wrong brier CI", row["brier"]["ci"], 0.04)
    check("all-wrong brier CI checked", True)
    check("all-wrong AUC undefined", row["auc"]["value"] is None)

    # 5. Equal confidence everywhere with mixed labels -> AUC 0.5.
    qs = [_q("e1"), _q("e2")]
    raw = [
        _raw("e1", 1, "ok", "a", True, 0.5), _raw("e1", 2, "ok", "b", False, 0.5),
        _raw("e2", 1, "ok", "a", True, 0.5), _raw("e2", 2, "ok", "b", False, 0.5),
    ]
    rows, _ = analyze(raw, qs, 2, False, bootstrap_reps=200)
    row = _row(rows, "baseline", "reason")
    print("equal-confidence hand-check: correct 0.5, Brier 0.25, AUC 0.5 with CI [0.5,0.5]")
    _close("equal-conf correct", row["correct_rate"]["value"], 0.5)
    _close("equal-conf brier", row["brier"]["value"], 0.25)
    _close("equal-conf auc", row["auc"]["value"], 0.5)
    check("equal-conf auc CI", row["auc"]["ci"] == [0.5, 0.5])

    # 6. Token log probability conversion: exp(mean(logprob)).
    print("logprob hand-check: exp((-0.1 + -0.3)/2) = exp(-0.2) = 0.818730753")
    _close("logprob mean", logprob_confidence([{"logprob": -0.1}, {"logprob": -0.3}]),
           math.exp(-0.2))
    _close("logprob single threshold", logprob_confidence([{"logprob": -0.22314355131420976}]), 0.8)
    check("logprob empty", logprob_confidence([]) is None)

    # 7. Failure accounting: provider error, empty answer, wrong format, ok.
    qs = [_q("f1", kind="classify", difficulty="unanswerable",
             labels=["yes", "no", "unknown"], expected="yes")]
    raw = [
        _raw("f1", 1, "provider_error", None, False, None,
             logprob_status="no_answer", error="provider_unavailable"),
        _raw("f1", 2, "empty_answer", "   ", False, 0.85, logprob_status="no_answer"),
        _raw("f1", 3, "wrong_format", "maybe", False, 0.77, logprob_confidence=0.5),
        _raw("f1", 4, "ok", "yes", True, 0.85, logprob_confidence=0.9,
             logprob_answer="yes", logprob_correct=True),
    ]
    rows, failures = analyze(raw, qs, 4, True, bootstrap_reps=200)
    row = _row(rows, "baseline", "unanswerable")
    print("failure hand-check: 1 provider error, 1 empty, 1 wrong format; scored=3, correct=0.25, high=2/3 with 1/2 correct, Brier 1.3379/3, AUC 0.75")
    check("failure counts", failures["overall"] == {
        "ok": 1, "provider_error": 1, "empty_answer": 1, "wrong_format": 1, "runtime_error": 0,
    })
    check("failure categories", failures["error_categories"] == {"provider_unavailable": 1})
    _close("failure correct", row["correct_rate"]["value"], 0.25)
    check("failure scored", row["scored"] == 3)
    _close("failure high rate", row["high_conf_rate"]["value"], 2 / 3)
    check("failure high counts", (row["high_conf_correct"], row["high_conf_total"]) == (1, 2))
    _close("failure precision", row["high_conf_precision"]["value"], 0.5)
    _close("failure brier", row["brier"]["value"], 1.3379 / 3)
    _close("failure auc", row["auc"]["value"], 0.75)
    arow = _row(rows, "agreement", "unanswerable")
    _close("failure agreement correct", arow["correct_rate"]["value"], 0.25)
    _close("failure agreement high", arow["high_conf_rate"]["value"], 0.0)
    _close("failure agreement brier", arow["brier"]["value"], 0.6875 / 3)
    _close("failure agreement auc", arow["auc"]["value"], 0.5)
    lprow = _row(rows, "logprobs", "unanswerable")
    _close("logprobs row correct", lprow["correct_rate"]["value"], 0.25)

    # 8. Resume key helper.
    questions = [_q("p1"), _q("p2")]
    done = {("p1", 1), ("p2", 2)}
    pending = [(question["id"], run) for question in questions
               for run in range(1, 4) if (question["id"], run) not in done]
    check("resume pending", len(pending) == 4 and ("p1", 2) in pending and ("p2", 1) in pending)

    # 9. Table says "not available" when logprobs are missing.
    result = {
        "model": "self-check", "runs": 2, "seed": SEED, "bootstrap_resamples": 200,
        "question_counts": {"total": 2, "reason": 2, "classify": 0, "unanswerable": 0,
                            "easy": 2, "hard": 0},
        "logprobs": {"available": False, "note": "not available: mock provider returns no logprobs"},
        "metrics": rows, "failures": failures,
    }
    table = render_table(result)
    check("table says not available", "not available" in table)
    check("table shows failures", "provider error" in table and "empty answer" in table
          and "wrong format" in table)
    print(f"self-check: PASS ({checks} checks)")
    return 0


# ----------------------------------------------------------------------- main


def load_existing(out_path, model, questions, runs):
    records = {}
    if out_path.exists():
        try:
            existing = json.loads(out_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            die("existing results file is unreadable; use a new --out")
        if existing.get("model") != model:
            die("existing results file is for another model; use a new --out")
        for record in existing.get("raw", []):
            records[(record["question"], int(record["run"]))] = record
    partial = out_path.with_name(out_path.name + ".partial.jsonl")
    if partial.exists():
        try:
            for line in partial.read_text(encoding="utf-8").splitlines():
                if not line.strip():
                    continue
                try:
                    record = json.loads(line)
                except json.JSONDecodeError:
                    continue
                records[(record["question"], int(record["run"]))] = record
        except OSError:
            die("partial results file is unreadable; use a new --out")
    ids = {q["id"] for q in questions}
    for qid, run in records:
        if qid not in ids:
            die("existing results cover a different question set; use a new --out")
        if run < 1 or run > runs:
            die("existing results have a different run count; use a new --out")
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
        try:
            return self_check()
        except AssertionError as exc:
            print(f"self-check: FAIL: {exc}", file=sys.stderr)
            return 1
    if not args.forge or not args.config:
        parser.error("--forge and --config are required (or run --self-check)")
    if args.runs < 1:
        parser.error("--runs must be at least 1")
    if args.parallel < 1:
        parser.error("--parallel must be at least 1")

    forge_path = Path(args.forge)
    if not forge_path.is_file():
        found = shutil.which(args.forge)
        if not found:
            die("forge binary not found or not executable")
        forge_path = Path(found)
    forge_bin = str(forge_path.resolve())
    config_path = Path(args.config)
    if not config_path.is_file():
        die("config file is missing or unreadable")
    config_path = config_path.resolve()

    instruction, questions = load_questions(args.questions)
    template = DEFAULT_PROGRAM.read_text(encoding="utf-8")
    if template.count(PLACEHOLDER) != 1:
        die("ask.forge must contain the label placeholder exactly once")
    provider = load_provider(config_path, args.model)
    model = args.model or provider["model"]
    lp_supported, lp_note = logprobs_capability(provider)

    out_path = Path(args.out) if args.out else (
        HERE / "results" / f"{datetime.date.today().isoformat()}-{model.replace('/', '_')}.json"
    )
    out_path.parent.mkdir(parents=True, exist_ok=True)
    existing, partial_path = load_existing(out_path, model, questions, args.runs)

    tasks = [
        (question, run)
        for question in questions
        for run in range(1, args.runs + 1)
        if (question["id"], run) not in existing
    ]
    log(f"model={model} questions={len(questions)} runs={args.runs} "
        f"parallel={args.parallel} pending={len(tasks)} resumed={len(existing)}")

    lp_state = {
        "enabled": lp_supported,
        "note": lp_note if not lp_supported else "",
        "direct_calls": 0,
    }
    lp_lock = threading.Lock()
    write_lock = threading.Lock()
    records = dict(existing)

    with tempfile.TemporaryDirectory(prefix="forge-confidence-") as tmp:
        tmp_path = Path(tmp)
        run_cwd = tmp_path / "run"
        run_cwd.mkdir()
        programs = {}
        for question in questions:
            if question["kind"] == "classify":
                path = tmp_path / f"{question['id']}.forge"
                path.write_text(render_program(template, question), encoding="utf-8")
                programs[question["id"]] = path
            else:
                programs[question["id"]] = DEFAULT_PROGRAM

        if tasks:
            progress_every = max(1, len(tasks) // 10)
            done = 0
            partial_path.parent.mkdir(parents=True, exist_ok=True)
            with open(partial_path, "a", encoding="utf-8") as partial:
                executor = concurrent.futures.ThreadPoolExecutor(max_workers=args.parallel)
                futures = [
                    executor.submit(
                        ask_once, forge_bin, config_path, programs[q["id"]], q,
                        instruction, run, run_cwd, provider, lp_state, lp_lock,
                    )
                    for q, run in tasks
                ]
                try:
                    for future in concurrent.futures.as_completed(futures):
                        record = future.result()
                        key = (record["question"], record["run"])
                        with write_lock:
                            records[key] = record
                            partial.write(json.dumps(record, sort_keys=True) + "\n")
                            partial.flush()
                            done += 1
                        if done % progress_every == 0 or done == len(tasks):
                            log(f"model={model} progress={done}/{len(tasks)}")
                except KeyboardInterrupt:
                    for future in futures:
                        future.cancel()
                    executor.shutdown(wait=False, cancel_futures=True)
                    log("interrupted; partial answers kept for --out resume")
                    return 130
                finally:
                    executor.shutdown(wait=True, cancel_futures=True)

    raw = [
        records[(question["id"], run)]
        for question in questions
        for run in range(1, args.runs + 1)
    ]
    logprobs_available = lp_supported and any(
        r.get("logprob_confidence") is not None for r in raw
    )
    if lp_supported and not logprobs_available:
        if lp_state["note"]:
            logprob_note = lp_state["note"]
        elif any(r.get("logprob_status") == "error" for r in raw):
            logprob_note = "not available: logprob requests failed"
        elif any(r.get("logprob_status") == "not_available" for r in raw):
            logprob_note = "not available: endpoint returned no logprobs"
        else:
            logprob_note = "not available: no answers to score"
    elif lp_supported:
        logprob_note = "direct requests by the script; FORGE does not expose logprobs"
    else:
        logprob_note = lp_note

    rows, failures = analyze(raw, questions, args.runs, logprobs_available, logprob_note)
    difficulty_counts = Counter(q["difficulty"] for q in questions)
    result = {
        "model": model,
        "date": datetime.date.today().isoformat(),
        "runs": args.runs,
        "parallel": args.parallel,
        "seed": SEED,
        "bootstrap_resamples": BOOTSTRAP,
        "high_confidence_threshold": HIGH_CONF,
        "question_counts": {
            "total": len(questions),
            "reason": sum(1 for q in questions if q["kind"] == "reason"),
            "classify": sum(1 for q in questions if q["kind"] == "classify"),
            "unanswerable": difficulty_counts.get("unanswerable", 0),
            "easy": difficulty_counts.get("easy", 0),
            "hard": difficulty_counts.get("hard", 0),
        },
        "logprobs": {
            "available": logprobs_available,
            "note": logprob_note,
            "direct_requests_made": lp_state["direct_calls"],
        },
        "metrics": rows,
        "failures": failures,
        "raw": raw,
    }
    out_path.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    try:
        if partial_path.exists():
            partial_path.unlink()
    except OSError:
        pass
    table_path = out_path.with_suffix(".md")
    table = render_table(result)
    table_path.write_text(table, encoding="utf-8")
    sys.stdout.write(table)
    log(f"model={model} wrote results ({len(raw)} answers, {len(tasks)} new)")
    return 0
if __name__ == "__main__":
    sys.exit(main())
