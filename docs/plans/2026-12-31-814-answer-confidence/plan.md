---
plan: 814-answer-confidence
issue: 814
tier: M
protocol_version: 1
base: ab0a49c
slices: 3
---
# Confidence of a model answer: measured or unknown

## Contract
1. **Measured.** For a provider that returns token probabilities, the confidence of a `reason` or `classify` answer is the geometric mean of the probabilities of its answer tokens, `exp(mean(logprob))`. This is the formula measured in `bench/confidence`. Reasoning tokens, tool names and arguments do not count; if the answer tokens cannot be told apart from others, or data is missing or malformed, the confidence is unknown. The request itself never fails because of this data.
2. **Unknown.** Otherwise the confidence is unknown: a state of its own, not a number. `x.sure` (also with `above:`), `x.unsure` and `x.unreliable` do not match; `else` runs. One line on stderr per provider and run says why and what can be done.
3. **Set by the user.** `assumed_confidence = <0..1>` in a `[providers.<name>]` section is used for answers of this provider whose confidence is unknown. It never replaces a measured value. The trace shows it as set by the config. No default, no value in templates or examples without a comment.
4. **Labels.** A `classify` answer that is not one of the labels after trimming has confidence 0.0, with every provider; its text is kept. The check comes before the trace event. Answers from old recordings are exempt (9).
5. **Derived values.** Everything computed from an unknown value is unknown, except that 0.0 stays 0.0. A pure function cannot turn unknown into a number. Agreement of a pool is a number of its own, also for unknown members; `fastest` returns early only for a `sure` answer. Outside this plan: `learn` stores its own number and ignores the confidence of the answer (own issue).
6. **Skills.** A model skill without tool calls: as 1-3, at most `default_confidence`. After a tool call no probabilities are requested: unknown, or the assumed value, at most `default_confidence`. Command skills, `command` and `exec`: no change.
7. **Supervision.** Unknown turns do not count for "low confidence" (stuck) or "hallucination"; the other signs do. The two confidence checks need a full window of known values.
8. **Support.** `logprobs = true | false` per provider. Without it, OpenAI-compatible providers are asked for probabilities; `false` leaves the field out. If the endpoint refuses the request and its error text, in any format, names `logprobs`, the registry repeats it once without the field, after the budget check, and leaves the field out for the rest of the run. For any other refusal of a first request the error stays as it is, with a hint to `logprobs = false`. An answer without probabilities is unknown and is not repeated.
9. **Recordings.** New recordings hold the confidence and its origin; replay returns the same. Old ones without it load and keep today's estimate, marked as such, so that branches of existing `forge test` files do not change: neither the label rule nor the tool rule applies to them. A later change of `assumed_confidence` does not change a recorded value. The estimate exists nowhere else.
10. **Mock provider.** 0.85, marked as mock; tests can set another number or unknown.
11. Stored agent memory and sessions from before the change load unchanged; unknown survives saving and loading.
12. `forge check` warns about a `when` chain with `sure`, `unsure` and `unreliable` on a model answer without `else`.
13. The thresholds 0.8 and 0.5 stay. No extra model call. The trace has `confidence` as a number or `null`, and its origin.

## Decisions
| Point | claude | codex | agy | Decision and reason |
|---|---|---|---|---|
| Value | lowest token | arithmetic mean | geometric mean | Geometric mean: it is what was measured (AUC 0.89 and 0.93), the lowest token falls with the length of a text, the arithmetic mean hides one doubtful token |
| No probabilities | 0.5 | 0.0 with a marker | own state, `Option` | Own state. A number below 0.5 makes `StuckDetector` treat every agent of such a provider as stuck (`src/runtime/agent.rs`), and 0.5 is invented. The type makes the compiler show every reader |
| Way out for such providers | none | explicit migration | none; pool or `else` | **Owner's decision:** unknown, with a number that the user may set per provider. The number is then the user's statement, visible in the trace |
| Off-list answer | at most 0.3 | no valid confidence | 0.0 | 0.0: that it is wrong is known, not unknown |
| Long texts | unknown above a length | mean, documented | mean, documented | Mean; the reference says that it measures wording, not each statement, and that long texts were not measured |
| Finding out support | ask, repeat once | off by default | ask, repeat once in the registry | Ask. Off by default would make every answer unknown until someone finds the switch. The repeat is in the registry because only there the budget is checked |
| What counts as refusal | names the field | names the field | also general phrases | Only if the message names `logprobs`; anything else could hide a real error |
| Old recordings | today's estimate | today's estimate | 0.85 or unknown | Today's estimate, marked |

| Chain without `else` | open | warning | warning for the three-part chain | Warning only for the three-part chain; a single `when x.sure` without `else` is common and right |
| Order of slices | providers first | providers and runtime together | together, or first step without effect | Runtime first: it can carry unknown before anything produces it, so each step is complete and testable, and no temporary code is needed |

## Slices
| Slice | Owns | Risk |
|---|---|---|
| 1 Runtime can carry unknown: `Option<f32>`, one function for combining, predicates, pools, supervision, transition message, trace `null`, cost page, storage. Nothing produces unknown yet, so no program changes | `src/types.rs`, `src/runtime/{confidence,executor,skill_executor,pool,agent,verification,cost_aggregator,memory,session_manager}.rs`, `src/tracer.rs`, tests | high |
| 2 Providers and rules: request, parsing, repeat, config, mock, recordings; use in `reason`, `classify`, skills; label rule; removal of the estimate | `src/llm/**`, `src/config.rs`, `src/runtime/{executor,skill_executor}.rs`, `templates/init/**`, tests | high |
| 3 Checker warning, reference, README, card, examples, schema text, CHANGELOG (breaking), benchmark reads FORGE's own number without a second request | `src/checker/uncertain_checker.rs`, `src/diagnostic_codes.rs`, docs, `examples/**`, `bench/confidence/**` | low |

The slices follow each other. An open change (#643 slice 3) touches `src/main.rs`, `src/build.rs`, `src/runtime/{http_server,server_wiring,task_owner}.rs`: not in the slices above.

## Acceptance
- `bench/confidence/run.py` with the confidence from FORGE itself: AUC above 0.8 for `reason` and `classify`, no extra call.
- A provider without probabilities: no failed request, `else` runs, `null` in the trace; with `assumed_confidence` the branch follows the number and the trace says so.
- An endpoint that refuses the field: one repeat, none when the budget is used up, and the answer arrives.
- Old recordings: same branches as before. New: same confidence on replay.
- `cargo test`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `forge test` on all examples.

## Not built
New syntax such as `when x.unknown`, calibration per model, voting, a table of providers, probability of each label.

## Known risk
Programs on a provider without probabilities take `else` until the user sets a number or adds a pool. A chain of `sure`/`unsure`/`unreliable` without `else` matched always and now matches nothing for unknown; the check warns. A fluent wrong answer can still be `sure`: token probability is not truth.
