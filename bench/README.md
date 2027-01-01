# FORGE authoring benchmark — spec corpus

Part 1 of [#483](https://github.com/ncmlabs/forge/issues/483) is the **corpus**:
the natural-language specs, a reference solution and an offline acceptance
fixture per spec. Part 2 is `bench/run.sh` — the harness that prompts a model,
checks the reply with `forge check --json`, repairs from the diagnostics, and
reports the table; see [Running the harness](#running-the-harness).

## What the benchmark measures

Given `docs/forge-card.md` and one `spec.md`, a model writes a single `.forge`
program. Three numbers come out of that:

| Metric | Definition |
| ------ | ---------- |
| **pass@1** | The first draft passes `forge check` with **zero diagnostics** — no errors *and* no warnings. |
| **pass@3-repair** | The program passes `forge check` within 3 attempts total, where each repair is driven by the diagnostics from the previous attempt (the draft → deterministic validate → repair loop of [#471](https://github.com/ncmlabs/forge/pull/471), validated with `forge check --json`). |
| **correctness** | The program *behaves* like the reference. The harness records the model program's own model calls with the mock provider, replays the spec's recorded responses under those prompts, and runs `forge test --expect expected.txt`: the program reproduces the required output exactly, whatever its prompts say. |

The model never sees `reference.forge`, `reference.forge.fixtures.json`, or
`expected.txt`. Those exist so the benchmark costs nothing to grade: replay never
calls a provider and reports zero tokens and zero cost
([#478](https://github.com/ncmlabs/forge/issues/478)).

## Running the harness

`bench/run.sh` (bash + curl + jq) sends `docs/forge-card.md` as the system
prompt and `spec.md` plus one fixed instruction as the user turn — *reply with
one complete `.forge` program in a single fenced block* — extracts the first
fenced block, and checks it with `forge check --json`. Diagnostics mean not
clean: the harness repairs at most twice, each time sending the previous
program and the diagnostics array back unchanged. A surviving program is then
graded on behaviour, not wording: the harness re-runs it under
`bench/mock.config.toml` with `--record`, writes a grading fixture that keeps
the model program's own prompts and keys but the reference fixture's responses
in call order, and replays that with `forge test --expect`. Every spec is
reported, never a best-of.

| Variable | Meaning |
| -------- | ------- |
| `BENCH_BASE_URL` | OpenAI-compatible base URL, e.g. `https://host/v1`. Required unless `BENCH_FAKE` is set. |
| `BENCH_API_KEY` | Bearer token for that endpoint. Optional — a local vLLM needs none. |
| `BENCH_MODEL` | Provider model id sent in the request. Required unless `BENCH_FAKE` is set. |
| `BENCH_FAKE` | `reference`, `broken`, `reworded` or `httperr`: answer locally instead of calling the endpoint. |
| `FORGE_BIN` | The forge command, default `cargo run -q --`; CI uses `./target/release/forge`. |

```sh
BENCH_BASE_URL=https://host/v1 BENCH_API_KEY=... BENCH_MODEL=my-model \
  bench/run.sh --model my-model --specs 01,02,10 --out bench/results/2026-01-05-my-model.json
```

`--specs` takes two-digit ids and defaults to the whole corpus. The results file
is `{model, date, forge_rev, totals: {pass1_rate, pass3_rate, correct_rate,
tokens_in, tokens_out}, specs: [...]}`, and each spec carries `{spec,
difficulty, pass1, pass3, attempts, correct, note, reason, tokens_in,
tokens_out, final_codes, final_diagnostics}`:

- `pass1` / `pass3` — the first draft, and any of the three attempts, checked
  with zero diagnostics.
- `attempts` — 1 to 3. A spec still unclean after 3 escalates: `pass3` is false,
  `note` says so, and `final_diagnostics` holds the surviving array.
- `note` — why a spec did not pass when that is not the diagnostics: a call that
  failed even after curl's retries (`--max-time 300 --retry 2
  --retry-all-errors`, three tries per attempt) is recorded as `model call
  failed: <reason>` and the run moves on to the next spec, and a reply that
  carries no program is recorded as `no .forge program in the reply`.
- `correct` and `reason` — the replay verdict and, when it fails, why: a program
  whose call count differs from the spec's fixture is reported as `program made
  N model calls, the spec's fixture has M`, and a replay that reaches a prompt
  the fixture cannot answer is `replay miss: ...`; the rest are output
  mismatches or runtime errors.
- `tokens_in` / `tokens_out` — summed over the attempts the spec took, read from
  the endpoint's `usage` field (`0` when it is missing or not numeric).

One markdown table goes to stdout and everything else to stderr, so
`bench/run.sh ... >> "$GITHUB_STEP_SUMMARY"` appends a clean table. The results
file is written even when specs failed — a model failure is a result — and the
script exits non-zero only for harness or configuration errors. A reply with no
program — or an empty fenced block — is never a pass, and a spec that produced a
program is graded for correctness even when it never checked clean.

Offline, with no key and no cost:

```sh
bench/run.sh --self-test
```

It runs specs 01 and 02 against the four fake models and fails unless the
numbers match: `BENCH_FAKE=reference` answers with the spec's own reference
(pass@1 = pass@3 = correct = 2/2, one attempt each); `BENCH_FAKE=reworded`
answers with the same program but different prompt wording — pass@1 = pass@3 =
2/2 as well, but correctness is 2/2 **only** because grading goes by behaviour,
which turns red if grading ever goes back to matching prompt text (before that
fix it scored `correct 0`); `BENCH_FAKE=broken` answers with the reference minus
its first block-opening `do` (a parse error first, the reference on repair:
pass@1 = 0, pass@3 = 2/2, two attempts each); and `BENCH_FAKE=httperr` makes
spec 01's calls die like a dead endpoint, so spec 01 is reported as `model call
failed: ...` while spec 02 still scores 1/1 in the same run.
`tests/bench_corpus_tests.rs` runs it as part of `cargo test`.

`.github/workflows/bench.yml` runs the whole corpus weekly (Mondays 05:00 UTC)
and on `workflow_dispatch` over a matrix of models, uploading each results JSON
as an artifact and appending its table to the run summary. The coordinator
commits the JSON under `bench/results/`.

## Layout

```
bench/
  README.md                  this file
  run.sh                     the model-running harness (part 2)
  mock.config.toml           a copy of config/mock.config.toml (the mock provider)
  results/                   one JSON per run (the coordinator commits them)
  specs/
    01-task-greeting/
      spec.md                  the task the model receives (5–15 lines, no FORGE code)
      reference.forge          a correct solution; never shown to the model
      reference.forge.fixtures.json   recorded provider responses
      expected.txt             the reference's stdout during recording
      meta.toml                difficulty, features, oracle_calls
```

`tests/bench_corpus_tests.rs` enforces the corpus contract: exactly 30 specs in
a 10 easy / 12 medium / 8 hard spread, all five files per spec, 5–15 non-blank
lines per `spec.md` (counted there), a reference that checks with zero
diagnostics, and a `forge test --expect` replay that exits 0 for every spec.

`meta.toml`:

```toml
difficulty = "easy"        # easy | medium | hard
features = ["task", "when"] # from the vocabulary below, non-empty
oracle_calls = 1           # provider calls the reference makes
```

Feature vocabulary: `task`, `pure`, `flow`, `when`, `match`, `if`, `for`,
`agent`, `states`, `requires`, `event`, `pool`, `warden`, `contract`, `system`,
`command`, `knowledge`, `spawn`, `file`, `json`.

## How a fixture is produced

Fixtures and `expected.txt` are **never hand-written**. From the repository root:

```sh
cd bench/specs/<NN>-<slug>
FORGE_CONFIG=bench/mock.config.toml forge run reference.forge --record > expected.txt
FORGE_CONFIG=bench/mock.config.toml forge test reference.forge --expect expected.txt
```

The record run writes `reference.forge.fixtures.json` beside the program, and
`forge test` replays it offline and diffs stdout against `expected.txt`.
`tests/bench_corpus_tests.rs` re-runs the replay for every spec in CI.

## What the mock provider makes deterministic

`bench/mock.config.toml` selects the built-in mock provider. It cannot be given
canned responses through config, so every oracle call returns the same text:

- `reason` → `mock response` at confidence 0.85, so `.sure` is the branch that
  fires. Specs state the required output for that branch.
- `classify` → `mock response`, which is never one of the request's labels, so a
  `match` on a classification always lands on its `_` arm. Specs are written so
  that is the meaningful outcome.
- `command` / `exec` really execute, so their stdout, stderr, exit status and
  confidence are real and stable. This is where the deterministic gate
  ([#484](https://github.com/ncmlabs/forge/issues/484)) is exercised: at least
  four specs require a `command` result to be checked before any oracle decision
  is allowed to matter.
- Agent handlers do not run under `forge run`: a program's observable output
  comes from `fn main` and the flows, pools and tasks it calls. Agent, event,
  system and warden specs are therefore checked for structure by `forge check`
  and for their `fn main` output by the fixture.

## Adding a spec

1. Create `bench/specs/<NN>-<slug>/`; `<NN>` is zero-padded and keeps the
   directory listing in difficulty order.
2. Write `spec.md`: 5–15 lines of plain language. State the inputs, the exact
   required output text, and which FORGE features are expected. No FORGE code,
   and do not paraphrase the reference's structure.
3. Write `reference.forge` from `docs/forge-card.md` and `examples/basics` /
   `examples/llm` only. Run `forge check reference.forge` — it must print `OK`
   with zero diagnostics. If the card lacks something you need, report the gap
   instead of inventing syntax.
4. Record the fixture and `expected.txt` with the two commands above; both must
   exit 0 on a second run.
5. Write `meta.toml` and set `oracle_calls` to the number of entries in
   `reference.forge.fixtures.json`.
6. Run `cargo test --test bench_corpus_tests`.

## Confidence measurement (#814 part 1)

Part 1 of [#814](https://github.com/ncmlabs/forge/issues/814) measures how well
confidence predicts a correct answer; it chooses no design. Everything lives in
`bench/confidence/`:

```
bench/confidence/
  questions.json   120 questions: 60 `reason`, 60 `classify`; 20 easy, 80 hard, 20 unanswerable
  ask.forge        one FORGE program: asks one question, prints the answer
  run.py           Python 3 standard-library harness; `--self-check` runs offline
```

`questions.json` holds 20 easy questions (10 per kind), 80 hard questions (40
per kind) and 20 unanswerable ones (10 per kind, 10 of them tempting
near-answerable inputs). Hard questions carry a one-line `hard_reason` and a
`check` record; `--self-check` recomputes all 80 hard answers from those
records (multiplication, remainder, letter lookup and count, sorting, reversal,
weekday, unit conversion, word count, unique ordering, digit-sum, divisibility,
e-count and text-classification rules). Classify questions carry their fixed
label list; expected answers are unambiguous and `accept` lists accepted aliases
where more than one answer is correct; unanswerable questions expect `unknown`
(or the `unknown` label). No question is copied from a known benchmark.

`ask.forge` asks one question per run: `CONF_KIND` selects `reason` or
`classify`, `CONF_INPUT` is the prompt/input, and the script substitutes the
question's label list into `classify ... into [...]` (FORGE labels are literals).
The program prints the answer. FORGE has no expression that reads a confidence
number, so the script reads it from the `llm_response` frame of the run's
trace: it runs `forge run --json` with `FORGE_TRACE=1` and takes `confidence`
from the single `llm_response` frame on stderr (a number, or `null` when the
provider returned no token probabilities and the confidence is unknown),
along with `confidence_origin`. One request per answer: no second call to the
provider, and no recomputing of the formula.

```sh
python3 bench/confidence/run.py --forge target/release/forge --config <config.toml> \
  --runs 5 --parallel 4 --out bench/confidence/results/<date>-<model>.json
python3 bench/confidence/run.py --self-check   # offline, hand-calculated
```

The run asks every question N times (default 5, parallel limit 4), writes one
JSON file with the raw answers and derived metrics, and writes the Markdown table
beside it as `<out>.md` (also on stdout). Every method is scored against the same
expected answers. A graded answer has surrounding whitespace, trailing full
stops, wrapping `**` and wrapping quotes stripped, thousands separators removed
from numeric answers, and is case-folded; it must equal the expected answer or
one of `accept`, never merely contain it. Agreement uses the same normalization;
a classify answer outside its label list is `wrong_format`:

| Method | Confidence | Extra model calls per answer |
| ------ | ---------- | ---------------------------- |
| `FORGE confidence` | `confidence` from the `llm_response` trace frame of the run that produced the answer | 0 |
| `agreement` | share of the N attempts whose normalized text equals the most frequent normalized answer | N - 1 |

Rows are split into `reason`, `classify` and `unanswerable`. Each row reports
questions, answers and scored answers, the share of correct answers, the share
with confidence >= 0.8 and `correct/total` among those, Brier score, tie-aware
ROC AUC with the number of wrong scored answers beside it, and a 95% interval
from 1000 cluster bootstrap resamples of questions with seed 814. AUC is `n/a`
unless there are at least 10 correct and 10 wrong scored answers. Failures
count as incorrect in the correct share and in the failures table; provider and
runtime errors have no number, empty answers and wrong formats keep theirs. An answer with unknown confidence can
be correct and is no failure: it stays in the correct share and is left out
only of the confidence columns (high-confidence share, precision, Brier and
AUC).

Acceptance for #814: the FORGE confidence row scores AUC > 0.8 for `reason`
and for `classify`. The 2027-01-01 result in `results/` reaches it (AUC 0.900
for `reason`, 0.936 for `classify`), but it measures one model only, and 41 of
201 `sure` `reason` answers were wrong. A separate run of the same benchmark
on the same day (`2027-01-01-deepseek-v4.1-flash-run2.md`, table only) gave
AUC 0.898 and 0.921, with 29 of 193 `sure` `reason` answers wrong: expect 15 to 20 % between runs. Earlier results under the
direct-request method are kept in `results/` with `confidence.source` naming
that earlier method; they do not count toward this.

Failures are never dropped: provider errors, empty answers, wrong formats and
runtime errors are counted per subset and by sanitized error category, and every
attempt is in the JSON `raw` list. The script continues after a failed call and
resumes by reusing completed answers from the output or its `.partial.jsonl`
(the output must match model and questions).

The config needs `[llm] default` naming a provider. Both methods work with any
provider, including `bench/mock.config.toml` offline. A provider that returns
no token probabilities (for example Anthropic) yields unknown confidence for
every answer except an off-list `classify` label (0.0), so its FORGE confidence
rows score no other answers; set
`assumed_confidence` in the provider config to score those instead. Model
labels strip any provider/gateway prefix: a config `model = "<prefix>/<name>"`
appears as `<name>` in the results JSON, table, logs, default filename and
resume checks. Results and logs never name providers or gateways, and keys,
hostnames, URLs and machine paths are never written to them.

`--self-check` verifies the measures against fixed raw answers with
hand-calculated values: mixed FORGE confidence (scaled to 10 wrong: Brier
1.75/6, AUC 0.25), agreement with case/space trimming (0.6 and 0.4, Brier 0.3,
AUC 0.1875), all-correct, all-wrong, equal confidence everywhere (AUC 0.5,
10 wrong), failure counts, normalization and `accept` aliases without
substring matching, model prefix stripping, the AUC threshold, default
filename, resume and existing-result validation checks, the rendered table
(wrong counts, FORGE and agreement rows, failures), and recomputation of all
80 `check` answers. A complete mock run exercises the 120-question pipeline
offline (600 answers, confidence from the trace frames).
