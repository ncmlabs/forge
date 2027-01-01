# FORGE

[![CI](https://github.com/ncmlabs/forge/actions/workflows/ci.yml/badge.svg)](https://github.com/ncmlabs/forge/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/ncmlabs/forge)](https://github.com/ncmlabs/forge/releases/latest)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-APACHE)

**A programming language for systems built on LLMs and agents.**

In most languages an LLM call is a function that returns a string, and the string looks as
trustworthy as `1 + 1`. In FORGE it is an *oracle query*: its answer is uncertain, it costs money,
and the compiler knows both. A program that treats a model's guess as a fact does not pass
`forge check`.

```forge
task triage
  needs message: Text
  gives Text
  do
    label = classify message into ["billing", "bug", "other"]
    when label.sure -> give label
    when label.unsure -> give "needs review: {label}"
    else -> escalate to human
```

## What FORGE brings to the table

You can build agent systems in any language. What FORGE adds is that these rules are checked or
enforced for you, instead of being conventions each team has to remember:

| Problem | In a general-purpose language | In FORGE |
|---|---|---|
| A model's guess is used as a fact | Nothing notices | Error `E020` until `when` or `match` handles the uncertain case |
| AI creeps into logic that must be exact | Code review, if someone sees it | `pure` functions cannot call a model, a command or a tool: `E030` |
| A model declares a failed command a success | Runs without complaint | Error `E150` until the program checks the result itself |
| Independent calls run one after another | You write the async code | Flow stages without dependencies run in parallel |
| A loop burns the budget | You find out on the bill | `forge cost` estimates before the run; a run budget stops it |
| An agent hangs or crashes | Hand-written retry code | A `warden` declares what happens, and when to give up |
| Tests need a model | Hand-written mocks | `forge run --record`, then `forge test` replays at no cost |
| An agent writes the code | It parses human error text | Stable error codes, `--json` on commands, `forge schema` |

This is what the compiler says when an answer is used unchecked:

```text
[E020] Error: unhandled uncertain: `result` may be uncertain and must be dispatched with when/match
   ╭─[ a.forge:6:10 ]
   │
 6 │     give result
   │          ───┬──
   │             ╰──── this value came from an oracle call
   │
   │ Help: use `when result.sure -> ...` or `match result` to handle uncertainty first
───╯
```

### When FORGE is not the right choice

- **Heavy computation.** FORGE programs are interpreted, also inside a `forge build` binary. It
  coordinates work; use Rust, C or NumPy for number crunching.
- **A large library ecosystem.** FORGE has a small set of built-ins. It reaches everything else
  through commands, skills and HTTP.
- **A single prompt in an existing application.** An SDK call is simpler.
- **Proof that an answer is right.** A model answer's confidence is measured from token
  probabilities, or unknown when the provider returns none; `when` branches on it and `else` runs
  when it is unknown. Confidence says how sure the model was of its wording, not whether the
  answer is true, so a fluent wrong answer can be `sure`. Check important answers with a `pure`
  function, a command or a person.

FORGE is young (v0.x), and the language still changes between releases.

## Install

This README describes the `development` branch, which is ahead of the last release, v0.2.0.
`forge init`, `forge test`, `forge explain`, `forge schema` and `--json` are not in v0.2.0. To get
them, build from source with [Rust](https://rustup.rs/) 1.90 or later:

```bash
cargo install --git https://github.com/ncmlabs/forge.git
forge --help
```

Binaries of the released version for macOS, Linux and Windows are on the
[releases page](https://github.com/ncmlabs/forge/releases/latest).

## Quick start

No API key is needed: a new project starts on a mock provider.

```bash
forge init my-project                              # or --template agent | webhook-bot
cd my-project
forge check main.forge                             # find mistakes; nothing runs
forge run --dry-run main.forge                     # LLM calls, estimated cost and effects; nothing runs
forge run main.forge                               # run it
forge test main.forge --expect expected.txt        # replay the recording, compare the output
```

To use a real model, change the provider in `forge.config.toml` ([Providers](#providers-and-budget)).

## The language in five programs

A test checks every FORGE program in this README, so they compile with the current version.

**Deterministic and stochastic code are separate.** `pure` always gives the same result; only
`task`, `flow` and agents may ask a model.

```forge
pure shipping
  needs total: Number
  gives Number
  do
    if total > 50
      give 0
    give 5

task describe
  needs product: Text
  gives Text
  do
    text = reason "Describe {product} in one sentence"
    when text.sure -> give text
    else -> give product
```

**Parallelism follows from the dependencies.** `pros` and `cons` run at the same time; `verdict`
waits for both.

```forge
flow brief
  needs topic: Text
  gives Text
  stage pros
    text = reason "Arguments for {topic}"
  stage cons
    text = reason "Arguments against {topic}"
  stage verdict
    needs pros.text, cons.text
    answer = reason "Weigh these up: {pros.text} {cons.text}"
    when answer.sure -> give answer
    else -> give "not sure enough, please ask a person"

fn main
  say brief("remote work")
```

**A command's result decides, not a model's opinion of it.**

```forge
task accept
  gives Text
  do
    tests = command ["cargo", "test"] timeout 10m
    if tests.success
      give "accepted"
    else
      give "rejected: {tests.stderr}"
```

**Agents have memory and a lifecycle, and talk through events.** A `system` starts them; a `warden`
supervises them.

```forge
event Question
  text: Text

agent asker
  on start
    emit Question(text: "What is a flow?")

agent helper
  memory
    answered: Number
  subscribe Question
  on Question(text: Text)
    memory.answered = memory.answered + 1
    reply = reason "Answer briefly: {text}"
    when reply.sure -> say reply
    else -> say "I am not sure"

warden support
  manages [asker, helper]
  on crash: restart, self
  on stuck: nudge, self
    after 3: restart
  on hallucination: restart, self
  on contradiction: escalate, self
  on timeout: restart, self
  on budget: escalate, self
  max_retries 5 per 10m then escalate

system desk
  use
    visitor: asker
    guide: helper
```

**Endpoints make it a server.** `forge serve` runs it; `forge build` packs it into one executable.

```forge
#! boundary: server

task answer
  needs question: Text
  gives Text
  do
    reply = reason "Answer briefly: {question}"
    when reply.sure -> give reply
    else -> give "I am not sure"

endpoint ask(question: Text) -> Text
  give answer(question)
```

There is more in the [language reference](docs/forge-reference.md): knowledge stores (`learn`,
`recall`), agents started at run time (`spawn`, `find`, `retire`), pools, schedules, webhooks,
sessions with coding agents such as Claude Code and Codex, skills and contracts.

## Commands

| Command | What it does |
|---|---|
| `forge init` | Create a project from a template |
| `forge check` | Find errors without running anything |
| `forge explain E020` | Explain an error code, with a wrong and a right example |
| `forge cost`, `forge run --dry-run` | Estimate LLM calls and cost; the dry run also lists effects |
| `forge run` | Run a program; `--record` keeps the model's answers |
| `forge test` | Replay a recording, without a provider |
| `forge trace` | Run and write every event as JSON to stderr |
| `forge serve` | Serve the program's endpoints over HTTP |
| `forge agent`, `forge send` | Talk to one agent, or send it one event |
| `forge build` | Make a standalone executable (needs Rust) |
| `forge export`, `import`, `inspect` | Move an agent's knowledge between projects |
| `forge schema` | JSON Schema of a command's `--json` output |

`forge --help` lists the rest.

A run ends with a summary such as `3 LLM calls · 32 tok · $0.000 · confidence p50 0.85 / min 0.85`,
and a trace records each call with its model, tokens, cost and confidence.

## Providers and budget

Programs do not name a provider. `forge.config.toml` does:

```toml
[llm]
default = "primary"

[llm.budget]
max_cost_usd = 0.50

[providers.primary]
type     = "anthropic"
model    = "claude-haiku-4-5-20251001"
api_key  = "${ANTHROPIC_API_KEY}"
fallback = "local"

[providers.local]
type     = "openai-compat"    # any OpenAI-compatible endpoint, also a local one
model    = "llama3.2"
base_url = "http://localhost:11434/v1"
api_key  = "not-required"
```

The budget is checked after each call: the call that crosses it is still paid, then the run stops.

## Let an agent write it

FORGE is meant to be written by agents as well as people. A coding agent can install the skill from
this repository:

```bash
npx skills add ncmlabs/forge
```

It holds the authoring loop and the one-page [FORGE card](docs/forge-card.md). How well models write
FORGE is measured by the benchmark in [`bench/`](bench/); the results are in the
[roadmap](roadmap.md).

## Principles

Every feature follows from one of nine principles, explained in
[`forge-principles.md`](forge-principles.md):

| | Principle | In short |
|---|---|---|
| I | Honesty | Uncertainty is never hidden |
| II | Determinism boundary | Exact and uncertain computation never mix unnoticed |
| III | Token economy | Tokens are a cost the language accounts for |
| IV | Composition | Primitives combine with each other |
| V | Supervision | Failure policy is declared, not scattered through the code |
| VI | Self-reference | A language for agents must be writable by agents |
| VII | Human ceiling | Good agents know when to ask a person |
| VIII | Accountability | Every decision can be traced to its cause |
| IX | Boundary | Code that must be correct is kept apart from code that may be wrong |

## Status

v0.2.0 was released on 2026-08-31. v0.3, *Agent-Native FORGE*, is in progress on `development`: a
one-page card, machine-readable commands, and a published benchmark. See the
[roadmap](roadmap.md) and the [changelog](CHANGELOG.md).

| Where | What |
|---|---|
| [`docs/forge-reference.md`](docs/forge-reference.md) | The complete language reference |
| [`docs/forge-card.md`](docs/forge-card.md) | The language on one page |
| [`examples/`](examples/) | Small programs, checked in CI |
| [`ncmlabs/forge-examples`](https://github.com/ncmlabs/forge-examples) | Larger showcases, checked and run with every `development` build |
| [`conformance/`](conformance/) | Test cases that define the language's behavior |

## Contributing

Work starts from an [issue](https://github.com/ncmlabs/forge/issues); see
[`CONTRIBUTING.md`](CONTRIBUTING.md). Before a pull request:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.
