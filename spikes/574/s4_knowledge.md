# S4 — scoped knowledge (spike #574)

Files: `s4_knowledge.forge` (probe), `s4_aux_b_as_a.forge` (scope-swap check),
`s4_aux_recall_syntax.forge` (bounded-recall syntax attempt, expected to fail `check`).

## Question

Can a lesson learned in scope A be recalled in scope A, stay invisible from scope B and from an
ordinary worker, and be corrected later? Can a caller ask for references/IDs before text, or limit
results to N? Is scope isolation access control or only a filter? Does any step make a network or
embedding call?

## Command

```sh
export PATH=$HOME/.cargo/bin:$PATH
export FORGE_STORAGE_ROOT=$PWD/.cache/spike574/store
rm -rf .cache/spike574 && mkdir -p .cache/spike574
# 1) run from clean state
FORGE_MOCK=1 timeout 60 ./target/debug/forge run spikes/574/s4_knowledge.forge
# 2) run again, store now on disk
FORGE_MOCK=1 timeout 60 ./target/debug/forge run spikes/574/s4_knowledge.forge
# 3) correction
FORGE_MOCK=1 timeout 60 ./target/debug/forge send spikes/574/s4_knowledge.forge correct \
  "contract lesson ZX-MARKER-574: retry budget is five (supersedes three)"
# 4) recall after correction
FORGE_MOCK=1 timeout 60 ./target/debug/forge send spikes/574/s4_knowledge.forge ask "retry budget contract"
# 5) scope swap: a B-side agent that declares project_id "pkg-a"
FORGE_MOCK=1 timeout 60 ./target/debug/forge send spikes/574/s4_aux_b_as_a.forge ask "retry budget contract"
# 6) prompt audit
FORGE_MOCK=1 FORGE_TRACE=1 timeout 40 ./target/debug/forge run spikes/574/s4_knowledge.forge 2>&1 | grep llm_request
# 7) bounded / reference recall syntax
./target/debug/forge check spikes/574/s4_aux_recall_syntax.forge
```

## Observed output

Step 1 (clean store) and step 2 (store on disk) produce the same three lines:

```
system 's4': starting
system 's4': spawned 3 agent(s), 0 warden(s)
A_RUN_SURE|contract lesson ZX-MARKER-574: retry budget is three
B_NONE|
W_SURE|mock response
EXIT=124
```

`keeper_b` and `worker` both handle `FromA` concurrently, so their two lines can appear in either
order between runs; the content is identical in both runs.

`EXIT=124` is `timeout` killing the run: the two subscribing agents (`keeper_b`, `worker`) `retire`,
but the process never exits — see "Guarantee owner". All probe output lands before the kill.

Step 3 (`correct`) prints nothing, `EXIT=0`. Step 4 (recall in scope A after the correction):

```
A_ASK_SURE|contract lesson ZX-MARKER-574: retry budget is three
---
contract lesson ZX-MARKER-574: retry budget is five (supersedes three)
```

Both entries are returned, joined by `---`, **stale first**, with a single confidence that still
dispatches as `.sure`. Step 5 (a B-side agent that simply declares `project_id: "pkg-a"`):

```
B_AS_A_SURE|contract lesson ZX-MARKER-574: retry budget is three
---
contract lesson ZX-MARKER-574: retry budget is five (supersedes three)
```

Step 6:

```
{"event":"llm_request","operation":"reason","prompt_len":52,"ts_ms":27}
{"confidence":0.8500000238418579,"cost_usd":0.0,"event":"llm_response","model":"mock-model","operation":"reason","provider":"mock","tokens_in":13,"tokens_out":3,"ts_ms":27}
```

52 is exactly the length of the literal prompt `Summarize the retry budget contract for objective O1`
(verified with `printf | wc -c`). The marker is not in it. Note what the frame does **not** contain:
the prompt body. `src/tracer.rs:194-202` emits only `operation` and `prompt_len`, so an operator
cannot read back what a worker was actually asked without re-deriving it from source.

Step 7 (`recall "{q}" limit 2`, the natural attempt):

```
[E001] Error: expected comparison op, additive op, multiplicative op
    ╭─[ spikes/574/s4_aux_recall_syntax.forge:11:26 ]
    │
 11 │     prior = recall "{q}" limit 2
    │                          ┬
    │                          ╰── parse error here
────╯
EXIT=1
```

`recall "{q}" limit: 2`, `recall "{q}" top 3` and `recall refs "{q}"` fail with the same E001 at the
same position. `grammar/forge.pest:807` is `recall_expr = { "recall" ~ _s ~ string_arg }` — the query
string is the entire expression; there is no bounded form and no reference-only form. The token
budget exists but is not reachable from source: `src/runtime/executor.rs:3414-3416` hardcodes
`ks.recall(&query_text, 2000)`.

Provenance on disk, `.cache/spike574/ks/pkg-a/knowledge.json` (trimmed):

```json
[
  {"id": "d3dd0b50-…", "content": "contract lesson ZX-MARKER-574: retry budget is three",
   "source": "Direct", "confidence": 1.0, "category": "CONTRACT", "project_id": "pkg-a",
   "created_at": "2026-12-17T14:15:03.206266619Z", "last_accessed": "2026-12-17T14:18:22.940264523Z",
   "access_count": 6, "success_associations": 0},
  {"id": "31b23747-…", "content": "contract lesson ZX-MARKER-574: retry budget is five (supersedes three)",
   "source": "Direct", "confidence": 1.0, "category": "CONTRACT", "project_id": "pkg-a",
   "created_at": "2026-12-17T14:17:15.015878719Z", "last_accessed": "2026-12-17T14:18:22.940269876Z",
   "access_count": 3, "success_associations": 0}
]
```

Written: `id`, `content`, `source`, `confidence`, `category`, `project_id`, `created_at`,
`last_accessed`, `access_count`, `success_associations`. Readable back through `recall`: **`content`
only** — `recall` returns the concatenated `content` strings (`src/runtime/knowledge_store.rs:332`,
`:382`) as one `Text` with one confidence. No id, category, timestamp or access count is reachable
from a FORGE program. The store directory holds only `ks/pkg-a/knowledge.json`; no `pkg-b` file is
ever created because a recall over an empty store returns before `save()` (`:290-296` vs `:384`).

## Verdict

`awkward`.

- Recall in scope A works and survives a process restart; scope B is blind to the marker under
  `forge run`, in both runs (`B_NONE|`), and the ordinary `worker` never receives the marker
  (52-char prompt, no knowledge store).
- Correction is **not** expressible: `learn` only appends (`src/runtime/knowledge_store.rs:263-285`
  dedupes only on an exact content match), recall returns stale and current entries together in
  TF-IDF order, and neither the program nor the trace can tell which is current.
- Bounded recall and reference-first recall are impossible in the language.
- Scope isolation is a **filter**, not access control (step 5).
- The probe cannot exit cleanly: a subscribing agent that `retire`s hangs the run.

## Guarantee owner

- **Scope isolation — runtime, and only in `forge run`.** `AgentProcess::new` builds the store from
  that agent's own `knowledge store:` block (`src/runtime/agent.rs:348-401`) and reads/writes
  `{root}/{project_id}/knowledge.json` (`src/runtime/knowledge_store.rs:136-142`); `recall` drops
  entries whose `project_id` differs (`:301-309`). Both agents happened to have separate stores here
  because `TaskExecutor::run` builds the system with the 5-argument `SystemRuntime::new`
  (`src/runtime/executor.rs:1094-1104`), which never calls `with_shared_knowledge_store` and leaves
  `storage: None` (`src/runtime/system.rs:77-85`, `:234`). Nothing in the compiler enforces scope;
  a program is free to declare any `project_id`.
- **Read-not-observed warning.** `forge serve` takes the *first* agent's knowledge declaration
  (`src/main.rs:3123-3131`), shares that single store with every knowledge-declaring agent
  (`src/main.rs:2971-2982` → `src/runtime/executor.rs:1139-1143` → `src/runtime/system.rs:390-396`),
  so under `serve` `keeper_b` would read `pkg-a`. Not exercised here: it needs a listening socket,
  which this spike forbids. Treat the `serve` path as unverified.
- **No access control anywhere.** `KnowledgeStore::new_scoped(store_path, project_id, …)` receives
  the scope as a plain program value (`src/runtime/agent.rs:370-399`); there is no principal,
  identity or permission check in the store (`src/runtime/knowledge_store.rs` has no auth concept).
  Step 5 is the observed consequence.
- **No network, no embeddings.** `src/runtime/knowledge_store.rs` imports only `std::fs`, `chrono`,
  `serde`, `uuid` (`:5-15`); retrieval is an in-process TF-IDF inverted index (`:437-461`), and
  persistence is `fs::write`/`fs::read_to_string` of JSON (`:414-433`). Embeddings exist only for
  `data.embed`/`data.search` (`src/runtime/executor.rs:2396-2441`) and are never on the
  learn/recall path. Step 6's `llm_response` shows `provider: "mock"`, `cost_usd: 0.0` for the one
  `reason` call.
- **No promise about currency.** Append-only, score-ordered concatenation is what the runtime does;
  nothing else is claimed.
- **The hang is a runtime guarantee, inverted.** `EventBus::subscribe` hands out an `mpsc::Receiver`
  while the bus keeps the `Sender` in `subscribers` forever (`src/runtime/event_bus.rs:74-90`); there
  is no `unsubscribe`. After `retire` breaks the agent loop, `AgentProcess::run` awaits its forwarder
  tasks (`src/runtime/agent.rs:979-982`), whose `rx.recv()` never resolves → the agent task never
  finishes → `SystemRuntime::start`'s monitor loop never sees an empty agent set
  (`src/runtime/system.rs:624-629`) → `forge run` hangs. Observed as `EXIT=124` with
  `AgentShutdown` traced for `keeper_a` (channel closed) but never for `keeper_b`/`worker`.
  Trace frames for the retiring agents read `"status":"error"` because `RetireSignal` is returned as
  an error from `dispatch` before the success path (`src/runtime/agent.rs:625-636`).

## Principle notes

- **Principle I (Honesty).** A superseded lesson comes back with the same `.sure` dispatch as the
  current one, and the stale entry is returned first. The store knows `created_at` and
  `access_count`; the language cannot express "this is the current one". Model confidence and
  evidence currency are conflated — the worst case Principle I is written against.
- **Principle VIII (Accountability).** The store writes full provenance, but `recall` exposes only
  the text, and `llm_request` carries `prompt_len` instead of the prompt. A decision that used a
  recalled lesson cannot be reconstructed from the trace: no entry id, no category, no timestamp,
  no prompt body.
- **Principle IX (Boundary).** `project_id` sits on the wrong side of a trust boundary: it is a
  program-supplied string, not an enforced scope, so "private marker" is a convention the
  application must police.
- **Principle V (Supervision).** The unsubscribe gap means a subscribing agent cannot be cleanly
  retired under `forge run`; supervision cannot bring a run to a bounded end.

## Smallest remedy

1. **Currency (blocking).** Give `learn` a supersede path and expose it: either a
   `learn … supersedes <id>` clause plus ids in recall results, or return per-entry records
   (`id`, `content`, `category`, `created_at`) from `recall` instead of one joined string. The
   store already has the fields; the gap is the `ConfidentValue::Text` return type
   (`src/runtime/knowledge_store.rs:332`, `:382`).
2. **Bounded recall (small).** Extend `recall_expr` (`grammar/forge.pest:807`) with an optional
   `limit <number>` and thread it into `KnowledgeStore::recall` (which already takes a token budget,
   `src/runtime/knowledge_store.rs:289`) instead of the hardcoded `2000`
   (`src/runtime/executor.rs:3414-3416`).
3. **Scope as a boundary (design).** Keep `project_id`, but resolve it from something the program
   cannot forge (manifest/config-provided scope) and refuse a store whose scope does not match, or
   state in the reference that `knowledge` scoping is a filter, not a permission.
4. **Unsubscribe (blocking for any subscribing system under `forge run`).** Drop the subscriber's
   `Sender` from `EventBus` when the agent retires — e.g. an `unsubscribe(agent_id)` called from
   `AgentProcess::run`'s shutdown path — so the forwarders can finish and the run can exit.
