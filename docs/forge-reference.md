# FORGE Language Reference

This document is a complete reference for the FORGE programming language, designed for teaching LLM agents how to write correct FORGE code.

FORGE is a language for oracle-augmented computation where LLM calls are first-class primitives, uncertainty is tracked structurally, and parallelism is automatic.

## 1. Syntax Basics

# FORGE Language Reference: Syntax Basics

## 1. Indentation

FORGE uses fixed 2-space indentation levels to define code blocks. There are no braces or explicit block delimiters—indentation alone determines scope.

- **i1 (Level 1)**: 2 spaces
- **i2 (Level 2)**: 4 spaces
- **i3 (Level 3)**: 6 spaces
- **i4 (Level 4)**: 8 spaces (maximum nesting depth)

```forge
task process_order
  do
    say "Starting order processing"
    when order_valid
      say "Order is valid"
      for item in order_items
        say "Processing item"
```

## 2. Comments

Line comments are denoted with the `#` symbol. Everything after `#` on that line is ignored.
A comment on its own line behaves like a blank line: it may appear between any two lines and does not end a body.

```forge
# This is a comment
task calculate_total
  do
    # Calculate the sum of all items
    say "Computing total"
```

## 3. Keywords

FORGE has reserved keywords that define control flow, task definitions, and logic. These cannot be used as identifiers.

Reserved keywords: `task`, `pure`, `flow`, `stage`, `fn`, `needs`, `gives`, `do`, `is`, `give`, `say`, `use`, `when`, `else`, `if`, `match`, `for`, `in`, `try`, `or`, `with`, `above`, `reason`, `classify`, `into`, `not`, `and`, `true`, `false`, `agent`, `pool`, `warden`, `contract`, `system`, `event`, `states`, `type`, `endpoint`, `timer`, `emit`, `transition`, `escalate`, `downgrade`, `forward`, `subscribe`, `start`, `cancel`, `reset`, `requires`, `to`, `recall`, `learn`, `spawn`, `find`, `retire`, `exec`, `exportable`, `import`, `from`, `as`, `command`, `background`, `session`, `schedule`

Additional contextual keywords (reserved in specific contexts): `search`, `memory`, `lifecycle`, `manages`, `can`, `workers`, `strategy`, `on`, `fail`, `where`, `stuck`, `crash`, `hallucination`, `budget`, `timeout`, `nudge`, `restart`, `replace`, `self`, `downstream`, `all`, `after`, `max_retries`, `per`, `then`

```forge
task validate_user
  needs user_id
  gives Bool
  do
    when user_exists
      give true
    else
      give false
```

## 4. Identifiers

Identifiers must start with a lowercase letter and can contain alphanumeric characters and underscores. Type names must start with an uppercase letter.

```forge
fn calculate_user_score user_id account_age
  do
    say "User score calculation"

# Valid identifiers: user_id, account_age, score_123, _internal
# Invalid: User_Id (starts uppercase), 123user (starts with number)
```

## 5. Template Strings

String literals use double quotes. Interpolation is performed using curly braces around variable names within the string.

```forge
task greet_user
  needs user_name
  do
    say "Welcome, {user_name}!"
    say "The answer is {answer_value}"
```

Removed in v0.3 (#485): the `{!expr}` raw-interpolation form went away with the `Html` type and its auto-escaping. `{!x}` is still parsed but rejected by the checker (E163); use `{expr}`, which inserts the value verbatim.

### Escape Sequences

The parser recognizes seven escapes inside template strings: `\n`, `\r`, `\t`, `\"`, `\\`, `\{`, `\}`. The brace escapes (`\{`, `\}`) carry literal `{` / `}` past the parser without triggering interpolation — useful when a workflow needs to pass placeholder-bearing text (e.g. `"\{issue_id\}"`) to a runtime helper such as `text.replace`. Interpolation `{var}` is parse-time only, so a string loaded later from TOML/JSON/etc. that contains `{var}` is inert text and must be substituted explicitly.

## 6. Literals

FORGE supports numeric, boolean, and array literals.

```forge
task demonstrate_literals
  do
    # Numbers
    say 42
    say 3.14
    
    # Booleans
    say true
    say false
    
    # Arrays
    say [1, 2, 3]
    say ["apple", "banana", "cherry"]
```

## 7. Type Names

Type names are capitalized and represent data types used in function signatures and declarations.

Common types: `Text`, `Number`, `Bool`, `Results`, `Report`, `Intent`, `Summary`, `Classification`

```forge
fn process_data input_value
  needs value Text
  gives Number
  do
    say "Processing: {value}"
```

## 8. Array Types

Arrays can be fixed-size (with a number in brackets) or dynamic (with empty brackets).

```forge
fn process_scores
  needs fixed_scores Text[9]
  needs dynamic_scores Number[]
  do
    say "Fixed array has 9 elements"
    say "Dynamic array is variable length"
```

## 9. No Semicolons, Braces, or Condition Parentheses

FORGE eliminates semicolons, braces, and parentheses around conditions. Statements are separated by newlines.

```forge
task check_status
  do
    when status_active
      say "Active"
    else
      say "Inactive"
    
    if value > 10
      say "Greater than 10"
```

## 10. Statement Separation

Statements at the same indentation level are separated by newlines. Each line represents one logical statement.

```forge
task multi_step
  do
    say "Step one"
    say "Step two"
    say "Step three"
```

## 11. Blank Lines and Comment Lines

Blank lines and comment lines may appear between any two lines of a program and mean nothing. A body still ends where the indentation ends, and the indentation of a comment line does not matter.

```forge
fn main
  say "First statement"

  # A comment line between statements.
  say "Second statement"
```

---

## 2. Tasks and Pure Functions

# Task and Pure Declarations

## Overview

FORGE supports two types of function declarations: **tasks** and **pure functions**. Tasks can invoke LLMs through oracle queries, while pure functions are deterministic and forbid all LLM operations.

## Task Declaration

A task is a function that can call LLMs. Tasks are the primary mechanism for incorporating oracle reasoning into your FORGE programs.

### Syntax

```
task <name>
  needs <param>: <Type>, <param>: <Type>
  gives <Type>
  do
    <statements at 4-space indent>
```

### Components

| Component | Description |
|-----------|-------------|
| `task <name>` | Declares a task with the given identifier |
| `needs` | Parameter list with type annotations (comma-separated) |
| `gives` | Return type declaration |
| `do` | Body block containing statements at 4-space indent |

### Allowed Operations

Tasks may use:
- `reason` — invoke LLM reasoning with a prompt
- `classify` — invoke LLM classification
- `search` — invoke information retrieval
- `task_name(args)` — invoke other tasks or pure functions
- `give` — return a value
- `say` — print to stdout
- Control flow: `if/else`, `when/else`, `match`, `for`

### Examples

**Basic task with single parameter:**

```
task greet
  needs name: Text
  gives Text
  do
    give the template string "Hello, {name}!"
```

**Task with multiple parameters:**

```
task compare_documents
  needs doc1: Text, doc2: Text
  gives Text
  do
    result = reason "Compare these two documents and identify key differences: {doc1} and {doc2}"
    give result
```

**Task calling another task:**

```forge
task process_user_input
  needs user_text: Text
  gives Text
  do
    cleaned = normalize_text(user_text)
    analyzed = reason "Analyze this text for sentiment: {cleaned}"
    give analyzed
```

**Task with conditional logic:**

```
task categorize_feedback
  needs feedback: Text
  gives Text
  do
    if feedback == ""
      give "empty"
    else
      category = classify feedback into ["positive", "negative", "neutral"]
      give category
```

---

## Pure Function Declaration

A pure function is deterministic and cannot invoke LLMs. The compiler enforces this restriction, rejecting any LLM operations within pure function bodies.

### Syntax

```
pure <name>
  needs <param>: <Type>
  gives <Type>
  do
    <statements at 4-space indent>
```

### Components

| Component | Description |
|-----------|-------------|
| `pure <name>` | Declares a pure function with the given identifier |
| `needs` | Parameter list with type annotations |
| `gives` | Return type declaration |
| `do` | Body block containing statements at 4-space indent |

### Allowed Operations

Pure functions may use:
- Local bindings and pure expressions
- Arithmetic and logical operations
- String manipulation
- Value methods (`.trim()`, `.length`, `.contains(...)`, ...), which compute from their receiver and arguments
- Pure built-in capabilities only: `text.to_number`, `text.replace`, `toml.parse` and `json.parse`. `text.to_number` can raise a runtime error on unreadable text; a `pure` function cannot catch it (`try ... or` is refused with `E031`), so the error leaves the function and the calling `task` handles it with `try f(s) or ...`.
- `give` — return a value
- `say` — print to stdout
- Control flow: `if/else`, `when`, `match`, `for`

### Forbidden Operations

The following cause **compiler errors** in pure function bodies:
- `reason`
- `classify`
- `search`
- `escalate`
- `try ... or` (error recovery implies non-determinism)
- Side-effecting statements: `emit`, `forward`, memory updates (`memory.field = ...`), `transition to`, timers (`start`, `cancel`, `reset`) and `retire` (`E034`)
- `learn` and `spawn` (`E030`)
- Calls to tasks, flows and pools — including `p.send(...)` (`E033`)
- Every registered built-in capability that is not in the pure list above (`E034`); the diagnostic names the capability

### Confidence

Pure functions are deterministic: same input, same output, no model call. Their result confidence is at most the lowest confidence of their arguments: sure arguments (`1.0`) give confidence **1.0** (deterministic), while an argument of `0.7` caps the result at `0.7`, whether or not the body uses that argument. A lower confidence from the body is kept (a failed `json.parse` is `0.0`). The pure built-ins (`text.to_number`, `text.replace`, `toml.parse`, `json.parse`) follow the same rule. No confidence annotation is required. At check time a value computed from an unsure one (method, template, built-in or call) still needs no `when` before `give`; the runtime carries the lower confidence. A pure built-in may still fail at run time: `text.to_number` on unreadable text raises a runtime error, which propagates out of the `pure` function (see Section 23).

### Examples

**Simple pure function:**

```
pure next_player
  needs current: Text
  gives Text
  do
    if current == "X"
      give "O"
    else
      give "X"
```

**Pure function with string operations:**

```
pure format_name
  needs first: Text, last: Text
  gives Text
  do
    give the template string "{last}, {first}"
```

**Pure function with arithmetic:**

```
pure calculate_discount
  needs price: Number, discount_percent: Number
  gives Number
  do
    discount_amount = price * (discount_percent / 100)
    give price - discount_amount
```

**Pure function with control flow:**

```
pure validate_email
  needs email: Text
  gives Boolean
  do
    if email contains "@" and email contains "."
      give true
    else
      say "Invalid email format"
      give false
```

---

## Return Statements

Both tasks and pure functions use `give` to return values:

```
give <expression>
```

The `give` statement:
- Can appear anywhere in the function body
- Works inside `if/else`, `match`, and `for` blocks
- Immediately returns the specified value
- Type must match the declared type. This is checked at check time
  (`E171`) where the value's type is certain — literals, templates,
  comparisons and boolean operators, arithmetic, array literals, record
  constructors, `needs` parameters, calls with a declared type, and names
  certain on every path. Anything else is not reported; there is no
  run-time check — the runtime hands a `give` value to the caller unchecked.

### Example with Multiple Returns

```
task classify_number
  needs value: Number
  gives Text
  do
    if value < 0
      give "negative"
    else if value == 0
      give "zero"
    else
      give "positive"
```

---

## Compiler Enforcement

The FORGE compiler enforces strict separation between tasks and pure functions:

| Operation | Task | Pure | Error |
|-----------|------|------|-------|
| `reason` | ✓ | ✗ | Compiler error in pure function |
| `classify` | ✓ | ✗ | Compiler error in pure function |
| `search` | ✓ | ✗ | Compiler error in pure function |
| `escalate` | ✓ | ✗ | Compiler error in pure function |
| `try ... or` | ✓ | ✗ | Compiler error in pure function |
| `learn`, `spawn` | ✓ | ✗ | Compiler error in pure function (`E030`) |
| `emit`, `forward`, memory updates, `transition`, timers, `retire` | ✓ | ✗ | Compiler error in pure function (`E034`) |
| Call pure functions | ✓ | ✓ | Allowed |
| Call tasks, flows, pools (`p(x)`, `p.send(...)`) | ✓ | ✗ | Compiler error in pure function (`E033`, names the kind) |
| Built-in capabilities | ✓ | ✓ only pure list | Other registered capabilities are `E034`, naming the capability |
| Arithmetic | ✓ | ✓ | Allowed |
| `give` | ✓ | ✓ | Allowed |

---

## Best Practices

1. **Use pure functions for deterministic logic** — Keep data transformations, formatting, and validation in pure functions
2. **Use tasks for LLM operations** — Reserve tasks for reasoning, classification, and search
3. **Compose tasks and pure functions** — Tasks can call pure functions; pure functions cannot call tasks
4. **Document confidence** — Pure functions and their built-ins keep no more confidence than their arguments, and a lower body result is kept; document task confidence expectations in comments

---

## Entry Point: `fn main`

Every FORGE program needs a `fn main` declaration as its entry point. Unlike tasks and pure functions, `fn main` does not use a `do` block — its body is indented at i1 (2 spaces) directly.

### Syntax

```
fn main
  <statements at 2-space indent>
```

### Example

```forge
fn main
  topic = "AI should be open source"
  arguments = (argue_for(topic) | argue_against(topic))
  say "FOR: {arguments[0]}"
  say "AGAINST: {arguments[1]}"
  verdict = judge(arguments[0], arguments[1])
  say verdict
```

Block statements are indented like everywhere else: the body of `if`, `for`
and `match` stands two spaces deeper than its first line, and `else` and the
next `when` stand at the same level as the first line:

```forge
fn main
  for n in [1, 2, 3]
    if n == 2
      say "two"
    else
      say "other"
```

Consecutive `when` lines at the same level are one block, and the first match
runs, as in a task. The indentation that `fn main` needed before (bodies at 6
spaces, `else` and the next `when` at 4) still works; one block uses one form.

Note: `fn main` has no `needs`, `gives`, or `do` clauses.

---

## 3. Flows and Parallel Stages

# Flow Declarations and Parallel Stages

## Overview

A **flow** is a multi-stage pipeline that processes data through sequential or parallel stages. The FORGE compiler automatically analyzes stage dependencies and determines which stages can execute concurrently, organizing them into execution waves via topological sort.

## Flow Syntax

```
flow <name>
  needs <param>: <Type>
  gives <Type>

  stage <name>
    <statements at 4-space indent>

  stage <name>
    needs <prev_stage>.<field>, <other_stage>.<field>
    <statements at 4-space indent>
```

### Components

| Element | Purpose |
|---------|---------|
| `flow <name>` | Declares a new flow pipeline |
| `needs <param>: <Type>` | Declares input parameters required by the flow |
| `gives <Type>` | Declares the return type of the flow |
| `stage <name>` | Declares a processing stage within the flow |
| `needs <dependency>` | Declares which stages or parameters this stage depends on |

## Execution Waves and Parallelization

The compiler builds a directed acyclic graph (DAG) of stage dependencies and computes execution waves through topological sort.

### Wave Assignment Rules

- **Wave 1**: Stages without `needs` clauses, or that only depend on flow parameters
- **Wave N**: Stages whose dependencies are satisfied after Wave N-1 completes
- All stages in the same wave execute concurrently as independent tokio tasks

Every multi-stage wave carries a publish gate that closes when the wave ends by
success, error, early return or cancellation: once a flow call has returned, a
stage of it that is still running (held in a synchronous call) starts no
further statement and publishes nothing, and a publish that has already begun
is delivered once (#741). A held statement ends at the held expression: when
that expression returns after the wave has ended, the refusal replaces its
result, so the statement does not apply it — a `say` is not printed, a `retire`
is not carried out, `learn`, `data.store` and persistent-memory writes do not
happen, a `spawn`, `session` or pool call creates, stores, registers or starts
nothing, remaining `emit` arguments start no model calls, and a `try ... or`
fallback is not evaluated after that refusal (#777). A child that a stage runs
inline is part of the stage and stops with it. A correlated `emit` that passed
its first gate check can still wake its target if the wave ends before the
publish, because the wake runs before the publish (#777).

### Dependency Declaration

Access stage outputs using dot notation:

```
needs <stage_name>.<field>
```

To depend on all variables from a stage:

```
needs <stage_name>.*
```

## Stage Variables and Scope

Variables defined in a stage are automatically exposed to dependent stages as records:

```
<stage_name>.<variable_name>
```

A stage can depend on multiple other stages and access any of their exposed variables.

A stage bound as a whole is a record whose confidence is the lowest confidence
of the fields handed to the stage; when `needs` selects only some fields, only
those count. Reading one field (`<stage_name>.<variable_name>`) keeps that
field's own confidence, so a sure field read from a stage with an unsure
sibling stays sure.

## Return Value

The flow returns the value from the last `give` statement encountered during execution. Only one `give` statement should exist per flow (typically in the final stage).

## Example: Code Review Pipeline

```
flow review_code
  needs code: Text
  gives Text

  stage detect
    lang = detect_language(code)

  stage quality
    needs detect.lang
    report = analyze_quality(code, detect.lang)

  stage security
    needs detect.lang
    report = analyze_security(code, detect.lang)

  stage verdict
    needs detect.lang, quality.report, security.report
    give format_verdict(detect.lang, quality.report, security.report)
```

### Execution Plan

| Wave | Stages | Notes |
|------|--------|-------|
| Wave 1 | `detect` | No dependencies; runs first |
| Wave 2 | `quality`, `security` | Both depend only on `detect`; run concurrently |
| Wave 3 | `verdict` | Depends on all previous stages; runs last |

## Best Practices

- **Declare all dependencies explicitly**: The compiler cannot infer unstated dependencies
- **Minimize cross-stage coupling**: Depend only on required fields to maximize parallelization
- **Order stages logically**: Place independent work early to enable Wave 1 execution
- **Use `.*` sparingly**: Explicit field dependencies are more maintainable and enable better optimization
- **Single return point**: Place the `give` statement in the final stage for clarity

---

## 4. Control Flow

# CONTROL FLOW

FORGE provides four control flow constructs, each designed for specific branching and iteration scenarios. All constructs support the `give` statement, which propagates results up to the enclosing function boundary.

## WHEN/ELSE — Confidence-Based Dispatch

Use `WHEN/ELSE` to branch based on the confidence level of LLM-generated values. This construct is essential for handling uncertainty in language model outputs. A confidence can also be **unknown**: no number was measured, so `sure`, `unsure` and `unreliable` all fail to match and `else` runs. Where the number comes from is in [Confidence from a provider](#confidence-from-a-provider).

### Syntax

```forge
when <var>.sure -> <statement>
when <var>.unsure -> <statement>
when <var>.unreliable -> <statement>
else -> <statement>
```

### Confidence Thresholds

- **sure**: confidence ≥ 0.8
- **unsure**: 0.5 ≤ confidence < 0.8
- **unreliable**: confidence < 0.5
- **conflicted**: a pool's agreement is below 0.6
- **unknown**: no number. `sure`, `unsure`, `unreliable` and `conflicted` do not match; `else` runs.

### Behavior

- Clauses are **mutually exclusive**; the first matching clause executes
- The `else` clause is optional and executes if no `when` clause matches
- Each branch contains a single statement (use indentation for compound statements)
- Derived values keep the lowest confidence of the values they used, including
  templates, combined values, indexing, indexed memory updates,
  `winning_lines`, `join`, flow stage records, the whole `event` record, the
  whole `memory` record, and
  the "tests passed" claim built from `tests_run` and `tests_passed`. Inputs
  that are all sure produce a sure value as before.
  Unknown stays unknown when values are combined, except that `0.0` stays
  `0.0`. A pure function cannot turn unknown into a number.
  A chain covering `sure`, `unsure` and `unreliable` on one value that can
  have unknown confidence with no `else` warns as `W020`: it matches nothing
  when the confidence is unknown. The check follows a value and its aliases,
  not values computed from it (`json.parse(answer)`, a `pure` call).

### Custom Thresholds

Override default thresholds using the `above:` parameter:

```forge
when result.sure(above: 0.9) -> give result
```

### Example

```forge
sentiment = classify text into ["positive", "negative", "neutral"]

when sentiment.sure -> give sentiment
when sentiment.unsure -> give "needs review"
when sentiment.unreliable -> give "unknown"
else -> escalate to human
```

Each `when`/`else` clause takes a single inline statement after the `->` arrow. Multiple `when` clauses appear at the same indentation level, one per line.

---

## IF/ELSE IF/ELSE — Boolean Branching

Use `IF/ELSE IF/ELSE` for traditional conditional branching based on boolean expressions.

### Syntax

```forge
if <condition>
  <statements at next indent>
else if <condition>
  <statements>
else
  <statements>
```

### Operators

Boolean conditions support: `==`, `!=`, `<`, `>`, `<=`, `>=`, `and`, `or`, `not`

### Example

```forge
if user.age >= 18 and user.verified == true
  grant_access(user)
else if user.age >= 13
  grant_limited_access(user)
else
  deny_access(user)
```

---

## MATCH — Structural Pattern Matching

Use `MATCH` to branch based on the structure or type of a value. This is particularly useful for discriminated unions and constructor-based types.

### Syntax

```forge
match <expr>
  <Pattern> -> <statement>
  <Pattern> -> <statement>
  _ -> <statement>
```

### Patterns

- **Wildcard** (`_`): Matches any value; typically used as a catch-all
- **Constructor names** (`Active`, `Inactive`): Match specific type constructors
- **Binding variables** (`x`, `result`): Bind matched values to variables for use in the statement

### Restrictions

- String literals **cannot** be used as patterns; use `IF/ELSE` for string comparison instead

### Example

```forge
match account.status
  Active -> process_payment(account)
  Inactive -> send_reactivation_email(account)
  Suspended -> notify_admin(account)
  _ -> log_unknown_status(account)
```

### Pattern with Binding

```forge
match parsed_response
  Success(data) -> give data
  Error(msg) -> log_error(msg)
  _ -> give null
```

---

## FOR — Iteration Over Collections

Use `FOR` to iterate over arrays or lists.

### Syntax

```forge
for <binding> in <expr>
  <statements at next indent>
```

### Behavior

- Iterates over `Array` or `List` values
- The binding variable is scoped to the loop body
- Supports the `give` statement to return early from the enclosing function

### Example

```forge
results = []
for item in items
  processed = transform(item)
  when processed.sure ->
    results.append(processed)

give results
```

### Early Exit with `give`

```forge
for user in users
  if user.is_admin == true
    give user
```

---

## `give` in Control Flow

The `give` statement propagates results up to the enclosing function boundary and works inside all control flow blocks:

```forge
for item in batch
  if item.error != null
    give error(item.error)
  process(item)
```

---

## 5. Expressions and Operators

# EXPRESSIONS AND OPERATORS

This section describes all expression types in FORGE, ordered by precedence from lowest to highest.

## 1. COMPOSE (Pipe)

**Syntax:** `expr >> expr >> expr`

Chains expressions left-to-right, passing the result of each expression as input to the next. The previous result is bound to the `_pipe` variable, which the receiving call passes explicitly as an ordinary argument (there is no implicit argument injection).

**Use case:** Create data transformation pipelines and multi-step workflows.

**Examples:**
```
argue_for(topic) >> score_argument(_pipe)

fetch_data(source) >> filter(_pipe, status: "active") >> count(_pipe)

user_input >> reason "Summarize this in one sentence: {_pipe}" >> classify _pipe into ["positive", "negative", "neutral"]
```

## 2. BOOLEAN

**Syntax:** `expr and expr` | `expr or expr`

Logical AND and OR operations. Short-circuit evaluation applies.

**Examples:**
```
is_valid(input) and has_permission(user)

user.age >= 18 or user.has_parental_consent
```

## 3. COMPARISON

**Syntax:** `==` | `!=` | `<` | `>` | `<=` | `>=`

Compare Numbers and Text values. Text equality is an exact match.

**Examples:**
```
score > 0.8

response == "approved"

user.age >= 21

timestamp != null
```

## 4. ARITHMETIC

**Syntax:** `+` | `-` | `*` | `/`

Numeric operations. The `+` operator also concatenates Text values.

**Examples:**
```
total_score = argument_score + evidence_score

confidence * 100

user.first_name + " " + user.last_name

remaining_tokens = budget - used
```

## 5. UNARY

**Syntax:** `not expr` | `-expr`

Logical negation and numeric negation.

**Examples:**
```
not is_spam(message)

-temperature
```

## 6. FAN-OUT (Parallel)

**Syntax:** `(expr1 | expr2 | expr3)`

Evaluates all expressions in parallel and returns an Array containing all results in order.
Postfix operators may follow a parenthesized fan-out (`("a" | "b")[0]`).
A fan-out inside another stays nested (`((1 | 2) | 3)` is `[[1, 2], 3]`).

**Use case:** Run multiple independent operations simultaneously and collect results.

**Examples:**
```
(argue_for(topic) | argue_against(topic))

(search "climate change impacts" | search "climate change solutions" | search "climate change policy")

(validate_email(user.email) | validate_phone(user.phone) | validate_address(user.address))
```

## 7. TRY-OR (Error Recovery)

**Syntax:** `try <expr> or <fallback>`

Attempts to evaluate the primary expression. If any error occurs, evaluates the fallback expression instead.

**Use case:** Graceful error handling and fallback logic.

**Examples:**
```
try fetch_from_api(url) or "API unavailable"

try parse_json(raw_data) or {}

try external_service(request) or use_cached_result(request_id)
```

Uncatchable errors never run the fallback: run budget exhaustion, inbox
overflow, `proc.exit`, `retire`, and refusals caused by a stopped run or a
closed flow-stage gate propagate unchanged.

### Task failure: `if fails`

A task's `if fails` block runs when its `do` body or `is` expression ends with
an error that `try ... or` also catches; uncatchable errors and control signals
(`give`, `retire`, `proc.exit`, budget and run stops) do not run it. It starts
with the task's parameters at their original values and sees no name bound in
the body (using one is `E168`). `give` in the block is the task result and is
checked against `gives` like the body's `give` (`E171`); a block without `give`
returns unit. An error in the block is the task's error, not caught again.
Unlike `try ... or`, which wraps one expression at a call site and returns its
fallback value, `if fails` recovers the whole task for every call, keeps its
`gives` type and confidence, and leaves the effects the body already made in
place.

```forge
task risky
  needs n: Number
  gives Number
  do
    x = 1 / n
    give x
  if fails
    give 0
```

## 8. LLM OPERATIONS

### reason

**Syntax:** `reason <template_string> [for <phase>]`

Sends a prompt to the LLM and returns a Text response. Its confidence is
measured from token probabilities, or unknown when the provider returns none
(see [Confidence from a provider](#confidence-from-a-provider)).

The optional `for <phase>` clause (issue #361) attaches a routing phase key
to the call-site. When set, the runtime consults the configured `[llm.routing]`
table and dispatches to the configured provider chain. The phase identifier
accepts any name — including reserved words like `classify` — since the
position after `for` is unambiguous.

Each `[llm.routing]` value is either a single provider name or an ordered
chain (issue #503). A chain is tried primary-first: when a provider fails the
next entry answers, so `plan = ["deepseek", "glm"]` only reaches `glm` if
`deepseek` is unavailable. Empty chains and names that no `[providers.*]`
entry defines are startup errors, never a silent fallback:

```toml
[llm.routing]
plan      = ["deepseek", "glm"]   # chain: deepseek first, glm on failure
implement = "deepseek"            # single provider, unchanged form
```

**Examples:**
```
reason "Analyze the sentiment of: {input}"

reason "Is this a valid email address? {email}"

reason "Draft an implementation plan for {issue.title}" for plan

reason "Investigate ops query: {q}" for ops_investigate
```

### classify

**Syntax:** `classify <expr> into [label1, label2, label3] [for <phase>]`

Classifies the input expression into one of the provided string labels.
Accepts the same trailing `for <phase>` clause as `reason`.
An answer that is not one of the labels, after trimming, has confidence
`0.0` with every provider; its text is kept.

**Examples:**
```
classify user_feedback into ["bug", "feature_request", "documentation"]

classify sentiment_score into ["positive", "neutral", "negative"]

classify document into ["technical", "marketing", "legal", "other"]

classify request into ["dev-cycle", "observe", "ignore"] for classify
```

### search

**Syntax:** `search <template_string>`

Performs a web search using the template string as the query. *(Currently stubbed; full implementation pending)*

**Examples:**
```
search "latest developments in {topic}"

search "{company_name} financial results {year}"
```

## 9. FUNCTION CALLS

**Syntax:** `task_name(arg1, arg2)` | `task_name(label: arg1, label: arg2)`

Invokes a task, pure function or flow and binds its arguments to the declared
`needs` parameters:

- A positional argument fills the next parameter in declaration order.
  Positional arguments must come before any labeled argument.
- A labeled argument (`name: value`) binds to the parameter named `name`.
- Every parameter must be given exactly once; an unknown label, a repeated
  parameter, a missing argument, too many arguments and a positional argument
  after a labeled one are `E175` errors.
- Arguments are evaluated left to right in source order, before binding, even
  when labels reorder them.

`forge check` reports binding faults as `E175` and an argument whose certain
type does not match the declared parameter type as `E176`; an argument of
unknown type is accepted. The runtime applies the same binding rules
(`call_argument_error`), so an unchecked program fails with the same message
instead of binding by position. There is no runtime type check at a call site.
Type constructors, pools (argument counts are `E174`), skills and built-in
calls follow their own rules.

**Examples:**
```
score_argument(argument_text)

evaluate(input: user_response, rubric: evaluation_criteria)

fetch_data(source: "database", filter: active_only)

calculate_score(evidence, confidence, weight: 0.8)

minus(b: 1, a: 10)
```

## 10. POSTFIX

Field access, array indexing, and method calls.

**Syntax:** `.field` | `[n]` | `.method()`

- **Field access:** Access properties of objects
- **Array indexing:** Access elements by zero-based index
- **Method calls:** Invoke methods on values

**Confidence:** Indexing returns the selected element or field with its own
confidence, capped by the confidence of the index or key; the list's or
record's own confidence does not lower it. A missing record key gives empty
`Text`, capped by the key's confidence.

**Examples:**
```
user.email

results[0]

text.trim()

arguments[2].score

response.data.items[0].name
```

## 11. ATOMS

Fundamental expressions: literals, variables, array literals, and parenthesized expressions.

**Syntax:** 
- Numbers: `42`, `3.14`, `-5`
- Text: `"hello"`, `'world'`
- Booleans: `true`, `false`
- Variables: `variable_name`, `_pipe`
- Arrays: `[expr1, expr2, expr3]`
- Parenthesized: `(expr)`

**Examples:**
```
42

"approval required"

true

user_input

_pipe

[score1, score2, score3]

(argument >> evaluate(_pipe))
```

---

## Precedence Summary

When combining operators, evaluation follows this precedence (lowest to highest):

1. COMPOSE (`>>`)
2. BOOLEAN (`and`, `or`)
3. COMPARISON (`==`, `!=`, `<`, `>`, `<=`, `>=`)
4. ARITHMETIC (`+`, `-`, `*`, `/`)
5. UNARY (`not`, `-`)
6. FAN-OUT (`|`)
7. TRY-OR (`try...or`)
8. LLM OPERATIONS (`reason`, `classify`, `search`)
9. FUNCTION CALLS
10. POSTFIX (`.`, `[]`, `()`)
11. ATOMS

Use parentheses to override precedence when needed.

---

## 6. Methods and Configuration

# FORGE Reference Documentation

## PART 1 - Built-In Methods

### Overview

FORGE provides a set of built-in methods for operating on values. Methods are called using dot notation and can be chained together for complex operations.

### String Methods

#### `.lower()` / `.upper()`
Convert text to lowercase or uppercase.

- **Returns:** Text
- **Works on:** Text
- **Preserves:** Confidence metadata

#### `.trim()`
Strips leading and trailing whitespace from text.

- **Returns:** Text
- **Works on:** Text
- **Preserves:** Confidence metadata

#### `.split(separator)`
Splits text into an `Array` of `Text` around every separator.

- **Returns:** Array
- **Works on:** Text

### Array and Collection Methods

#### `.len()` / `.count()`
Returns the length or element count.

- **Returns:** Number
- **Works on:** Array, List, Text (UTF-8 byte length)

#### `.contains(x)` / `.any(x)`
Checks if a value contains an element or substring.

- **Returns:** Bool
- **Works on:** any value: Array/List match an element, Text matches a substring, other values return `false`

#### `.none(x)`
Returns true if an Array/List does **NOT** contain the specified element; other values return `true`.

- **Returns:** Bool
- **Works on:** any value (element match for Array/List)

#### `.all_same()`
Returns true when every element equals the first; empty arrays and lists are `true` and non-collections are `false`.

- **Returns:** Bool
- **Works on:** any value (Array/List compare elements)

#### `.first()`
Returns the first element of an Array/List, or `Unit` when empty.

- **Returns:** element type (or `Unit`)
- **Works on:** Array, List

#### `.join(separator)`
Joins an Array/List of values into `Text` with the separator between elements.

- **Returns:** Text
- **Works on:** Array, List

### Properties

Zero-argument methods also exist as properties: `.len` and `.length` on Text and Array/List; `.count`, `.first` and `.all_same` on Array/List. Use a property without parentheses (`t.length`) and a method call with them (`t.lower()`, `t.split(",")`).

### Method Chaining

Methods can be chained together for concise, readable operations:

```
result.lower().contains(search_term)
user_input.trim().upper().len()
```

### Syntax Notes

- **Known types use that type:** a Text value accepts the Text methods and properties; an Array/List accepts its collection methods and properties; a record accepts its fields and any-value methods. A name that no built-in type, record field, event field, pool, agent, skill or memory can have is `E173`.
- **Unknown types are not guessed:** on a value whose type is not known, a name that exists on some value is accepted.
- **A namespace member wins over a local value:** `text.to_number(t)` is the built-in even when a local or parameter is named `text` (for example `needs text: Text` with `give text.to_number(text, 0)`). Only a name the namespace does not have uses the local value: `text.lower()` on a local `text` calls the value method. If neither exists it is `E173`.
- **Unknown built-ins are `E173`:** an unknown namespace member, method or property is reported by `forge check` (``unknown function `text.length` ``, ``unknown method `t.to_lower()` ``); at run time the error names the whole call too.
- Methods preserve metadata (such as confidence scores) where applicable

---

## PART 2 - Configuration and Providers

### Overview

FORGE programs are provider-agnostic—the LLM provider is specified through configuration rather than in code. This enables flexible deployment and testing without code changes.

### Configuration File (TOML Format)

Configuration is stored in TOML format. The default location is `forge.toml` in the working directory.

#### Basic Structure

```toml
[llm]
default = provider-name

[providers.name]
type = anthropic | openai | openai-compat | ollama | vllm | lmstudio | mock
model = model-name
api_key = ANTHROPIC_API_KEY
base_url = https://api.example.com  # Required for openai-compat
fallback = another-provider-name
timeout_secs = 120
```

#### Configuration Fields

| Field | Required | Type | Description |
|-------|----------|------|-------------|
| `[llm] default` | Yes | String | Name of the default provider |
| `type` | Yes | String | Provider type: `anthropic`, `openai`, `openai-compat`, `ollama`, `vllm`, `lmstudio`, or `mock` |
| `model` | Yes | String | Model identifier (e.g., `claude-3-sonnet`) |
| `api_key` | Conditional | String | API key; supports `$VARIABLE_NAME` syntax for environment variables |
| `base_url` | Conditional | String | API endpoint URL; **required for `openai-compat`** |
| `fallback` | No | String | Fallback provider if primary fails |
| `timeout_secs` | No | Number | Request timeout in seconds (default: 120) |
| `logprobs` | No | Bool | For the `openai`/`openai-compat`/`ollama`/`vllm`/`lmstudio` family: ask for token probabilities when `true` (the default when omitted); `false` leaves the field out. `anthropic` and `mock` ignore it. |
| `assumed_confidence` | No | Number | A number in 0..1 used for this provider's answers whose confidence is unknown. It never replaces a measured value. |

#### Example Configuration

```toml
[llm]
default = anthropic-prod

[providers.anthropic-prod]
type = anthropic
model = claude-3-sonnet-20240229
api_key = ${ANTHROPIC_API_KEY}
timeout_secs = 120

[providers.openai-local]
type = openai-compat
model = gpt-4
api_key = ${OPENAI_API_KEY}
base_url = http://localhost:8000/v1
fallback = anthropic-prod

[providers.test]
type = mock
model = mock-model
```

### Confidence from a provider

A `reason` or `classify` answer gets its confidence from token probabilities
when the provider returns them: the geometric mean of the probabilities of
the answer tokens, `exp(mean(logprob))`. Reasoning tokens, tool names and
tool arguments do not count. If the answer tokens cannot be told apart from
others, or the data is missing or malformed, the confidence is unknown.
A measured number says how sure the model was of its wording, not whether
the answer is true: a fluent wrong answer can be `sure`. Long texts say
little: the mean covers the whole text, so one doubtful statement can hide
in it. Long texts were not measured.

Otherwise the confidence is **unknown**, a state of its own, not a number.
`sure`, `unsure` and `unreliable` do not match and `else` runs. One line on
stderr per provider and run says why and what to do:

```
[forge] provider 'anthropic-prod' returned an unknown confidence: Anthropic returns no token probabilities; use `else`, set assumed_confidence in [providers.anthropic-prod], or use a pool
```

The `openai`, `openai-compat`, `ollama`, `vllm` and `lmstudio` providers ask
for probabilities unless `logprobs = false` is set. `anthropic` never returns
them. If an endpoint refuses the request with a 4xx status other than 401,
403 and 404, and its error text names `logprobs`, FORGE repeats the request
once without the field and leaves the field out for that provider for the
rest of the run. Any other refusal stays an error, with a hint to set
`logprobs = false`. An answer without probabilities is unknown and is not
repeated.

`assumed_confidence = <0..1>` in a `[providers.<name>]` section fills in an
unknown value for that provider. It never replaces a measured value, and
there is no default. The trace marks such a value as set by the config.

The mock provider always answers with confidence `0.85`, marked as mock.
A `classify` answer outside its labels has confidence `0.0` with every
provider (see `classify` above).

Recordings written by `forge run --record` store the confidence and its
origin, and replay returns the same. Version 1 recordings written before
this rule have no stored confidence: they keep the old estimate, marked as
`estimate`, so existing `forge test` branches do not change. Version 2
recordings always store the confidence and its origin.

#### Run Budget

`[llm.budget]` declares one shared budget for a run. `max_cost_usd` is
enforced across agents, tasks, pools, skills, embeddings and warden restarts
(including agents created by a wake); `max_total_tokens` is accepted but
**not enforced**. `alert_at_pct` controls the warning printed once per tracker
when spend reaches that percentage of the limit.

```toml
[llm.budget]
max_cost_usd = 0.50
alert_at_pct = 80
```

Limits must be finite and non-negative; anything else is a configuration error
at startup naming the field. `FORGE_BUDGET` overrides `max_cost_usd` after the
config file is loaded (and is validated the same way). With no configured
limit the tracker only accumulates usage for the summary, exactly as before.
Configured provider and embedding `cost_per_1k_*` prices must also be finite
and non-negative; a non-finite or negative charge reported with a budget
configured fails closed and latches exhaustion.

The budget applies to `forge run` (single file and manifest), `forge send`,
`forge test`, `forge trace`, `forge serve`, `forge agent` and generated
binaries. `forge test` replays stored responses at zero cost, so replay never
charges the budget. `data.embed` / `data.search` are server-only capabilities
and are only reachable under `forge serve`; their embedding calls share the
serving process's tracker. Embedding providers report their price for
admission, so a zero-price mock embedding call is not refused by a zero or
exhausted budget. Generated binaries resolve the disk config first, else the
embedded config, apply the environment overrides once to that choice, and fail
at startup on an invalid config instead of silently falling back to mock.
`data.embed` persists the vector index to `.forge-data/vectors.json` next to
the served file under `forge serve`; a built server keeps it in its storage
root as `vectors.json`. A failed write is a storage error naming the path and
rolls back the in-memory change; a damaged, unreadable or dangling index file
fails `forge serve` (and a built server) at startup, naming the path, before
storage is opened or content is seeded and before the server listens, unless
the built server's `--reset` removes it first.

Enforcement is a **post-call stop**, not an exact ceiling:

- Before a paid-capable LLM, skill or embedding call, an exhausted tracker
  refuses dispatch only when the provider(s) that call resolves to — its
  default, phase chain or capability choice plus fallback chain — can charge.
  Admission is checked before every provider attempt, so exhaustion while a
  primary call is in flight stops the chain before a fallback is dispatched.
  An unrelated priced provider in the registry does not block a free call.
  The refusal error is `budget exceeded: spent $X of $Y`.
- After a response, its `llm_response` trace is emitted first and its usage is
  recorded; if the record reaches or crosses the limit (equality fails: `>=`),
  the `budget_exceeded` trace follows, then the call fails with the same error
  before its result is bound, tool calls run or the handler continues.
- Budget admission and accounting are separate steps: admission refuses future
  paid calls once exhausted, while accounting charges every call already
  admitted when the limit is reached, including calls already in flight.
- Exhaustion latches for the rest of the run. A limit of `0` refuses paid
  calls from the start; a zero-cost call (a plain mock provider) is never
  refused and never exhausts the budget.
- The budget error is never converted into success: `try ... or`, provider
  fallback, every pool strategy (`fastest`, `first`, `all`, `majority`,
  `quorum`) and a pool `fallback` task re-raise it. Pool calls and fallback
  tasks are refused before dispatch when the tracker is already exhausted.
  The first trip emits one `budget_exceeded` trace event with `spent` and
  `limit`.
- Pool worker executors share the run's tracker. With a budget configured, a
  pool call returns after all its workers have finished or the pool's timeout
  expires, so every worker that finishes before the pool's timeout is counted
  and a budget error is seen before the result is used. A worker cancelled at
  the timeout may still be charged by the provider without being counted, and
  the pool call can still succeed with the winner's answer. Without a budget,
  remaining workers are cancelled as before.

Without a warden the run ends with the runtime-error envelope and exit code
`1`, preserving earlier output and the usage summary. With a warden the failure
is classified once as `budget` (never also `crash`), and whatever `on budget`
says — including `restart`, `downgrade` or no policy — the action taken is a
terminal `Escalate`: the supervision group is stopped and the budget error is
returned. A restart against an exhausted shared budget would loop.

Under `forge serve` the budget is for the process lifetime and is shared by the
HTTP executor and the system runtime's agents. Once exhausted, a request that
needs a paid call fails with the budget error as its normal runtime-error
response; requests that need no paid call keep working and the server stays
up. The system's agents follow the same warden/unsupervised budget rules as a
`forge run`. `forge agent` uses the same tracker for the REPL session.

A detached child spawned from an agent handler shares the run's tracker. Its
terminal error — budget exhaustion, a retry-limit error, an inbox overflow,
`proc.exit`, or a fatal state error (`Storage`, `DuplicateAgentState`) — fails
the run: remaining system work is stopped, descendants are cancelled, and the
error is returned with exit code `1`, or with the `proc.exit` code. Under
`forge serve` the system stops while the HTTP server stays up. Ordinary
detached child errors are discarded (#615); under `forge serve` they are
logged on stderr (`system '<name>': detached agent failed: ...`) and the
server continues.

**Sessions** count against the run budget too, besides their own `budget`
(#617):

- With a zero or used-up run budget no session starts or resumes. The price of
  a session is unknown in advance, so a zero limit refuses every session. A
  saved session that is refused stays unchanged and can resume in a later run.
- A reported cost is charged once, when it is reported, also if the session
  fails or was cancelled. It is part of the run summary under the agent that
  started the session, else under `outside_agent`. A resumed session charges
  only what it spends from then on, under `outside_agent`.
- When any call uses up the budget, all running sessions of that run are
  stopped and end `cancelled` with the budget error, even if the agent reports
  success: their `session` expressions fail with the budget error, which
  `try ... or` does not catch, with no result, no `on complete` and no further
  progress delivered to hooks. A session whose final cost reaches the run
  budget, or exceeds its own budget, ends `failed` (not `cancelled`) with the
  budget error and fails its `session` expression with it, unless a `cancel`
  was accepted before (see §19). A session's own timeout, own budget stop,
  failed end or cancelled end also fails its `session` expression with that
  error and no `on complete`; `try ... or` catches all of those but not the run
  budget. A stop accepted while the session still starts or resumes is carried
  to its handle, and a failed kill keeps the session live for a later `cancel`
  (see §19).
- A negative or non-finite cost counts as a used-up budget when a limit is set
  and is ignored without one.

Limits: a cost that the external agent never reports is unknown. A session can
exceed the budget, because many agents report their cost only at the end. A
resumed session that uses up the budget is stopped and further paid calls are
refused, but a program that spends nothing more can still finish successfully.

**Provider health checks** ask for the model list instead of sending a
completion, so they spend nothing. A model list proves that the provider
answers, and that it accepts the key if it asks for one. A `404` or `405` also
counts as healthy and proves only that a server answered. Neither proves that
the configured model exists or that a completion succeeds. Mock and replay
providers are healthy without a request.

Under `fn main`, `forge run` waits for every agent spawned from an agent
handler, and for the agents those spawn, before it reports: with or without a
budget, a run ends only when they have all ended, and a budget, retry-limit,
inbox-overflow, or fatal state error from any of them fails the run with exit
code `1` (#623). An agent re-created by a wake is tracked the same way by its
system: the system waits for it, and its budget, retry-limit, inbox-overflow,
or fatal state error stops the system (#624), and agents
spawned by pool workers are tracked too (#631). A terminal error — budget
exhaustion, a retry-limit error, or any error raised by the run body itself
(a storage error, a refused spawn, a failed stage), or a terminal error from
a system agent (a storage, duplicate-state, budget, inbox-overflow, or exit
error), and not an ordinary error of a detached child or a pool worker —
stops everything the run started: agents, detached children,
wake-created agents, pool workers, flow stages, timers and commands, inside one
3-second deadline. The session stop starts together with an awaited system
stop under that same deadline, and session and owner stops run concurrently,
so an awaited system that uses the whole limit cannot leave the sessions no
time. Work still inside a blocking call at that deadline is
reported on stderr as outstanding; the stop is bounded and never claims such a
task has ended, and its warning counts the outstanding tasks and still-owned
instances. Normal completion stops nothing: it waits for the run's own cleanup
tasks (worktree removal, command reaping) with one deadline once every other
part of the run is idle, and reports what is still running as a warning before
returning. An ordinary error from an unsupervised system agent is logged and
the system keeps running; an error from a supervised agent follows its
warden's policy, which returns an error only for a terminal outcome.
Skill subprocesses are owned by the run like other commands: a stop
kills their process group with SIGKILL and waits for the group to be reaped
before the stop returns. Work
arriving after the stop is refused: `spawn refused`, `flow refused`, `pool …
refused`, `exec refused`, a foreground `command refused`; a background
`command` reports `run stopped`. Webhooks answer `503`, and a schedule fire is
skipped (zero deliveries, counted as a schedule error like a refused wake).
Normal completion does not stop the run's wakes. Parallel flow stages are
aborted together when one fails. A terminal error (budget, exit, overflow,
retry limit, storage, or duplicate state) wins over any other failing stage's
error, and `retire` or a refusal because of the stop wins over an ordinary one;
within one class, the earliest declared failing stage's error is
returned. A stage declared before the failing one that sits inside a
synchronous call is waited for by the flow's own bounded drain before the run's
stop starts, so in that case the stop can take two deadlines, about 6 seconds.

**Process groups (Unix):** `command`, `exec`, skills and sessions start in
their own session and process group (`setsid`). They have no controlling
terminal, so `sudo` or `ssh` that prompt on `/dev/tty` fail at once with their
own message instead of hanging; an inherited stdin fd that is a terminal can
still be read, but terminal-generated signals go to FORGE, not to the command.
Children start with the default action for SIGINT and SIGTERM and an empty
signal mask, also when FORGE itself inherited them ignored. A stop, timeout,
cancel escalation or forced session end sends SIGKILL to the whole group. A
cancel, budget or timeout session stop asks the adapter to cancel with SIGINT
to its process group, waits `cancel_timeout_secs` (default 5) and then
escalates to a group SIGKILL; when a stop was requested, the group is killed
before the leader is reaped, so a child that ignored SIGINT does not survive a
leader that exited on it. A command or session that ended by itself, with any
exit code, is let go, so a detached child (`server >/dev/null 2>&1 &`) survives;
`command ... background true` is the owned form. Background commands keep the
program's stdin; foreground commands get null stdin. A second signal closes new
starts, waits at most 1 second for starts already in flight, and SIGKILLs every
live group. On Windows only the direct child is killed.

**Limits:** a start still in progress after that 1-second wait (for example an
`exec` on a stalled network folder) is not waited for and may survive the
second signal. On Windows a second Ctrl-C exits FORGE at once without ending
programs it already started. When FORGE itself is killed with SIGKILL, nothing
runs and its children survive.

Under `forge serve` and in built servers, the consumer that reads the results
of a system's agents lives as long as the server, not as long as the system's
first agents: when every agent has ended the system stays idle until the
server stops, so a webhook, schedule or correlation wake after that is
consumed like one while the agents were still running, and wakes keep working
after every agent has ended (#632). A terminal error of a woken agent — budget
exhaustion, retry-limit error, inbox overflow, `proc.exit`, or a fatal state
error (`Storage`, `DuplicateAgentState`) — stops the system like the same error
of an agent from the start, reported on stderr (`System runtime error: ...` or
`system ended with proc.exit(code)`) while the HTTP server stays up; a later
wake answers `503`. An ordinary woken error is logged (`system '<name>':
detached agent failed: ...`) or follows the warden policy as before, and the
server continues. A warden-supervised agent woken without a live instance
asks its warden to start it: the warden creates it with its usual state claim,
limits, owner, tracer, cost tracking and skills, and answers with the new
instance's handle and the bus read guard of its registration, so the event is
published under that guard and the wake reports the new instance with its
restored memory keys (#737). Under `forge serve` and built
servers a warden stays alive after its agents end until the server stops, so a
later wake goes through it; under `forge run` the warden ends with its agents,
so a later wake is refused as a stopped run. A fatal state error while the system is still taking
over its initial agents' stored state ends the server itself with exit code
`1` before it listens, as described under Resuming stored agent state (#615).
`forge run` is unchanged: its system ends when its agents have ended.

#### System Settings

`[system] inbox_capacity` sets the capacity of every agent's ordered event
inbox. It is a positive integer up to the runtime channel limit, defaults to
`64`, and applies to `forge run`, `forge serve`, `forge agent`, `forge send`,
generated programs, warden restarts and rehydrated agents.

```toml
[system]
inbox_capacity = 64
```

`0`, a negative number, a non-integer or a value above the runtime channel
limit is a configuration error naming `inbox_capacity`.

### Environment Variable Overrides

Environment variables override configuration file settings:

| Variable | Purpose |
|----------|---------|
| `FORGE_CONFIG=path` | Use this configuration file. A missing, unreadable or invalid file is an error naming the path, on every command that reads the configuration and in built binaries; an empty value counts as a missing file. `FORGE_MOCK=1` or `FORGE_PROVIDER=mock` still runs without it |
| `FORGE_MOCK=1` | Enable mock provider (deterministic, for testing) |
| `FORGE_PROVIDER=name` | Override the default provider at runtime |
| `FORGE_BUDGET=usd` | Override `[llm.budget].max_cost_usd` (finite, non-negative) |

**Example:**
```bash
FORGE_PROVIDER=openai-local forge run script.forge
FORGE_CONFIG=/etc/forge/prod.toml forge run script.forge
FORGE_MOCK=1 forge test suite.forge
FORGE_BUDGET=0.25 forge run script.forge
```

### CLI Commands

#### `forge init <dir>`
Scaffold a project from a template: `pipeline` (the default), `agent`, or
`webhook-bot`. Each writes `forge.project.toml`, `forge.config.toml` (mock
provider by default), `main.forge`, a recorded `main.forge.fixtures.json`,
`expected.txt`, `.gitignore`, and an `AGENTS.md` pointing at the card and this
loop.

```bash
forge init demo                            # pipeline
forge init demo --template agent
forge init demo --template webhook-bot
forge init demo --dry-run                  # list the files, write nothing
forge init . --force                       # write into a non-empty directory
```

The scaffolded project checks and replays clean with no API key and no provider
call:

```bash
cd demo
forge check main.forge
forge test main.forge --expect expected.txt
```

A non-empty `<dir>` is refused with exit code 1 unless `--force` is given;
`--force` overwrites the template files and never removes anything else, and
`--dry-run` still applies that refusal. In every file, `{{name}}` is replaced by
the directory's base name — that is the only substitution.

Refusals write nothing, and `--dry-run` applies them too, because a preview must
predict the run it previews:

- a non-empty `<dir>` without `--force` — `<dir> is not empty; use --force to write into it`;
- a base name outside `[A-Za-z0-9_-]` plus `.` (never leading) —
  `project name '<n>' is not valid; use letters, digits, '-', '_' (rename the directory)`;
- a template path that is already a symlink —
  `<path> is a symlink; refusing to overwrite through it`. Every target is
  checked before the first write, so `--force` never follows a link out of the
  project and a refusal leaves `<dir>` exactly as it was.

#### `forge parse <file>`
Parse a FORGE program and print its abstract syntax tree (AST).

```bash
forge parse program.forge
```

#### `forge check <file>`
Type-check a FORGE program without execution.

```bash
forge check program.forge
forge check main.forge platform.forge --merge   # cross-file references resolve
forge check --manifest forge.project.toml       # the project's declared skills resolve
```

`--manifest <forge.project.toml>` registers the project's declared skills
(`[skills]` → `skills/<name>/SKILL.md`) before resolving, so
`skill.<name>.<capability>` calls type-check instead of failing with
`unknown capability`. With no files, every source the manifest declares is
checked exactly as `forge run --manifest` blocks on it — as one composed
program, with the resolver and the cross-file boundary check per file — so a
project `check` accepts is one `run` does not reject; with files, those files
are checked instead, each on its own unless `--merge` composes them. Without
`--manifest`, `skill_dirs` from `forge.config.toml` (or `FORGE_CONFIG`) apply,
exactly as for `run`. A
check runs no provider: no config at all means no config-declared skills, while
a config that exists and cannot be loaded is still an error.

#### `forge run <file>`
Execute a FORGE program using the configured provider.

```bash
forge run program.forge
```

Static checks gate the run, and only **errors** block it: the diagnostics are
printed and human mode ends with `run blocked: N error(s); nothing was
executed` (`--json` reports the `check` error envelope with `data.blocked`).
Warnings never block — human mode prints them, JSON mode lists them in the
envelope's `warnings`, and the run executes and exits with its own code.

##### Resuming stored agent state (#601)

`forge run` opens agent-state storage only when storage is opted into: a
non-empty `FORGE_STORAGE_ROOT` or a configured `[storage] root` in
`forge.config.toml`. `forge run` and `forge send` use `<root>/store.redb`;
`forge serve` keeps agent state in `<root>/server.redb`. One storage root
cannot be open in two processes at once: a locked root fails `forge run` with
`storage root '<path>' is in use by another forge process; use a different
FORGE_STORAGE_ROOT or stop that process`. It never falls back to the legacy
`./.forge-data` default and creates no directory when neither is configured —
unless the program itself uses sessions, which store under the default
sessions directory (`<cwd>/.forge-data/sessions`) as before. Without storage,
runs stay fresh and deterministic; a program containing a `memory persistent`
agent prints one warning per run on stderr (`--json` mode does not add it to
the envelope's `warnings`):

```text
warning: agent '<name>' declares persistent memory but no storage is configured; set FORGE_STORAGE_ROOT or [storage] root
```

With storage enabled, agent memory and lifecycle state are restored by
declaration name and written after each handler completes and when the agent
retires, so a later run (whether `forge run`, `forge trace`, or a compiled
executable) resumes the stored state. `agent_state_restored` is emitted once
when the instance is admitted, immediately before `AgentStarted`; a refused
spawn emits neither a restore event nor a summary row. Pool agents are
stateless for storage: pool workers neither restore nor persist agent state.
Not restored: the instruction position inside a handler, inbox contents,
timers, and schedule lease state.
With storage enabled, `forge run` validates stored state when the system
starts and at each handler checkpoint; a corrupt value or a second live
instance of a stateful declaration found there fails the run with an error
naming the key. Storage errors on warden signal-race, startup and restart
paths, and failures of detached children or of wake-created agent tasks
fail the run; failures of stored memory and lifecycle state are also traced as
`storage_error` (a failing `learn` fails the run without that trace event). A
pool call returns such an error instead of using another worker's answer or the
fallback. A wake refused before the agent starts is reported to its caller
instead: a webhook returns 500, or 503 when the agent is restarting, the warden
does not answer in time, or the run is stopping (a restarting agent's refusal
may be repeated), a schedule is marked failed, and a correlated `emit` returns
the error for a storage or wake-bound failure and logs the agent refusals
(#615, #737).

Under `forge serve` and generated servers, the data store (`server.redb` for
`forge serve`, `store.redb` for generated servers) and the wake-secret store
(`store.redb`) must open when storage is configured (`FORGE_STORAGE_ROOT`,
`[storage] root`, or for the data store of a generated server a declared
knowledge store path) or the store file already exists, including in the
default `./.forge-data`. A store that cannot be opened (in use, damaged, another
format version, or no permission) stops the server before it listens: one
`Error:` line names the root and the exit code is `1`, as in `forge run`. With
nothing configured and no store yet, a default directory that cannot be created
or written lets the server start without storage, printing the warning as
before (#903).

Under `forge serve` and generated servers, starting lasts until every agent the
system starts with — supervised ones included — has taken over its stored
state; the HTTP server does not report readiness (`Listening on ...`) before
then. A fatal state error in that time — a corrupt or unreadable stored value
or a second live instance of a stateful declaration — stops the server's work
within the 3-second stop limit, prints one `Error:` line on stderr naming the key
or agent, and exits `1` without listening. Other start errors (an ordinary
agent error, budget, `proc.exit`) behave as before: the error is reported and
the HTTP server stays up. After start, a fatal state error stops the system, is
reported on stderr, leaves the HTTP server up and later wakes answer `503`, as
described above (#615).

`forge send`, `forge agent` and generated agent commands refuse saved state
they cannot read (#854): a damaged memory value, a stored lifecycle state the
agent's `states` block does not have, or a failed read makes every dispatch
fail before the handler runs, with the same error every time naming the key,
the reason, and the storage file. A storage file that cannot be opened at all
stops the command the same way, before any handler runs. Without storage run
`forge agent` for an agent without `memory persistent`, generated commands of
a client-boundary agent, and generated commands sent to a server with
`--server`. To go on,
correct the program (for example a renamed state), or move the storage file
named in the error out of the storage root to start without saved state.
That file (`<root>/store.redb` for `forge send`, `forge run` and generated
agent commands, `<root>/server.redb` for `forge serve`) holds the state of
every agent using it; `server.redb` also holds other data of the server.
The stored values stay unchanged after the refusal. An agent without saved
state, or with valid saved state, behaves as before.

State is keyed by declaration name. With storage enabled, starting a second
live instance of the same declaration while the first is live is rejected
before any write when the declaration declares memory/states or already has
stored state:

```text
agent '<decl>': a second live instance cannot share stored state
```

This covers two aliases of one declaration in a `system` and a `spawn` of a
declaration that is already live.

##### Dry run: `forge run --dry-run <file>`

`--dry-run` parses the program, runs the same single-file static checks as
`forge run` (resolver, every checker and the boundary check), prints the
execution plan, and stops. Skills resolve from the configuration found as
usual, but not from a `forge.project.toml` beside the file, because `forge run`
itself does not use that manifest. Nothing is executed: no provider is built or
called, no process is spawned, and no agent starts.

```bash
forge run --dry-run program.forge
forge run --dry-run --json program.forge
```

The plan is the cost table (every `reason`/`classify`/`search` site, every
model-run `skill` call and `session` budget with estimated tokens and cost),
then an `Effects:` list with one `kind  location` line per side effect —
`command`, `exec`, `http` (`web.fetch`/`web.post`), `file.write`, `session`,
`spawn`, `skill` — then the line `nothing was executed`. Effects are sites, not
estimates: a site inside a `for` body is listed once.

A skill call with a deterministic executor is an effect `skill` and costs zero
tokens. Any other skill call is a `skill` operation estimated as one request
from the skill's instructions plus its arguments; for a skill that is not
loaded the instructions count as 500 tokens. The model may take more turns with
tools, so this is a lower bound. A skill call inside a `for` body is multiplied
like `reason`.

Exit codes follow `forge check`: `0` when the plan is clean, `1` when errors
blocked it (the diagnostics are printed, and `--json` reports the `check` error
envelope), `2` for warnings only. `--dry-run` conflicts with `--record`
(recording needs a provider), and `--manifest` is refused for now — a dry run
plans one `.forge` file. `forge cost <file>` reports the same estimate — the
same LLM operations, effects and totals — and runs the same static check:
skills resolve from the configuration found as usual plus the
`forge.project.toml` beside the program when present; errors are reported and
exit `1`, warnings keep exit code `2` without blocking. Both commands estimate
with the skills their own check loaded, without loading them again or building
a provider: a skill declared only in `forge.project.toml` is known to
`forge cost`, not to the dry run, which plans what `forge run` would do. Both
JSON payloads carry `effects`; only `run --dry-run`'s JSON adds `dry_run`, and
its human output appends the effects list.

#### `forge send` and `forge agent`

`forge send <file> <event> [args...]` dispatches one event to an agent and
exits; `forge agent <file>` opens a REPL for the same dispatch. Both run the
same single-file static check as `forge run` before storage is opened, a
provider is asked or anything starts: errors print the diagnostics and end with
`<command> blocked: N error(s); nothing was executed` and exit code `1`
(`--json` for `send` reports the blocked-run envelope with `data.blocked` and
the diagnostics); warnings are shown and do not block, listed in the `send`
envelope's `warnings`. Skills resolve from the configuration found as usual
(`FORGE_CONFIG`, `./forge.config.toml` or `~/.forge/config.toml`) plus the
`forge.project.toml` beside the program when present; a `forge.config.toml`
beside the program is not used to select the configuration. The agent can call
the skills the check accepts. A skill-loading error from that manifest (a
declared skill folder missing) is reported in the `send` and `cost` JSON
envelopes as an error, and in human mode as `error: ...` with exit code `1`.

#### `forge trace <file>`
Execute a FORGE program and emit a detailed JSON trace to stderr for debugging.

```bash
forge trace program.forge 2> trace.json
```

Each trace frame is a flat JSON object: `event` is the trace kind and `ts_ms` is
the elapsed milliseconds since the run started. Both root keys are reserved; an
application event name in a payload (`pool_send`, `event_emit`, `event_delivered`,
`event_delivery_failed`) is written as `event_name`, so a payload cannot
overwrite the trace kind.

#### Trace identity and lineage

An identity-bearing trace frame carries `agent` (the agent declaration name),
`instance_id` (the runtime instance UUID) and `attempt` (the incarnation
number), plus `previous_instance_id` for a replacement instance. Only these
events are stamped with those fields:

- `llm_request`, `llm_response`
- `AgentStarted`, `HandlerStarted`, `HandlerCompleted`, `StateTransition`, `AgentShutdown`
- `agent_state_restored`
- `ward_action`
- `session_cost`

`agent_state_restored` is emitted once when the instance is admitted,
immediately before `AgentStarted`; a refused spawn emits neither a restore
event nor a summary row.

Other events are not stamped with the identity triple; a payload may still
carry its own `agent` field. The lifecycle and LLM events name the process that
emitted them; `ward_action` is emitted with the identity of the instance that
failed, so it lands in that instance's summary row and attempt.

`StateTransition` is emitted once per `transition to` inside an agent with a
lifecycle, after the state changed or the transition was refused. It carries
`agent`, `from`, `to`, `outcome` (`changed` or `refused`) and, for a refusal,
`reason` (`no_such_transition`, `condition_false`, `condition_unsure`,
`condition_error` or `state_changed`). It never carries memory values,
condition text or error text, adds no run-summary row or model/cost totals, and
is not emitted outside an agent or without a lifecycle. A handler that is
cancelled or times out while a condition is evaluated writes none: the state is
unchanged and nothing was refused.

Every successful LLM call emits an `llm_request` and a matching `llm_response`
with the same `request_id` (a fresh UUID string) and `operation` (`reason`,
`classify`, `skill`, `skill_tool`, `embed`, `search`); a failed or cancelled
provider call leaves its `llm_request` without a response. This includes
embedding and search calls. `llm_request` records `prompt_len`, never the
prompt text; `llm_response` records provider, model, tokens, cost, confidence
and, for routed calls, `phase`. Prompt bodies stay out of the trace.
For `reason`, `classify`, `skill` and `skill_tool`, `llm_response` also
records `confidence` as a number or `null`, `confidence_origin` (`measured`,
`unknown`, `config`, `mock`, `estimate` or `label`), and `confidence_reason`
only when the origin is `unknown`. `embed` and `search` carry no origin.

Lineage rules:

- A new instance starts at `attempt` 1 with no `previous_instance_id`: an
  unsupervised or system agent, a pool agent worker, an agent spawned by
  another agent, or a name re-adopted after release.
- A supervised replacement (restart, replace or downgrade) is
  `attempt + 1` with `previous_instance_id` naming the last admitted instance
  of that managed name. Scope `downstream`/`all` siblings are each recreated
  from their own lineage, so each sibling advances its own attempt. A `nudge`
  on a running instance is not a replacement and advances nothing; a `nudge`
  on an ended instance restarts, and does advance the lineage.
- A refused or cancelled spawn that never enters supervision does not advance
  the lineage. Releasing a managed name drops its lineage, so the next spawn
  of that name is attempt 1 again.
- When a wrapped failure signal comes from an instance that is no longer the
  one managed under the signal's agent name (or has no subject), the supervisor
  drops it and emits `stale_signal_dropped` with `warden`, `agent` (null when
  there is no subject), `signal` (`crash`, `timeout`, `stuck`, `hallucination`,
  `contradiction` or `budget`), `origin` and `current_instance_id` (null when
  no instance holds the name). It is not identity-stamped and adds no run
  statistics. A `stuck` or `hallucination` report about turns from before a
  `nudge` is dropped in the same way, with `origin` equal to
  `current_instance_id`.

Who inherits and who starts fresh: tasks, flow stages, pool task workers and
skills called by an agent inherit the executing agent's identity; a pool agent
worker and a child spawned by an agent get their own new identity at attempt 1.
Calls outside an agent (for example from `fn main`) carry no identity and are
bucketed as `outside_agent`. `forge agent`, `forge send` and generated runtimes
(`forge build`) produce no trace events and no run summary.

#### Record and replay

`forge run --record` stores every provider response in a JSON fixture file;
`forge test` replays that file. A replayed run makes no provider calls and
reports zero tokens and zero cost, so iterating on a program is free. A
recording whose calls all name the mock provider (and an empty recording that
makes no call) replays with no provider configuration at all — the fixture
alone selects the mock provider — while a recording that names any other
provider still needs that provider configured.

```bash
forge run program.forge --record               # → program.forge.fixtures.json
forge run program.forge --record out/fx.json   # explicit path
forge test program.forge                       # replay
forge test program.forge --fixtures out/fx.json
forge test program.forge --expect expected.txt # replay, then assert stdout
```

`--expect <file>` requires the replayed output to match the file, ignoring
trailing whitespace on both sides; a mismatch exits 1 and prints a short
line diff.

The file is one JSON document per program, keyed by a SHA-256 hash of the
provider name, system prompt, prompt, JSON mode, and tool names. Repeating an
identical prompt replays the recorded responses in order (index 0, 1, …). The
file is rewritten after each call, so a recording interrupted by a crash still
replays what it captured.

A call with no recorded response is a hard error — never a silent fallback to a
live provider. Recordings store the confidence and its origin; replay returns
the same (see [Confidence from a provider](#confidence-from-a-provider)):

```
no recorded response for provider 'mock' (prompt starts: "…"); re-record with: forge run <program.forge> --record <fixtures.json>
```

`--record` may carry an optional path, so give the program file first
(`forge run program.forge --record`) — otherwise the path is read as the file.

**Limitations**

- Fixtures are keyed by request content plus occurrence order, not by call
  site. Identical prompts replay in arrival order, so re-record after changing
  the program, its inputs, or its control flow.
- Embedding providers are not recorded or replayed. `data.embed` /
  `data.search` are server-only and only reachable under `forge serve`; those
  programs still reach the embedding endpoint.
- Missing-fixture errors get a diagnostic code with the JSON envelope (#475).
- Manifest runs are not supported yet: `--record` and `forge test` take a single
  `.forge` file, and `--manifest` plus `--record` is rejected.
- The configured provider must still be constructible, so a real provider still
  needs its API key present. It is never called during replay.

---

## 7. Events

Events are named, typed messages that agents emit and subscribe to. They form the backbone of inter-agent communication in FORGE.

### Syntax

```
event <Name>
  <field>: <Type>
  <field>: <Type>
```

### Components

| Component | Description |
|-----------|-------------|
| `event <Name>` | Declares an event with an uppercase identifier |
| `<field>: <Type>` | One or more typed fields at 2-space indent (i1) |

Event names must start with an uppercase letter. Each field occupies its own line at i1 indentation, with a name, colon, and type annotation.

### Emitting Events

Events are emitted from agent handlers and endpoints using the `emit` statement with named arguments. `emit` written in `fn main` is error `E165`: there is no event bus there. An `on start` handler starts a chain when the program runs: the system subscribes every agent before any start handler dispatches.

```
emit <EventName>(<field>: <expr>, <field>: <expr>)
```

### Subscribing to Events

Agents receive events via the `subscribe` clause, with an optional `where` filter:

```
subscribe <EventName>
subscribe <EventName> where <expr>
```

### Delivery Order and Shutdown

An agent has one ordered inbox: every event it subscribes to arrives through a single queue, in the order it was published. An agent subscribed to `One`, `Two` and `Three`, whose emitter publishes them in that order, handles them in that order — event names never race each other. Declaring the same event twice handles one published event once, if any of its `where` filters accepts it. A `where` filter runs in the agent, so an event it would refuse also takes a place in the inbox. The order is guaranteed for events from one publisher: the `emit` statements of a single handler run in the order written. Events published concurrently by different agents may interleave differently between runs.

An agent's inbox holds `[system] inbox_capacity` events (default `64`). An
event that does not fit a full inbox is a terminal `InboxOverflow` error naming
the event, target agent, instance and capacity: the emitter never blocks, the
deliveries other subscribers already accepted are kept, and the error message
reports how many deliveries were accepted and how many were not (deliveries,
not agents: an agent reached by both a subscription and a route counts twice). `forge
run` stops the agents and exits `1`, with tracing on or off; the first overflow
is kept in the bus, warden policy does not run for it and a warden restart does
not clear it. A closed inbox — a retired listener — is not an overflow: that
delivery is skipped and traced as `event_delivery_failed` with reason
`subscriber disconnected`. Full-inbox delivery is also traced as
`event_delivery_failed` with `event_name` naming the event and reason `channel
full`.

Events arriving over HTTP are the exception: a webhook or approval request
whose event hits a full inbox answers `503` naming the event and stating the
partial delivery, and an `emit` in an endpoint fails that request with `503`
and the same `InboxOverflow` text. The server keeps running, and nothing is
recorded as a terminal overflow.

`retire` shuts the agent down. Events emitted in the same handler are published before the retire takes effect, then the agent's inbox closes and the bus forgets its subscriptions: no later publish is delivered to a retired agent, and under `forge run` a system whose agents have all retired exits. Under `forge serve` the system stays until the server stops, so later wakes are still consumed (#632); a warden stays too, so a later wake of its retired agent goes through it. A named `retire "<name>"` asks the target to finish its current handler first (see Spawn and Find).

### Examples

**Declaring events:**

```forge
event CustomerMessage
  customer: Text
  content: Text

event Resolved
  customer: Text
  summary: Text
```

**Emitting an event from a handler:**

```forge
emit Resolved(customer: customer, summary: memory.topic)
```

**Subscribing with a filter:**

```forge
subscribe CustomerMessage where customer == memory.customer
```

**Events with numeric fields:**

```forge
event TopicCompleted
  topic: Text
  score: Number

event SessionSummary
  total_questions: Number
  correct: Number
  level: Text
```

### Best Practices

1. **Name events as nouns or past-tense verbs** -- `CustomerMessage`, `Resolved`, `TopicCompleted`
2. **Keep event payloads minimal** -- include only the data subscribers need
3. **Use `where` filters to scope subscriptions** -- avoid processing irrelevant events

---

## 8. States

States declare finite state machines that govern agent lifecycles. Each `states` block defines a set of named states and the legal transitions between them, with optional `when` conditions.

### Syntax

```
states <Name>
  <from> -> <to>
  <from> -> <to> when <expr>
```

### Components

| Component | Description |
|-----------|-------------|
| `states <Name>` | Declares a state machine with an uppercase identifier |
| `<from> -> <to>` | Declares a legal transition between two states |
| `when <expr>` | Optional condition evaluated by `transition to <to>`; sees only `memory.<field>` |

Each transition occupies its own line at i1 indentation. A state can have multiple outgoing transitions, and multiple transitions can target the same state (including self-transitions).

### Transition Conditions

A `when` condition is evaluated when `transition to <to>` runs, on the agent's memory at that moment: writes earlier in the handler count, later ones do not. The condition sees `memory` only — no handler parameters, locals, `lifecycle` or state names. Literals, `pure` declarations and pure built-ins (`text.to_number`, `text.replace`, `toml.parse`, `json.parse`) work. Model calls, effects, `try...or`, `skill` and pools are check errors (`E048`).

At check time a condition must use `memory.<field>` directly: `memory` alone, `memory["x"]` and `(memory).x` are errors (`E046`). A bare name is `E046`, with a `memory.<name>` hint when a bound agent declares that field. A capitalized name is allowed only when it is a variant declared in the program (by a `gives` clause or a `type` declaration); otherwise it is `E046`. Every agent bound to the `states` block must declare each `memory.<field>` the condition reads (`E047`, each lacking agent named, also after merging files); a block bound to no agent skips only that field check. A function from a boundary the file may not use is rejected like any other reference (`E058`–`E061`).

Evaluation follows the edges, in declaration order:

1. Only edges from the current state to the target state are considered.
2. The first edge with no condition, or whose condition is true, permits the transition.
3. A condition error, or a value that is not sure (confidence below `0.8`), ends the search and fails the handler, whether the value is true or false. Errors inside the condition propagate unchanged, and the truth test is the same as for `if` and `requires`.
4. If every matching edge is false, the transition fails at runtime like an illegal transition: the error names both states and the position of each false condition. The state is unchanged, the rest of the handler does not run, and earlier memory writes stay, including persistent ones. A warden treats it like every handler error.
5. If another task changed the state while the condition was evaluated, the transition also fails with a runtime error instead of silently succeeding.

Self-transitions are ordinary edges. A transition condition never calls a model, costs nothing, and leaves `lifecycle` as the handler sees it unchanged (the handler keeps the state it started with).

### Binding to an Agent

An agent binds to a state machine via the `lifecycle` clause:

```forge
agent my_agent
  lifecycle: MyStates
```

The agent then uses `transition to <state>` to move between states. The compiler validates that all transitions are legal with respect to the declared state machine; at runtime `transition to` also checks the conditions of every matching edge.

### Compiler Enforcement

The states checker produces **errors** for:

| Error | Description |
|-------|-------------|
| Unknown lifecycle | Agent references a `states` block that does not exist |
| Unknown state in guard | A `requires lifecycle == X` references a state not in the block |
| Unknown state in transition | A `transition to X` targets a state not in the block |
| Illegal transition | A `transition to X` from a guarded state has no matching edge in the block |
| Unguarded transition | A handler contains `transition to X` without a `requires lifecycle == ...` guard |
| Conflicting guards | A handler has more than one lifecycle guard |
| `E046` — name not allowed in a condition | The condition reads a bare name, uses `memory` other than as `memory.<field>`, or names a capitalized variant the program does not declare |
| `E047` — memory field not declared by a bound agent | The condition reads `memory.<field>` that an agent bound to the block does not declare (each lacking agent is named, also after merging files) |
| `E048` — operation not allowed in a condition | The condition calls a model, performs an effect, uses `try...or`, or uses `skill` or a pool |
| Forbidden boundary reference | The condition references a symbol from a boundary the file may not use (`E058`–`E061`) |

The states checker produces **warnings** for:

| Warning | Description |
|---------|-------------|
| Terminal state | A state has no outgoing transitions (may be intentional) |
| Unreachable state | A state has no incoming transitions and is not an initial state |
| Opaque guard | A lifecycle guard is too complex for static analysis (e.g., `lifecycle != X`) |

### Examples

**Basic state machine:**

```forge
states SupportPhase
  greeting -> active when memory.message_count > 0
  active -> resolved
  active -> escalated

agent support
  lifecycle: SupportPhase
  memory
    message_count: Number
  on greet
    requires lifecycle == greeting
    memory.message_count = memory.message_count + 1
    transition to active
```

**Game lifecycle:**

```forge
states GamePhase
  waiting -> playing when memory.player_count == 2
  playing -> finished
  finished -> waiting

agent game
  lifecycle: GamePhase
  memory
    player_count: Number
  on join
    requires lifecycle == waiting
    memory.player_count = memory.player_count + 1
    if memory.player_count == 2
      transition to playing
```

**Multi-level progression with self-transition:**

```forge
states TutorPhase
  beginner -> intermediate when memory.score >= 3
  intermediate -> advanced when memory.score >= 7
  advanced -> advanced

agent tutor
  lifecycle: TutorPhase
  memory
    score: Number
  on answer
    requires lifecycle == beginner
    memory.score = memory.score + 1
    if memory.score >= 3
      transition to intermediate
```

### Best Practices

1. **Declare all states explicitly** -- every state name must appear in at least one transition
2. **Guard transitions with `memory` conditions** -- write the memory field before `transition to`; conditions see only `memory.<field>` and a false or unsure condition fails the handler
3. **Use `requires lifecycle == <state>` in handlers** -- this enables the compiler to verify transition legality
4. **Terminal states are intentional** -- if a state has no outgoing edges, the compiler warns; this is correct for final states like `resolved` or `finished`

---

## 9. Agents

Agents are long-lived, event-driven actors with persistent memory, lifecycle state, timers, and supervision. They are the primary construct for modeling autonomous behavior in FORGE.

### Syntax

```
agent <name>
  lifecycle: <StatesName>
  memory
    <field>: <Type>
  timer <name>: <duration>
  subscribe <EventName> where <expr>
  warden_override
    on <failure>: <response>, <scope>

  on <event>(<param>: <Type>)
    requires <expr> on fail: <policy>
    <statements>

  if stuck for <N> turns
    <statements>
```

All clauses are optional except for at least one `on` handler.

### Components

| Component | Description |
|-----------|-------------|
| `agent <name>` | Declares an agent with a lowercase identifier |
| `lifecycle: <Name>` | Binds the agent to a `states` block for lifecycle management |
| `memory` | Declares persistent fields that survive across handler invocations |
| `timer <name>: <duration>` | Declares a named timer with a duration (e.g., `10m`, `30s`, `1h`) |
| `subscribe <Event>` | Subscribes to events from the event bus |
| `warden_override` | Overrides warden policies for this specific agent |
| `on <event>` | Declares a handler that runs when the named event occurs |
| `if stuck` | Declares a recovery policy when the agent is stuck |

### Memory

Memory fields persist across handler invocations within the same agent instance. They are accessed and updated using dot notation:

```forge
memory
  score: Number
  topic: Text
  history: Text[]
```

Reading: `memory.score`, `memory.topic`

Writing: `memory.score = memory.score + 1`

Array indexing: `memory.board[cell] = player`

List confidence and indexing: a list value keeps the lowest confidence of its
items. An indexed write `memory.field[index] = value` also counts the index:
the written item is capped by the index's confidence, and the field's
confidence is recomputed as the lowest confidence of its items afterwards, so
overwriting the only doubtful item with a sure value makes the field sure
again. Reading an item (`memory.field[index]`) keeps the item's own confidence
capped by the index's confidence; reading the field (`memory.field`) returns
the list's stored confidence.

Persistent memory stores confidence as it is and does not migrate on load: a
list saved before this rule keeps its stored outer confidence (usually `1.0`)
and each item's own confidence, so indexing it still uses the item's own
confidence and the next indexed update recomputes the outer confidence from
the items.

### Lifecycle and State Tracking

When an agent declares `lifecycle: <StatesName>`, the compiler-verified way to change state is the `transition to <state>` statement, paired with `requires lifecycle == <state>` guards. This combination enables static analysis: the compiler checks that every transition is legal in the declared state machine and that handlers guard which state they operate in.

Memory fields can track additional agent state (e.g., counters, flags, context), but memory writes are **not checked** against the state machine. Using `memory.status` to track phase instead of `transition to` bypasses all compiler guarantees — the states checker cannot verify transition legality, detect illegal transitions, or warn about unreachable states.

**Rule:** If you declare a `lifecycle`, use `transition to` and `requires lifecycle ==` for state changes. Use memory for data that is orthogonal to the lifecycle (scores, names, accumulated context).

### Timers

Timers are declared with a name and a duration. Duration suffixes are `s` (seconds), `m` or `min` (minutes), and `h` (hours).

```forge
timer session_timeout: 10m
timer reconnect_window: 30s
```

Declaring a timer makes it available but **does not start it**. Timers are inert until a handler explicitly calls `start <timer>`. An un-started timer never fires. This is intentional — the agent controls exactly when the countdown begins.

```forge
on open(service: Text)
  memory.service = service
  start ack_deadline        # arms the 30s countdown

on acknowledge(owner: Text)
  cancel ack_deadline       # disarms — the timer will not fire
```

Timer events are handled with the `on <timer_name>.expired` handler:

```forge
on session_timeout.expired
  say "Session timed out"
  escalate to human
```

Timers can be controlled with statements:

| Statement | Description |
|-----------|-------------|
| `start <timer>` | Arms the timer — begins the countdown from its declared duration |
| `start <timer> for <expr>` | Arms the timer for a specific context (e.g., a player or session) |
| `cancel <timer>` | Stops the timer — it will not fire unless started again |
| `cancel <timer> for <expr>` | Cancels the timer for a specific context |
| `reset <timer>` | Cancels and re-starts the timer from its full declared duration |

### Schedules

Schedules are durable, cross-session wall-clock triggers. Where a `timer` is agent-local, cancellable, and protocol-scoped (a countdown the agent arms inside a flow), a `schedule` is declarative and persistent: it fires on its own cadence, independently of any particular session.

```forge
agent reviewer
  memory persistent
    current_level: Text
  schedule mastery_review
    when: daily at "09:00"
    mode: spawn
    prompt: "Reassess specialist mastery from last 24h TaskCompleted signals."
  schedule drift_check
    when: every 6h
    mode: wake
    emit: DriftCheckDue

  on DriftCheckDue
    say "drift check fired"
```

> **Status:** Fully shipped. Grammar, AST, compile-time checker, `WakeService`, and `CronDriver` are all available. Both `mode: spawn` and `mode: wake` are runtime-dispatched.

A schedule block must declare `when:` and `mode:`. Extra options depend on the mode.

#### The `when:` clause — three forms

| Form | Example | Meaning |
|------|---------|---------|
| `daily at "HH:MM"` | `when: daily at "09:00"` | Fire once per day at the given 24-hour clock time. Hour must be 0–23, minute 0–59. |
| `every <duration>` | `when: every 6h` | Fire at a fixed interval. Uses the same duration suffixes as `timer` (`s`, `m`, `min`, `h`, `d`). Duration must be positive. |
| `cron "..."` | `when: cron "0 9 * * *"` | Fire on a standard 5-field Unix cron expression (`m h dom mon dow`). |

FORGE cron is strict 5-field. Seconds-first (6-field) cron strings are a compile error.

#### The `mode:` clause — two modes

| Mode | Requires | Effect |
|------|----------|--------|
| `mode: spawn` | `prompt: "..."` | Starts a **stateless turn**. The prompt text is the agent's only input for that turn — no prior memory state, no conversation history. Use when the work is a self-contained reassessment. |
| `mode: wake` | `emit: EventName` **or** an `on <schedule_name>.tick` handler | **Rehydrates** the agent's `memory persistent` state and publishes an event. Use when the scheduled work must consult or update long-lived memory. |

`mode: wake` of a warden-supervised agent with no live instance asks the warden to start it; the event is published once the new instance is subscribed. The wake-started instance is attempt 1 with a fresh lineage, and from then on it is an ordinary supervised agent. The wake handle reports that new instance (`webhook_received.rehydrated` is `true`) with its restored memory keys (`schedule_rehydrated.memory_keys_restored`). The wake is refused, with its own message, when the agent was escalated (`agent '<name>' was escalated to a person and cannot be woken`), while it waits for its restart (`agent '<name>' is restarting and cannot be woken yet`), when the system's `max_agents` limit is reached, or when the run has stopped (`agent '<name>' is supervised by a warden whose run has stopped`). A webhook answers `503`, repeatable, for a restarting agent and the same response as before for the others (`503` when the run is stopping, `500` otherwise); a schedule records the refusal as its error and a correlation logs it and skips the target event.

All wakes — schedules, correlation routing and webhooks — follow the same admission rule: an instance whose process has ended is replaced by a new instance that restores the last stored state, and if the target instance is stopping, the wake waits up to 5 seconds for it to leave the registry before starting a new one. Reaching that bound fails the wake and publishes nothing (the webhook answers `503`), and so does a wake whose target event (`E` if `emit:` is declared, otherwise the inbound event) reaches no subscriber (webhook `503` with no `webhook_received`; a correlated wake returns the error). Waiting for a warden to answer has the same bound, with its own message when it expires: `agent '<name>' did not get an answer from its warden within the wake bound`; that also fails the wake and publishes nothing (webhook `503`). A `webhook` block with `mode: wake` implies a subscription on its `emit` event when no subscription for that event is declared; an explicit `subscribe` keeps its `where` filter next to a webhook and still delivers the event once (a `schedule` or `correlate` that targets the same event accepts it unfiltered). A `correlate ... emit: E` block publishes `E` after the inbound event, both carrying the inbound event's fields, so the woken agent receives `E` while other subscribers still receive the inbound event; `E` is published only after a matching hit and a successful wake. When several agents have a stored row matching the same inbound event and value, the driver checks registrations in a deterministic order — event, agent name, then field — and wakes exactly one, so the same agent is always chosen. Events accepted into an inbox but dropped when the agent ends are traced as `event_delivery_failed` with reason `agent ended`.

An agent's `webhook`, `schedule`, and `correlate` blocks take effect only when the running `system` lists that agent under `use`, not when only a warden manages it; without that, no agent instance is supervised to receive the wake or handle the emitted event, and the `/wake/{agent}/{trigger}` route is not opened. On start, `forge serve` and built servers print one warning line per agent and block kind (`webhook`, `schedule`, or `correlate`) without effect; if the system itself cannot be built, they print only that error.

The pairing requirement for `mode: wake` is compile-time enforced:

- Provide `emit: SomeEvent` and a matching `on SomeEvent` handler in the same agent, **or**
- Provide no `emit:` and a handler named `on <schedule_name>.tick` (default sink).

Either satisfies the compiler; declaring both an `emit:` and a default tick handler is fine.

#### Optional: `precision: high`

By default the dispatcher evaluates schedules at minute granularity. `precision: high` enables per-second firing for this schedule (e.g. `when: every 30s`).

```forge
schedule heartbeat
  when: every 30s
  mode: wake
  emit: Heartbeat
  precision: high
```

#### The `prompt:` template

For `mode: spawn`, `prompt:` uses FORGE's standard template string, so `{expr}` interpolation against agent memory is available at fire time:

```forge
schedule review
  when: daily at "09:00"
  mode: spawn
  prompt: "Review the last 24h, compare against {memory.current_level} targets."
```

#### Compile-time guarantees

The schedule checker catches all of the following at `forge check` time:

- Missing `when:` or `mode:`
- `mode: spawn` without `prompt:`; `mode: wake` without an `emit:` or matching `.tick` handler
- Duplicate schedule names inside one agent
- Duplicate option lines (e.g. two `when:` lines) inside one block
- Malformed cron strings (5-field Unix)
- Time literals outside `00:00`–`23:59`
- `every 0s` / `every 0m` / `every 0h`
- Schedule name colliding with a timer name or handler event name in the same agent

Extraneous options — `emit:` under `mode: spawn`, or `prompt:` under `mode: wake` — produce warnings rather than errors.

#### When to reach for `schedule` vs `timer`

Use `timer` when the countdown is **inside a flow**: "if the user doesn't respond in 30 seconds, escalate." The agent arms, cancels, and resets the timer explicitly; the lifetime is the session.

Use `schedule` when the cadence is **orthogonal to any session**: "every morning at 09:00, reassess mastery," or "every 6 hours, publish a drift check." The dispatcher owns the cadence; the agent only declares it.

### Handlers

Handlers are the core of agent behavior. Each handler responds to a named event and may declare parameters and a return type. A handler for a declared event may take only that event's fields as parameters in any order with matching types (`E169`); a pool or dispatch handler is checked when its name is a declared event, and handlers whose event name is not declared (`start`, timer `.expired`, undeclared pool and dispatch names) are not checked. The `event` declaration is the contract: fields that only happen to arrive (webhook body, an undeclared `emit` label, extra inbound `correlate` fields, a `forge send` argument) must be declared before a handler can take them as parameters, while runtime-added `prompt: Text` for a spawn schedule, `request_id: Text`/`approved: Bool`/`comment: Text` for a declared `ApprovalResponse`, and `argN`/`arg_N` are allowed without a declaration.

```forge
on <event>(<param>: <Type>, <param>: <Type>): <ReturnType>
  <statements>
```

Handler names support dot notation for scoped events (e.g., `session_timeout.expired`).

#### Requires Guards

Handlers can declare preconditions using `requires` clauses. Each guard specifies an expression that must be true and a fail policy for when it is not:

```forge
requires <expr> on fail: <policy>
```

A handler may consist of `requires` clauses only. When every guard holds it ends without a value, like a handler whose last statement gives nothing. A handler with no body at all — neither guards nor statements — is a parse error.

| Fail Policy | Description |
|-------------|-------------|
| `silent` | Silently drop the event |
| `log` | Log the failure and drop the event |
| `escalate` | Escalate to the agent's supervisor |
| `crash` | Crash the agent |
| `give <expr>` | Return an expression as the handler result |

### Agent Statements

Inside handlers, agents have access to the following statements in addition to standard control flow:

| Statement | Syntax | Description |
|-----------|--------|-------------|
| Emit | `emit Event(field: val)` | Publish an event to the bus |
| Transition | `transition to <state>` | Move to a new lifecycle state |
| Escalate | `escalate to <target>` | Escalate to a named supervisor or entity |
| Forward | `forward <expr> to <expr>` | Forward a message to another agent |
| Memory update | `memory.field = <expr>` | Update a persistent memory field |
| Memory array update | `memory.field[idx] = <expr>` | Update a specific array element |

The `escalate to <target>` target is an **unresolved name** — FORGE does not validate it at compile time. In a supervised context (under a warden), escalation signals are delivered to the warden, which decides how to respond. The target name is metadata the supervisor or runtime can use for routing. Common conventions: `human` (hand off to a human operator), a declared agent name (forward to that agent), or a domain-specific label like `oncall_manager`.

### Stuck Policy

The `if stuck` block defines recovery behavior when the agent cannot make progress. The optional `for N turns` clause specifies how many idle turns trigger the policy:

```forge
if stuck for 3 turns
  say "Escalating after repeated stuck state"
  escalate to human
```

Without a turn count, the stuck policy triggers on any stuck detection:

```forge
if stuck
  escalate to human
```

Under a warden, a declared `if stuck` body runs **before** the warden is told:
neither `Hallucination` nor `Stuck` is sent while the body is running. The body
uses the same handler time limit as a handler, `FORGE_HANDLER_TIMEOUT_SECS`
(default `60` seconds), counted from the start of the body. A supervised
recovery that needs longer than the limit — for example one that waits for a
person — needs a higher `FORGE_HANDLER_TIMEOUT_SECS`.

An agent is stuck only when it repeats itself on the same input. The
similar-responses and unchanged-memory signs count only when every turn in
the window handled the same input — the same event with the same field
values. Different events answered alike, with no memory writes, are work,
not a loop. A timer or schedule handler with no field values is the same
input on every tick, so alike answers on every tick still count. The
low-confidence signs do not depend on the input.

Unknown turns do not count toward the low-confidence signs: the `stuck`
check for low confidence and the `hallucination` check need a full window of
known values, and an unknown turn defeats both. The other signs (similar
responses, unchanged memory) still apply.

What the warden observes for each supervised recovery outcome:

| Outcome | Warden observation |
|---------|--------------------|
| Body ends normally or with `give` | State is persisted and events emitted so far are delivered first, then `Hallucination` (if detected) and `Stuck` are sent; a `give` keeps its value |
| Body retires | State is persisted and the agent retires purposefully; no signal, action, restart or warden event |
| Ordinary error or limit reached | No signal is sent; the failure is classified as `Stuck`, never `Crash` |
| `Storage`, `DuplicateAgentState`, `BudgetExceeded`, `InboxOverflow`, `RetryLimitExceeded`, `Exit`, or any error after the run owner stopped | The error keeps its own type instead of becoming a stuck-recovery failure |

A contradiction reported by a session that the body runs is a failure of its
own; it is handled immediately and is not deferred until the body finishes.

An agent with no open subscriptions (`subscribe`, `schedule`, `correlate`)
exits right after its signal; its clean exit waits for that signal, and the
exit is a normal exit, not a crash.

### Warden Override

An agent can override its warden's default policies using a `warden_override` block:

```forge
agent classifier
  warden_override
    on stuck: replace, self

  on start
    say "ready"
```

This takes precedence over the warden's policy for the specified failure type.

### Examples

**Support bot with lifecycle, memory, timers, and events:**

```forge
agent support_bot
  lifecycle: SupportPhase
  memory
    topic: Text
    message_count: Number
    escalation_count: Number
  timer session_timeout: 10m
  subscribe CustomerMessage where customer == memory.customer

  on message(customer: Text, content: Text)
    memory.message_count = memory.message_count + 1
    reset session_timeout
    intent = classify content into ["question", "complaint", "feedback", "urgent"]
    response = reason "Help this customer with their {intent} about: {content}"
    when response.sure -> say response
    when response.unsure -> say "Let me look into that for you."
    else -> escalate to human

  on resolve(customer: Text)
    cancel session_timeout
    emit Resolved(customer: customer, summary: memory.topic)
    transition to resolved

  on session_timeout.expired
    say "Session timed out"
    escalate to human

  if stuck for 3 turns
    memory.escalation_count = memory.escalation_count + 1
    say "Escalating after repeated stuck state"
    escalate to human
```

**Game room with requires guards and pattern matching:**

```forge
agent room_agent
  lifecycle: GamePhase
  memory
    board: Text[9]
    current_turn: Text
    player_count: Number
  timer reconnect_window: 30s
  subscribe PlayerJoined where room == memory.room

  on join(player: Text)
    requires lifecycle == waiting on fail: give "game already started"
    requires memory.player_count < 2 on fail: give "room full"
    memory.player_count = memory.player_count + 1
    emit PlayerJoined(player: player, room: "main")
    if memory.player_count == 2
      transition to playing

  on disconnect(player: Text)
    start reconnect_window for player

  on reconnect(player: Text)
    cancel reconnect_window for player

  on move(player: Text, cell: Number)
    requires player == memory.current_turn on fail: silent
    requires memory.board[cell] == "_" on fail: give "cell taken"
    memory.board[cell] = player
    result = check_winner(memory.board)
    match result
      Winner(who) -> give GameResult(winner: who, detail: "three in a row")
      Draw -> give GameResult(winner: "none", detail: "draw")
      _ -> say "next turn"
    memory.current_turn = next_player(memory.current_turn)

  on reconnect_window.expired
    escalate to lobby

  if stuck for 5 turns
    say "game appears stuck"
    escalate to lobby
```

### Testing Agents with the REPL

The `forge agent <file>` command launches an interactive REPL for manual handler testing. Type an event name with optional arguments to dispatch it:

The transcript below uses `support_bot.forge`, which lives in
[`ncmlabs/forge-examples/agents`](https://github.com/ncmlabs/forge-examples/tree/main/agents)
since #488:

```
$ forge agent support_bot.forge
FORGE Agent: support_bot
  memory: topic, message_count, escalation_count
  handlers: message, resolve, session_timeout.expired

Type an event name with optional arguments. Examples:
  message "alice" "I need help with billing"
  resolve "alice"
  quit

> message "alice" "I need help with billing"
→ Let me help you with your billing question...

> quit
bye!
```

The REPL is **dispatch-only**: it processes typed events through handlers but does not run the full agent event loop. This means:

- **Timers** do not fire -- `start <timer>` is accepted but the countdown runs with no listener
- **Event bus subscriptions** are inactive -- `subscribe` and `emit` have no bus to publish to
- **Warden supervision** is not active -- stuck detection and failure policies do not apply

For full runtime behavior including timers, subscriptions, and warden supervision, use `forge run` with a system that orchestrates the agent.

### Best Practices

1. **Always declare a lifecycle** -- state machines make agent behavior predictable and verifiable
2. **Guard handlers with `requires`** -- use lifecycle guards (`requires lifecycle == waiting`) so the compiler can verify transition legality
3. **Keep handlers focused** -- each handler should respond to one event with a clear purpose
4. **Use `give` in fail policies** -- prefer `give <message>` over `silent` to provide callers with feedback
5. **Define stuck policies** -- agents that interact with LLMs should have stuck recovery to prevent infinite loops
6. **Start timers explicitly** -- declare the timer for its name and duration, then call `start` in the handler where the countdown should begin

---

## 10. Type Definitions

Type definitions declare named record types with typed fields. They are used as structured return values, event payloads, and handler results.

### Syntax

```
type <Name>
  <field>: <Type>
  <field>: <Type>
```

### Components

| Component | Description |
|-----------|-------------|
| `type <Name>` | Declares a type with an uppercase identifier |
| `<field>: <Type>` | One or more typed fields at 2-space indent (i1) |

### Constructing Values

Type instances are constructed using the type name with named arguments:

```
<TypeName>(<field>: <expr>, <field>: <expr>)
```

### Matching on Types

Types work with `match` for structural pattern matching. Constructor patterns bind inner values to variables:

```forge
match result
  Winner(who) -> give GameResult(winner: who, detail: "three in a row")
  Draw -> give GameResult(winner: "none", detail: "draw")
  _ -> say "next turn"
```

### Examples

**Declaring and using a type:**

```forge
type GameResult
  winner: Text
  detail: Text
```

Used as a return value:

```forge
give GameResult(winner: who, detail: "three in a row")
```

### Best Practices

1. **Use types for structured returns** -- prefer `give GameResult(winner: who, detail: msg)` over returning raw text
2. **Name types as nouns** -- `GameResult`, `SessionSummary`, `Classification`
3. **Keep types small** -- two to four fields is typical; split larger structures into separate types

---

## 11. Pools

Pools manage groups of identical worker agents and dispatch work using a specified strategy. They provide built-in consensus, redundancy, and timeout handling.

### Syntax

```
pool <name>
  workers: <AgentOrTask> * <count>
  strategy: <strategy>
  timeout: <duration>
  fallback: <handler>
```

### Components

| Component | Required | Description |
|-----------|----------|-------------|
| `pool <name>` | Yes | Declares a pool with a lowercase identifier |
| `workers: <Name> * <N>` | Yes | Specifies the worker type and instance count |
| `strategy: <strategy>` | Yes | Specifies how results are aggregated |
| `timeout: <duration>` | No | Maximum wait time before fallback (e.g., `15s`, `30s`). After a result or the timeout, the pool waits up to 3 s for the workers it aborted to end, so with a worker that cannot be cancelled the caller can resume up to 3 s later. |
| `fallback: <handler>` | No | Handler to invoke if all workers fail or timeout |

### Strategies

| Strategy | Description |
|----------|-------------|
| `fastest` | Return the first result from any worker |
| `all` | Wait for all workers and return all results |
| `majority` | Return the result agreed upon by a majority of workers |
| `quorum(N)` | Return when at least N workers agree |
| `first(N)` | Return the first N results |

When a strategy has no usable result, its error names the first worker error (a worker panic is reported as `worker panicked: ...`). `all` fails with the first worker error; with every other strategy a failed worker counts as no answer. The trace shows that a worker failed, without the error text.

Pool confidence: `majority` and `quorum` return the agreement ratio, a
number of their own, also when some workers are unknown. `fastest` returns
early only for a `sure` result; otherwise it waits and takes the highest
known confidence. `all` combines the workers' confidences, so an unknown
member makes the result unknown, unless a member is `0.0`.

### Sending Work to a Pool

Invoke a pool using dot-method syntax:

```
result = <pool_name>.send(<method>, <args>)
```

Arguments after the event name stand for one list of names: if the event is
declared, its fields in declaration order, also when the handler declares
parameters; otherwise the handler's parameters in order. Each argument binds
to its name and to `arg_N` (`arg_0`, `arg_1`, ...), so a handler with a subset
of a declared event's fields can read the others as with `emit`. The count is
checked against the same list, and only if the handler declares parameters: a
wrong count is an `E174` check error when the event name is a literal
(including a parenthesized name, and a call with no event name uses the
`default` handler) and a runtime error otherwise, naming the handler and the
expected and given counts. A handler with declared parameters is refused with
a wrong count even if it reads only `arg_N`, so such a program has to change
its call or drop the parameters. Argument values keep their types, as in a
direct call.

Pool workers share the run's cost tracker. A worker that crosses the run
budget ends the pool call with the typed budget error rather than a failed
answer or a fallback result. With a budget configured, the pool call returns
after all its workers have finished or the pool's timeout expires, so every
worker that finishes before the pool's timeout is counted and a budget error is
seen before the result is used. A worker cancelled at the timeout may still be
charged by the provider without being counted, and the pool call can still
succeed with the winner's answer. Without a budget, remaining workers are
cancelled as before. A pool with a budget and no `timeout` waits for its
slowest worker, so declare a `timeout` on pools whose workers may not return.

A worker that calls `proc.exit(code)` ends the pool call with that exit: the
strategy does not convert it into a result, remaining workers are aborted,
and no `fallback` task runs. A worker call aborted this way may still be
charged by the provider without being counted, as with the pool timeout.
Without a budget a winning result ends the pool at once, so an exit that
finishes in the same moment may be dropped.

### Examples

**Fact-checking pool with majority consensus:**

```forge
task FactChecker
  needs claim: Text
  gives Text
  do
    result = reason "Is this claim factually accurate? Yes or no, explain briefly: {claim}"
    when result.sure     -> give result
    when result.unsure   -> give "uncertain"
    else                 -> give "could not verify"

pool fact_checkers
  workers: FactChecker * 3
  strategy: majority
  timeout: 15s
```

Sending work:

```forge
verdict = fact_checkers.send("check", "The speed of light is 299,792 km/s")
say "Verdict: {verdict}"
```

**Game room pool with fallback:**

```forge
pool rooms
  workers: room_agent * 10
  strategy: fastest
  timeout: 30s
  fallback: lobby_handler
```

### Best Practices

1. **Use `majority` or `quorum` for correctness-critical decisions** -- multiple workers reduce hallucination risk
2. **Use `fastest` for latency-sensitive work** -- when any single result is acceptable
3. **Always set a timeout** -- prevent indefinite blocking when workers are slow
4. **Provide a fallback** -- graceful degradation when the pool cannot produce a result

---

## 12. Wardens

Wardens are supervision controllers that monitor agents and enforce failure recovery policies. They implement escalation ladders -- sequences of increasingly severe responses to repeated failures.

### Syntax

```
warden <name>
  manages [<agent1>, <agent2>]

  on <failure_type>: <response>, <scope>
    after <N>: <response>
    after <M>: <response>

  max_retries <N> per <duration> then escalate
```

### Components

| Component | Required | Description |
|-----------|----------|-------------|
| `warden <name>` | Yes | Declares a warden with a lowercase identifier |
| `manages [...]` | Yes | List of agent or task names this warden supervises |
| `on <failure>: <response>, <scope>` | No | Policy for a specific failure type |
| `after <N>: <response>` | No | Escalation step after N occurrences |
| `max_retries <N> per <duration> then escalate` | No | Terminal rate-limited retry cap |

### Failure Types

| Type | Description |
|------|-------------|
| `stuck` | Agent cannot make progress |
| `crash` | Agent encountered an unrecoverable error |
| `hallucination` | Agent produced output that failed validation |
| `contradiction` | Agent output contradicted a verified claim or prior state |
| `budget` | Agent exceeded its token or cost budget |
| `timeout` | Agent did not respond within the allowed time |

When one dispatch trips both the stuck and hallucination detectors, the warden
receives `Hallucination` then `Stuck`; if the first action replaces or nudges
the instance the second is dropped (`stale_signal_dropped`), otherwise both
policies are consulted. Under a warden with a declared `if stuck` body, the body runs first:
the warden receives the signals only after a successful body, a retiring body
sends nothing, and a failed or timed-out body is a single `Stuck` failure (never
`Crash` or `Hallucination`). When an agent finishes, a clean exit waits until
the signals it queued are handled; an error exit is handled at once, so its
queued signals become stale.

### Release and adopt

A warden acts on a name only while it manages that agent. `release` stops
managing the agent but leaves it running: its failure signals and exits are
ignored (a wrapped signal is traced as dropped like a stale one), `snapshot()`
and the supervision tree omit the released name, and scopes (`downstream`,
`all`) skip its running sibling.
Storage failures, inbox overflow, budget exhaustion, and `proc.exit` are
exempt: a released agent that hits any of them still stops the run. Shutdown
and terminal stops still stop a released agent that is running. `adopt` takes
a running agent back into supervision as the same instance; its signals act
again. A released name that is spawned later starts a fresh lineage.

Budget exhaustion is always terminal: regardless of the declared `on budget`
response (`restart`, `downgrade`, `nudge`, ...) or the absence of a policy, the
warden traces one `Escalate` action for the failing agent, stops the group, and
returns the typed budget error. See **Run Budget** under configuration.

`proc.exit(code)` is likewise terminal: whatever the declared policies say, the
warden stops the group without a failure signal, restart, escalation or warden
event and returns the exit; the run ends with `code`.

### Responses

Responses are ordered by severity. Escalation ladders must increase in severity:

| Response | Severity | Description |
|----------|----------|-------------|
| `nudge` | 1 (lowest) | Send a hint to the agent to try a different way; the instance stays running |
| `restart` | 2 | Restart the agent from its initial state |
| `replace` | 3 | Replace the agent with a fresh instance |
| `escalate` | 4 (highest) | Escalate to a higher-level supervisor or human |

A warden-supervised agent with no live instance is started by its warden when woken by `mode: wake`, correlation routing or a webhook. A retired instance wakes as attempt 1 with a fresh lineage and is an ordinary supervised agent afterwards. A wake-started instance also starts with a clean per-agent retry count and backoff streak, as after `release`, while the warden-wide `max_retries` window keeps counting. The wake is refused when the agent was escalated, while it waits for its restart (between stop and restart, including an ended instance whose end the warden has not handled), when `max_agents` is reached, or when the run has stopped. Under `forge serve` and built servers the warden stays after all its agents end until the server stops; under `forge run` it ends with its agents, so a later wake is refused as a stopped run.

### Nudge

A `nudge` on a running instance is a hint, not a restart: the instance
stays, with its memory and attempt number, and no backoff pause applies. Its
turn history starts from zero, so the next report needs a full window again.
The next `reason` prompt evaluated on that agent's own executor — including
one inside a task or flow stage the agent calls — starts with one fixed line
saying its recent turns repeated the same input and that it should try a
different way; the line is consumed by that one prompt. A pool worker runs
on its own executor and does not take the hint: its prompt is not prefixed,
and the hint stays for the agent's own next `reason`.
`classify`, `session` and `skill.*` calls do not consume it, and a hint no
model call consumes does no harm and does not pile up. The intervention is
traced as a `ward_action` with response `Nudge` and publishes no
`WardenRestarted`. With scope `downstream` or `all`, the running siblings
are hinted the same way. A `nudge` still counts for `after N` and
`max_retries` as before. If the instance has already ended, or its exit is
being handled (for example a crash), there is nothing to hint: the `nudge`
restarts, with the backoff pause below. Because the hint changes the prompt,
a recorded fixture run with a `nudge` replays only if the `nudge` happens
at the same place in the run.

### Restart backoff

A restart-like response (`downgrade`, `restart`, `replace`) pauses
between consecutive failures of the same agent: the first restart is
immediate, then the pause doubles from 100 ms up to 10 s. An instance that
runs for 10 s without a failure starts the streak from the beginning. The
agent is stopped at the failure and has no running instance during the pause
(the snapshot still lists it in `managed_agents` as supervised), so wakes are
refused as between stop and restart; the pause never delays a
stop, other agents, signals, or the counts for `after N` and `max_retries`,
which happen at the failure. Scope siblings are restarted together with the
failing agent after its pause, but only a sibling whose current instance is
the same instance that was running at the failure and is still running: one
that was escalated, released and adopted as a new instance, restarted by its
own policy, or already ended during the pause is left alone. `release`
cancels a restart still waiting out its pause, and a terminal error or stop
drops it at once. The
`WardenRestarted` event (and the replacement's `on start`) happens when the
restart happens, not when it is decided.

A warden policy or an agent's `warden_override` policy that answers with
`restart` or `replace` and has neither an `after N: escalate` step nor a
`max_retries` cap on the warden warns as `W091` — the restart may run
forever, which the backoff only slows. A warden policy that every managed
agent overrides for its failure type is not warned; each override is checked
in its place, and `max_retries` covers the overrides at run time too. The
warning is not an error: a server may want to restart forever.

### Scopes

| Scope | Description |
|-------|-------------|
| `self` | Apply the response only to the failing agent |
| `downstream` | Apply to the failing agent and its dependents |
| `all` | Apply to all agents managed by this warden |

### Escalation Ladders

The `after` clause defines progressive responses. Both the count and the severity must increase with each step:

```forge
on stuck: nudge, self
  after 3: restart
  after 5: escalate
```

This means: on first stuck, nudge the agent. After 3 stuck occurrences, restart it. After 5, escalate.

### Retry Cap

`max_retries <N> per <duration> then escalate` counts failures across the whole
warden group in the rolling window. The Nth failure in the window trips the cap
and is terminal: the warden traces one `Escalate` action for the failing agent,
and the system ends with a runtime error. When the cap trips, the system stops
everything the run started on the same 3-second deadline as any terminal error:
wardens, agents, detached children, wake-created agents, pool workers, flow
stages, timers and commands; work still inside a blocking call at the deadline
is reported on stderr as outstanding. In `forge run` that is a runtime-error
envelope with the output produced so far and the usage summary, and exit code
`1`; under `serve` the agent system terminates, its last supervision snapshot
keeps the tripped state, and the HTTP server keeps running. A later wake for an
agent of the terminated system is rejected instead of spawning. `max_retries 0`
allows no restart: the first failure trips the cap. The `after N: escalate`
ladder is separate and keeps its non-terminal behaviour.

### Observing warden actions

Wardens publish two reserved events on the system bus. Subscribe to them and
handle them with `on` like any other event. A program cannot declare, emit, or
correlate on either name (`E166`), and a handler may take only that event's
fields, with their exact types and no repeated name (`E167`); a subset in any
order is allowed.

**`WardenRestarted`** — published once per actual replacement, after the
replacement has subscribed:

| Field | Type | Meaning |
|-------|------|---------|
| `warden_name` | `Text` | Warden that performed the action |
| `agent_name` | `Text` | Agent declaration that was replaced |
| `instance_id` | `Text` | Replacement instance |
| `previous_instance_id` | `Text` | Instance it replaced |
| `attempt` | `Number` | Replacement's attempt number |
| `cause` | `Text` | Failure cause, or `scope` for a sibling restarted only by scope |
| `retry_count` | `Number` | Failure occurrences for that agent and cause, from 1; `0` for a scope restart |

**`WardenEscalated`** — published when the warden escalates; a non-terminal
ladder escalation carries `terminal: false`, and a budget or retry-cap stop
publishes `terminal: true`:

| Field | Type | Meaning |
|-------|------|---------|
| `warden_name` | `Text` | Warden that performed the action |
| `agent_name` | `Text` | Agent declaration that was escalated |
| `instance_id` | `Text` | Escalated instance |
| `attempt` | `Number` | Escalated instance's attempt number |
| `cause` | `Text` | Failure cause |
| `retry_count` | `Number` | Failure occurrences for that agent and cause, from 1 |
| `terminal` | `Bool` | `true` for the event sent just before the run stops |

Every field is always present. Only unknown identity fields default:
`instance_id` and `previous_instance_id` are `""` and `attempt` is `0`.
`terminal` always says whether this escalation stops the run. `cause` is
lowercase, matching the policy: `crash`, `stuck`, `timeout`, `hallucination`,
`contradiction`, `budget`, or `scope` for a sibling restarted only because of
the policy's scope (a scope restart has `retry_count: 0`).

```forge
agent coordinator
  subscribe WardenRestarted
  subscribe WardenEscalated
  on WardenRestarted(agent_name: Text, cause: Text, attempt: Number)
    say "restarted {agent_name} attempt {attempt} cause {cause}"
  on WardenEscalated(agent_name: Text, cause: Text, terminal: Bool)
    say "escalated {agent_name} cause {cause} terminal={terminal}"

agent worker
  on start
    say "working"

warden foreman
  manages [worker]
  on crash: restart, self
    after 2: escalate
  on stuck: nudge, self
  on hallucination: replace, downstream
  on contradiction: escalate, self
  on budget: downgrade, self
  on timeout: restart, self
  max_retries 10 per 60s then escalate
```

Limits:

- **Reserved names.** `WardenRestarted` and `WardenEscalated` are reserved:
  declaring, emitting, or correlating on either is `E166` (warden events do
  not wake suspended instances), and a handler parameter that is not a schema
  field, has the wrong type or repeats a field is `E167`.
- **A full inbox ends the run.** See "Delivery Order and Shutdown". Delivery
  is not durable.
- **No ordering promise with `on start`.** No order is guaranteed between a
  replacement's `on start` and `WardenRestarted`, so a handler that
  re-dispatches on `WardenRestarted` must not treat the replacement's repeated
  startup output as a second dispatch.
- **`terminal: true` is not the authority.** It is sent just before the run
  stops, so a handler may not run or finish. The run's typed error and exit
  code are the authority, never this event.
- **Not an intervention or a wake.** These are ordinary bus events: they do
  not wake suspended instances, and they are not counted as interventions
  (`warden_events` in the run summary counts `ward_action` interventions).

### Compiler Enforcement

The warden checker produces **errors** for:

| Error | Description |
|-------|-------------|
| Unknown managed name | A name in the `manages` list does not match any declared agent, warden, flow, or pool |
| Non-increasing `after` count | An `after` clause has a count less than or equal to the previous one |
| Non-increasing severity | An `after` clause has a response that is not more severe than the previous one |
| Duplicate supervised binding (`E093`) | A system binds the same agent more than once and a warden manages it; a warden supervises one instance per name, so bind the agent once or declare a second agent |

The warden checker produces **warnings** for:

| Warning | Description |
|---------|-------------|
| Incomplete failure coverage | The warden does not define policies for all six failure types |
| Unbounded restart (`W091`) | A warden or `warden_override` policy answers with `restart` or `replace` and has neither an `after N: escalate` step nor a `max_retries` cap on the warden; a warden policy every managed agent overrides for its failure type is not warned |

### Agent-Level Overrides

Agents can override their warden's policies using a `warden_override` block inside the agent declaration. The override takes precedence for the specified failure type:

```forge
agent classifier
  warden_override
    on stuck: replace, self

  on start
    say "ready"
```

`W091` checks an override like a warden policy, at the override; `max_retries`
on the warden still caps the restarts.

### Examples

**Basic warden with escalation ladder:**

```forge
agent bot
  on handle(msg: Text)
    say msg

warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart
    after 5: escalate
```

**Comprehensive warden with rate limiting:**

```forge
warden supervisor
  manages [bot]
  on stuck: nudge, self
    after 3: restart
    after 5: escalate
  on crash: restart, all
    after 3: escalate
  on hallucination: replace, downstream
  on budget: escalate, self
  on timeout: restart, self
    after 2: replace
  max_retries 10 per 60s then escalate
```

### Best Practices

1. **Cover all six failure types** -- the compiler warns about incomplete coverage for a reason
2. **Start with `nudge`** -- give agents a chance to self-correct before restarting or replacing
3. **Use `after` for progressive escalation** -- a single severe response on first failure is usually too aggressive
4. **Scope responses narrowly** -- prefer `self` over `all` unless the failure genuinely affects the entire group
5. **Pair wardens with agent stuck policies** -- the agent's `if stuck` block handles local recovery; the warden handles systemic failure

---

## 13. Contracts

Contracts define behavioral interfaces that agents or other implementations must satisfy. A contract declares a set of capabilities using `can` signatures.

### Syntax

```
contract <Name>
  can <method>(<param>: <Type>, ...) -> <ReturnType>
  can <method>(<param>: <Type>, ...) -> <ReturnType>
```

### Components

| Component | Description |
|-----------|-------------|
| `contract <Name>` | Declares a named contract interface |
| `can <method>(...)` | Declares a capability with typed parameters and return type |
| `-> <ReturnType>` | Required return type for each capability |

### Rules

- A contract must contain at least one `can` signature
- Each `can` signature requires an explicit return type after `->`
- Parameters follow the same `name: Type` syntax as task and pure function parameters
- Contracts do not contain implementation bodies -- they declare only the interface

### Example

```forge
contract GameRoom
  can join(player: Text) -> Text
  can move(player: Text, cell: Number) -> GameResult
```

This contract declares that any implementation of `GameRoom` must provide a `join` capability that accepts a `Text` parameter and returns `Text`, and a `move` capability that accepts a player name and cell number and returns a `GameResult`.

---

## 14. Systems

Systems are top-level composition units that wire named components together using the `use` block and the compose (`>>`) operator. A system declares which implementations to use and how data flows between them.

### Syntax

```
system <name>
  use
    <alias>: <implementation>
    <alias>: <implementation>
  <alias> >> <alias>
```

### Components

| Component | Description |
|-----------|-------------|
| `system <name>` | Declares a named system |
| `use` | Block that binds implementation names to local aliases |
| `<alias>: <impl>` | Maps a local name to a concrete implementation (agent, handler, etc.) |
| `<alias> >> <alias>` | Compose operator wiring data flow between components |

### Rules

- The `use` block is optional but typical -- it binds aliases to implementations
- Each binding in `use` is indented at level 2 (4 spaces) and follows `alias: implementation` format
- Compose expressions (`>>`) at level 1 (2 spaces) define the data flow topology between aliases
- A system may contain zero or more compose expressions

### Example

```forge
system tictactoe
  use
    game: room_agent
    lobby: lobby_handler
  game >> lobby
```

This system wires the `room_agent` implementation as `game` and `lobby_handler` as `lobby`, then declares that `game` feeds into `lobby` via the compose operator.

---

## 15. Endpoints

Endpoints are server-side entry points that expose functionality over a network boundary. They follow function-like syntax with parameters and an optional return type, and contain a body of statements.

### Syntax

```
endpoint <name>(<param>: <Type>, ...) -> <ReturnType>
  <statements at 2-space indent>
```

### Components

| Component | Description |
|-----------|-------------|
| `endpoint <name>` | Declares a named endpoint |
| `(<param>: <Type>)` | Parameter list (may be empty) |
| `-> <ReturnType>` | Optional return type |
| Body | One or more statements at level 1 (2-space indent) |

### Compiler Enforcement

Endpoints are restricted by the boundary system:

- Endpoints are **only allowed** in files with `#! boundary: server`
- Declaring an endpoint in a `shared` boundary (the default) or a `client` boundary produces a compile error

### Example

```forge
#! boundary: server

endpoint login(user: Text, pass: Text) -> Text
  give "ok"
```

---

## 16. Boundary Directives

Boundary directives declare which execution context a file belongs to: `server`, `client`, or `shared`. This controls which constructs are allowed and which cross-file references are valid.

### Syntax

```
#! boundary: <kind>
```

Where `<kind>` is one of: `server`, `client`, `shared`.

The boundary directive must appear on the first line of the file, before any other declarations.

### Rules

| Rule | Description |
|------|-------------|
| Default boundary | Files without a directive are `shared` |
| `endpoint` restriction | Only allowed in `server` boundary |
| Server-client isolation | Server code cannot reference client symbols |
| Client-server isolation | Client code cannot reference server symbols |
| Shared access | Both `server` and `client` code may reference `shared` symbols |
| Serializable types in shared | Shared boundary must not contain agent, pool, or flow references -- only serializable types |

### Cross-Boundary Reference Rules

```
server.forge  -->  shared.forge   OK
client.forge  -->  shared.forge   OK
server.forge  -->  client.forge   COMPILE ERROR
client.forge  -->  server.forge   COMPILE ERROR
shared.forge  -->  shared.forge   OK
```

### Examples

**Shared boundary** (default -- no directive needed, or explicit):

```forge
#! boundary: shared

pure is_api_key
  needs line: Text
  gives Bool
  do
    if line.contains("sk-ant-")
      give true
    give false
```

**Server boundary:**

```forge
#! boundary: server

event PlayerJoined
  player: Text
  room: Text

agent room_agent
  lifecycle: GamePhase
  memory
    board: Text[9]
  ...
```

---

## 17. Uncertain Value Handling (Principle I: Honesty)

FORGE enforces **taint tracking** on LLM oracle outputs to guarantee that uncertain values are never silently trusted. This is a core language invariant derived from Principle I (Honesty): the system must never present an LLM guess as a known fact.

### Taint Rules

| Rule | Description |
|------|-------------|
| Oracle expressions produce taint | `reason`, `classify`, `search`, `recall`, `knowledge.query`, `knowledge.list`, `knowledge.open`, `exec`, `command`, `session`, and `command.*`/`session.*` methods return tainted (uncertain) values |
| Taint blocks `give` | A tainted value **cannot** be passed directly to `give` -- this is a compile error |
| Clearing taint | The value must be dispatched through `when` or `match` before it can be used in `give` |
| Taint propagates through assignment | Assigning a tainted value to a new variable with a plain name (also parenthesised) keeps it tainted and puts both names in one group of names known to hold the same value; confidence dispatch on any name in the group clears the whole group |
| Taint propagates through field access | Accessing a field on a tainted value remains tainted |
| Taint propagates through indexing and loop bindings | Indexing a tainted list keeps the element tainted, including further field access (`r[0]`, `r[0].id`); a `for` binding over an uncertain iterable (name, field, index, or direct oracle call) is tainted on its own, not joined with the list, and is clean when the iterable is dispatched first; the binding does not leak past the loop, and a shadowed outer name has its pre-loop state after the loop |
| Reassignment clears taint | Reassigning a variable to a non-oracle expression clears its taint; a plain copy of an uncertain name (`b = a`) is not such a reassignment and joins the source's group instead |

`knowledge.supersede` is a knowledge write effect, not an oracle: it returns the current id as exact `Text` and adds no taint.

Accepted limits: after a branch or loop, a value counts as checked only if it was checked on every path, and a loop may run zero times: `for item in [1]` with the check inside, or checks under `if c` and `if not c`, need one check outside. Two names count as the same value only if they are so on every path.

### Compiler Enforcement

The uncertain checker rejects any code path where a tainted value reaches `give` without passing through `when` or `match`. The compile error message contains: `unhandled uncertain`.

The rule applies in every statement body: task `do` and `if fails`, flow stages, agent handlers and `if stuck`, endpoints, and `fn main`. Parameters are certain values from outside. `if stuck` sees the environment of the handler that just gave or ended, not one that retired.

### Deterministic Gate (E150)

`command` / `exec` results carry a second, stricter taint: they are **unchecked** until the body dispatches them. An unchecked result may not reach `give` (including its `with key: value` metadata), the expression of an `is`-bodied task, an `on fail: give` expression, an `emit` argument (including a session hook's `emit`), a `memory` assignment value or index, a `reason` prompt, a `classify` input, an argument of a task/function/flow call (including `_pipe`), a `spawn` alias or expression-valued option, or leave a flow stage with pending bindings -- that is error **E150**. The rule exists because a failed command must never be reinterpreted as success by an oracle verdict (#431).

The checker tracks two independent pieces per value: `pending`, the set of unchecked result tokens, and `direct`, the token of a direct syntactic binding. Tokens are `Current(site)` for a result produced by this execution path and `Historical(site)` for a result carried around a loop back-edge; a site is the foreground `command` / `exec` expression's source span. Every foreground `command` / `exec` node creates a `Current(site)` token wherever it appears. Only `name = <command or exec expression>` (parentheses stripped) gives `name.direct = Current(site)`; every other binding -- aliases, fields, templates, loop variables, pattern names, `_pipe`, and the spawn result -- copies `pending` and sets `direct` to `None`.

Bindings use one flat map of visible names. A binding whose name already exists outside a loop iteration, match arm or pipe stage overwrites it and the overwrite survives, matching the runtime. A name that was new inside one of those scopes is removed by the runtime at scope exit, but the checker keeps its last abstract value; this is a sound over-approximation because reading the name before it is rebound is already a runtime error, and rebinding replaces the kept value. Paths on which a loop body or match arm did not run use the state from before the construct.

Only these forms are gates, and only when the subject is a name whose value has `direct = Some(t)` with `t` a `Current` token:

- `if x.success`, `if not x.success`, or either parenthesised;
- `x.success == <bool literal>` (either operand order);
- `x.exit_code == <number literal>` or `x.exit_code != <number literal>` (either operand order);
- `match x.success` or `match x.exit_code`;
- `when x.sure` / `.unsure` / `.unreliable` / `.conflicted` (including the threshold form) for a direct `command` or `exec` binding;
- the pipe form `x >> _pipe.success` / `x >> _pipe.exit_code` with the same wrappers.

`.success` / `.exit_code` gates require a foreground `command` record; `exec` returns `Text` and is gated only by confidence dispatch. A background `command ... background true` handle is exempt from E150. There is **no** gate from `and` / `or` boolean combinations, `try`/`or`, templates, calls, aliases, a value with `direct = None`, a `Historical` token, or a `requires` condition.

| Gate form | Direct `command` | Direct `exec` |
|---|---|---|
| `if` / `else if` `.success` / `.exit_code` forms | clears | not a gate (#507) |
| `match` `.success` / `.exit_code` | clears | not a gate (#507) |
| `when` confidence dispatch | clears | clears |
| pipe `x >> _pipe.success` / `.exit_code` | clears | not a gate |

A gate evaluates its condition (checking nested sinks), then removes the gated token from `pending` in every value in the state, leaves `direct` untouched, and continues to all successors. In `if` / `else if` and `when`, clauses are evaluated in order on the false path of the previous clause, so a later clause's gate applies to its own branch and everything after it, never to an earlier branch. A `match` gate applies to the subject once before the arms, including the no-match path. A gate inside a branch applies only to that branch before the join.

`give` ends the path, so a returned path does not enter later joins. An `if` or `when` without `else` has an implicit fall-through path. A `match` has a no-match path equal to the state after the subject unless an arm is a wildcard `_` or a bare binding pattern. Joining paths unions `pending`; `direct` is `Some(t)` only when every incoming path has exactly `Some(t)` (a literal, a missing name, or a different token gives `None`), while a name missing on one path keeps the other path's `pending`.

A `for` loop evaluates its iterable once and assigns the loop variable the iterable's `pending` with `direct = None`. The loop head is the join of the state before the loop and the back-edge state. Before joining a back-edge, every `Current(site)` whose site lies inside the loop body becomes `Historical(site)` in every `pending`, and `direct` is cleared wherever it was that token; `Historical` tokens are never removed by any gate. The loop runs to a stable head, suppresses diagnostics during the fixed-point walks, and emits diagnostics only from the walk over the stable head; after the loop the state is the join of the zero-iteration state and the promoted back-edge state.

A `>>` pipe evaluates stages left to right, assigns `_pipe` (persisting in the flat map) the preceding stage's value before each stage after the first, and returns the last stage's value. `try a or b` evaluates `a`, evaluates `b` against the join of the state before `a`, every intermediate binding update made while evaluating `a`, and the state after `a`, and unions their pending tokens. Opaque results (`Call`, `Reason`, `Classify`, `Search`, `Recall`, `knowledge.query`, `knowledge.list`, `knowledge.open`, `knowledge.supersede`, `Session`, `Find`, and command/session methods) return an empty value but every child expression is still evaluated for sinks. Field access, indexing, templates, constructors, arrays, binary/unary operations and parentheses propagate pending tokens.

The roots checked are tasks (`do`, `is` and `if_fails`), pure functions, `fn main`, endpoints, flow stages, agent handlers and `if stuck` bodies. Parameters start with empty values. At the end of a flow stage, the names the stage binds at its top level (including inside `if`/`when`, but not inside `for` bodies or `match` arms) are sinks if their flat-map value has non-empty pending, because stages export those bindings. For a handler, each `requires` condition is evaluated in order for nested sinks with no gate credit, its `on fail: give <expr>` policy is a sink, and then the body is checked.

The diagnostic names the origin by line and column and, when it has one, the bound variable: ``command result 'x' (line 4, column 9) used before checking 'x.success'``. A `Historical` token adds `from an earlier loop iteration`. Help for a direct `command` origin says ``check x.success right after the command runs``; for `exec` it names confidence dispatch with `when x.sure`; for a `Historical` token it says ``check each result in the iteration that produces it``. The checker never suggests `.success` on a name that is not the direct binding.

```forge
task accept_tests
  gives Text
  do
    tests = command ["cargo", "test"] timeout 10m
    if tests.success
      give tests.stdout
    else
      give "tests failed: {tests.stderr}"
```

`if x.success` also clears the `uncertain` taint above, so command output under a deterministic gate needs no extra `when x.sure`; `match` on `.success` / `.exit_code` of the direct foreground `command` binding (the field itself, also parenthesised) clears it the same way. Reading `.success` / `.exit_code` on an `exec` binding, a background handle, or an alias is not a gate in either checker; only confidence dispatch clears those. `say` of an unchecked result is allowed -- it is not a decision, and neither are local computation, the subject of a recognised gate, `search` / `recall` / `knowledge.query` / `knowledge.list` / `knowledge.open` / `knowledge.supersede` / `session` prompt or argument text, `learn`, `forward`, timer contexts, `find`, `retire`, callee summaries, or memory provenance.

Limitations of the static rule:

- Propagation is coarse: field-sensitive collection analysis, callee summaries and memory provenance are not tracked, so passing an unchecked value into a task flags the call site but the task's own body is not analysed against that caller's origin.
- Only `reason` / `classify` prompts and arguments are gated; `search` / `recall` / `knowledge.query` / `knowledge.list` / `knowledge.open` / `knowledge.supersede` / `session` prompts and arguments are not.
- `transition` statements take no value, so they are never flagged.
- `command ... background true` handles are exempt from E150 (they are inspected through `command.status`); `when h.sure` on that status is now equivalent to a success check, because background confidence follows the process outcome (#507).
- A name newly introduced inside a loop iteration, match arm or pipe stage is kept by the checker after that scope even though the runtime removes it; reading it there is only flagged if the runtime would already fail with an undefined variable.

### Correct Pattern: Taint Cleared via `when`

The `when` construct dispatches on confidence levels, forcing the programmer to explicitly handle the uncertain nature of the oracle result:

```forge
task analyze
  needs text: Text
  gives Text
  do
    result = reason "analyze {text}"
    when result.sure -> give result
    when result.unsure -> give "uncertain"
    else -> give "unknown"
```

This compiles successfully because every path through `when` explicitly acknowledges the confidence level before reaching `give`.

### Incorrect Pattern: Tainted Value Given Directly

```forge
task bad_analyze
  needs text: Text
  gives Text
  do
    result = reason "analyze {text}"
    give result
```

This produces: **compile error -- unhandled uncertain value**. The variable `result` carries taint from `reason` and has not been dispatched through `when` or `match`.

### Incorrect Pattern: Inline Oracle in `give`

```forge
task also_bad
  needs text: Text
  gives Text
  do
    give reason "analyze {text}"
```

This also produces a compile error. The oracle result flows directly into `give` with no confidence dispatch.

### Incorrect Pattern: Taint Survives Reassignment

```forge
task still_bad
  needs text: Text
  gives Text
  do
    result = reason "analyze {text}"
    copy = result
    give copy
```

This produces a compile error. Assigning a tainted value to another variable does not clear the taint -- `copy` inherits the taint from `result`.

### Correct Pattern: Taint Cleared via `match`

```forge
task classify_text
  needs text: Text
  gives Text
  do
    result = classify text into ["Positive", "Negative", "Neutral"]
    match result
      Positive -> give "positive"
      Negative -> give "negative"
      _ -> give "neutral"
```

The `match` construct forces structural dispatch, which clears the taint on each branch. The labels are capitalised because tag patterns compare exact text (see "Resolution Checks" below).

### Design Rationale

Without this enforcement, an LLM hallucination could propagate silently through a program and be returned as authoritative output. By requiring explicit confidence dispatch, FORGE guarantees that every oracle result is acknowledged as uncertain before it can influence program output. This is a compile-time guarantee, not a runtime check.

### Resolution Checks (E160–E164, E168, E175–E176)

Dispatching on a name that cannot exist is the same silent-failure class: the code reads as if it works and never does. The resolution checker (`src/checker/resolution_checker.rs`) rejects the shapes below.

| Code | Rule |
|------|------|
| `E160` | A plain call target that resolves to nothing: not a declared `task`/`pure`/`flow`/`pool`, not a runtime builtin (`winning_lines`) and not an uppercase type-constructor name. `fn main` is the program entry point, not a call target — `main()` is an `E160` |
| `E161` | A constructor pattern that can never match the scrutinee, **when the scrutinee's value set is statically known** |
| `E162` | The same, but the pattern differs from a known tag only in case — emitted instead of `E161` |
| `E163` | Raw interpolation `{!expr}`, removed in v0.3 with the `Html` type (see "Templates"). Checked in every expression slot, including declaration-level ones such as `schedule` prompts, `knowledge store`, `subscribe ... where` and `requires` |
| `E164` | The `Html` type name, removed in v0.3 with the `Html` type. `Html` parses as a custom type name, so it is rejected by name in every type slot of a declaration — `needs`/`gives` (including `flow`), params, payloads, fields, contract returns and arrays |
| `E168` | A plain name read where no parameter, binding, loop variable, pattern binding, `_pipe`, memory/lifecycle/state name, known event field, pool or runtime namespace can have bound it on any path first. In a task's `if fails` block only the task's parameters and names bound inside the block are in scope; a name bound in the body is reported with a help saying the body may fail before binding it. Reported once per name per body, with the closest in-scope name or runtime namespace within edit distance 2 as a suggestion |
| `E175` | A call to a declared `task`, `pure` or `flow` whose arguments do not bind to its `needs` parameters: an unknown label, a parameter given twice, a positional argument after a labeled one, a missing argument or too many arguments. Reported once per fault; the message names the callee and the parameter |
| `E176` | A call argument whose inferred type is certain and cannot be the parameter's declared type. The message names the callee, parameter, argument type and declared type. An argument of unknown type is accepted, array sizes are ignored, and the runtime does not check types at call sites |

The scrutinee's value set is known in exactly three cases: it is bound from `classify ... into [labels]` (the value set is the labels), it is bound from a call to a `pure`/`task` whose every `give` is a Text literal, or it is bound from a call to a declared type name (the value set is that record's `_type`). Anything else — a parameter, an oracle result, a field — is not flagged, so legitimate tag matching keeps working.

Patterns naming a declared or built-in type are never flagged, and neither are `_` or bindings. `E160` suggests the closest declared name within edit distance 2; `E168` suggests the closest name in scope or runtime namespace within edit distance 2.

`E175` and `E176` apply to calls whose target is a declared `task`, `pure` or
`flow` — not type constructors, pools, skills or built-ins. Binding is shared
between the checker and the runtime (`bind_call_args` in `src/ast.rs`):
positional arguments fill the declared `needs` parameters in order and must
precede labeled arguments; labeled arguments bind by parameter name; every
argument is evaluated in source order before binding. When binding succeeds and
an argument's certain type differs from the parameter's declared type, `E176`
is reported on the argument value. A value whose type is unknown (for example a
`_pipe` value) or a parameter whose type is unknown is accepted.

For `E168` the runtime is the reference for what is in scope: parameters, bindings, loop variables, pattern bindings, `_pipe`, memory, lifecycle and state names, event fields, event-bus `argN` (`arg0`, `arg1`, ...), pool `arg_N` (`arg_0`, `arg_1`, ...) and runtime namespaces. The check accepts both forms in every handler where one can occur (`arg_N` in every handler, `argN` in event handlers but not `on start` or timer `.expired` handlers) and does not follow which way an event arrives. A name bound on only one branch, or in an earlier loop pass, is not reported. An assignment reads its right side before binding its left, so `x = x + 1` reports the right-hand `x`. A name that is not declared is also reported inside `try ... or`, although the run would use the fallback. A declared event's fields are known only when no webhook emits the event and every `emit` statement or session hook of it uses declared labels only; names are not reported in a handler or `subscribe ... where` filter whose event payload is unknown, including any declared event in a composed source (a `#! boundary:` directive or an `import`), because a sibling may emit more fields. Reserved warden events, a declared `ApprovalResponse` (whose approval webhook delivers `request_id`, `approved` and `comment`; an `emit` carries only what it writes), a schedule's `prompt`, lifecycle `start` and timer `.expired` events keep their known fields. If an agent's `lifecycle` `states` block is not declared here, names are not reported in its handlers, `requires` or stuck policy, because `lifecycle` and the state names are not bound until that block is visible (for example in a merged check). `clock.now()` and `time.now()` are not built-ins and are reported. Not reported, because whether the name is bound depends on the path the program takes, are a timer `context` when the timer was started without one and a declared event field that an `emit` leaves out. Unknown namespace members, methods and properties are `E173` (below), not `E168`.

`forge check` only sees the files it is handed, so a call or name that looks undeclared may live in a sibling source of the same project (a `forge.project.toml` `sources` entry). When the file imports a package or carries a boundary directive — or, for `E160`, when no close name is found at all — the help adds: *if it is declared in another file of this project, check the files together: `forge check --merge <files>` or `forge check --manifest forge.project.toml`*. A merged check sees every source, so a boundary directive in one file does not hide its declared event fields from a sibling.

```forge
task route
  needs message: Text
  gives Text
  do
    result = classify message into ["Buy", "Support"]
    match result
      Buy -> give "sales"
      Support -> give "helpdesk"
      _ -> give "triage"
```

Renaming `Buy` to `BUY` here is an `E162` (``pattern `BUY` never matches `"Buy"` — tag patterns compare exact text``), and adding an undeclared `Refund -> ...` arm is an `E161`. A lowercase pattern (`buy`) is a *binding*, not a tag — it matches everything — which is why the case-mismatch help points at the `classify` label rather than at a lowercase pattern that would parse as a binding.

**Limitation:** `classify` returns the model's text. The checker treats the declared label list as the value set, so a program whose model answers off-list is still a runtime honesty problem, not a compile-time one.

### Emit Checks (E165–E167, E169)

`emit` publishes to the system event bus, which only exists inside an agent handler or an endpoint. An `emit` statement in `fn main` — including one nested in an `if`/`else`, `for`, `when` or `match` body, and a session's `on progress -> emit` / `on complete -> emit` hook — is dead on arrival, so `forge check` rejects it instead of letting `forge run` fail with `emit outside agent`.

| Code | Rule |
|------|------|
| `E165` | `emit` in `fn main`: there is no event bus there. Emit from an agent's `on` handler or from an endpoint. A `task` or `flow` is never flagged — a task called from an agent handler emits correctly at runtime |
| `E166` | A reserved warden event name, `WardenRestarted` or `WardenEscalated`, declared or emitted by the program. The runtime publishes them; subscribe to them and handle them with `on` |
| `E167` | A handler for a reserved warden event uses an unknown field, the wrong field type or a repeated field. Fields must be a subset of the event schema with exact types and no duplicates |
| `E169` | A handler for a declared `event` has a parameter that the event does not declare, or that has another type; repeated parameters are also reported. One error per parameter, on the parameter's span; the help lists the event's fields and says to declare the field in `event X` or remove the parameter. A subset in any order stays valid. The `event` declaration is the contract: fields that only arrive (webhook body, an undeclared `emit` label, extra inbound `correlate` fields, `forge send`) stay errors unless declared, while runtime-added `prompt: Text` for a spawn schedule, `request_id: Text`/`approved: Bool`/`comment: Text` for a declared `ApprovalResponse`, and `argN`/`arg_N` are allowed. A pool or dispatch handler is checked when its name is a declared event; handlers whose event name is not declared (`start`, timer `.expired`, undeclared pool and dispatch names) are not checked. Reserved warden events stay `E167` only |

```forge
event Kickoff
  topic: Text

agent starter
  on request(topic: Text)
    emit Kickoff(topic: topic)
```

### Duplicate Checks (E170)

The rules `compose::merge_programs` applies across files also hold inside one file: at most one `fn main`, at most one `system`, and no repeated top-level name (`task`, `pure`, `flow`, `agent`, `pool`, `event`, `states`, `type`, `endpoint`, `contract`, `warden`, `system`). `forge check` reports one `E170` per later declaration, on its name (or the `fn main` header), naming the kind and the line of the first declaration. Every later duplicate is reported, so three declarations of one name give two errors; a different kind with the same name is also a duplicate, as the merge already refuses it. Declarations in nested scopes — handler parameters, record fields, flow stages — are not top-level names and are not affected.

| Code | Rule |
|------|------|
| `E170` | A top-level declaration repeats a name already declared in the same file, or a second `system`/`fn main` appears. Reported on the later declaration's name span (`fn main`: its header), with the first declaration's kind and line; three equal declarations give two errors |

### Give Checks (E171)

`give` must match the declared type where the value's type is certain:
for example literals, templates, comparisons, arithmetic, array literals,
record constructors, `needs` parameters, calls with a declared type, and
names certain on every path. Anything else is not reported, including
unknown values, loop-assigned names, stage `needs`, `_pipe`, `winning_lines`,
type-dot access, fan-out, glob access and division. A task's `if fails` block
is checked against `gives` like its body. In a flow only the last stages'
`give`s are checked; names used as values (`Draw`), undeclared type names and
declarations with a built-in type that has no value of its own are not
reported. The runtime never checks `give`; a declaration without a return
type and agent handlers are not checked.

| Code | Rule |
|------|------|
| `E171` | A `give` whose type is certain and cannot be the declared type: literals, templates, comparisons/boolean operators, arithmetic, array literals of a certain element type, constructors, `needs` parameters, calls with a declared type, and names certain on every path. Anything else is not reported; there is no run-time check |

```forge
pure f
  gives Text
  do
    give 42
```

is an `E171` (`` `give` value of type `Number` does not match declared type `Text` ``); `give "42"` is not.

### Built-in and Method Checks (E173)

An unknown call or member of a built-in namespace, or an unknown method or
property of a value, is `E173`. Built-in namespaces and their callable members:
`text` (`to_number`, `replace`, `short_id`), `data` (`store`, `get`, `list`,
`delete`, `embed`, `search`), `knowledge` (`query`, `list`, `open`,
`supersede`), `file` (`read`, `write`), `json` (`parse`), `toml` (`parse`),
`web` (`fetch`, `post`), `env` (`get`), `proc` (`exit`), `command` (`status`,
`output`, `cancel`), `session` (`status`), `llm` (`reason` and `classify` are
language forms, not method calls) and `skill` (methods resolved from the
project manifest, so any member is accepted). `web.search` is not a method:
it is the `use` capability that the `search "..."` expression requires.

Value methods are `len()`, `count()`, `contains(x)`, `any(x)`, `none(x)`,
`all_same()`, `first()`, `lower()`, `upper()`, `trim()`, `split(sep)` and
`join(sep)`; properties are `.len`, `.length`, `.count`, `.first` and
`.all_same`. The checker and runtime share one table
(`src/builtins.rs`), so a name known to one side is known to the other.

| Code | Rule |
|------|------|
| `E173` | A method or property that no built-in type, record field, event field, pool, agent, skill or memory can have is unknown. A value of a known type only accepts that type's members; a value whose type is not known is not rejected when the name exists on some type. A namespace member wins over a local value with the same name (`text.to_number(text, 0)` with a local `text` is the built-in); a name the namespace does not have uses the local value's method or property (`text.lower()` on a local `text`), and is `E173` only when neither exists. The message names the whole call (``unknown function `text.length` ``, ``unknown method `t.to_lower()` ``) and the help names the closest member, plus the receiver form when the name is a value method or property (``use `t.length` ``, ``use `t.lower()` ``) |

`forge check` rejects `text.length(t)` (help: ``use `t.length` ``),
`text.lower(t)` (``use `t.lower()` ``), `knowledge.nonsense("a")`,
`t.nonsense()` and `t.to_lower()`; a local `text = "Ab"` still gives
`text.lower()` and `text.length`, while `text.to_number(text, 0)` is the
built-in function.

---

## 18. Command, Exec, and Process Handles

FORGE has two process-execution surfaces:

- `exec` is the older direct CLI primitive. It executes a shell command and returns `uncertain<Text>`.
- `command` is the structured process primitive. It returns a record with `stdout`, `stderr`, `exit_code`, and `success`, or a background handle when `background true` is used.

Both are side-effecting runtime operations. They are allowed in `task` bodies and agent handlers, rejected inside `pure`, and must be handled through confidence-aware control flow before being returned with `give`.

### Exec

```forge
task git_status_summary
  gives Text
  do
    result = exec "git status --short"
    when result.sure -> give result
    when result.unsure -> give "status uncertain: {result}"
    else -> give "could not read status"
```

### Command

`command` accepts either a shell string or a structured argv array. Prefer the array form when interpolating user or model-provided values.

```forge
task run_tests
  gives Text
  do
    result = command ["cargo", "test"] timeout 10m
    when result.sure -> give result.stdout
    when result.unsure -> give result.stderr
    else -> give "test command failed"
```

Supported modifiers:

| Modifier | Example |
|----------|---------|
| Working directory | `command ["cargo", "test"] in "crates/core"` |
| Timeout | `command "npm test" timeout 2m` |
| Environment | `command "cargo test" env { RUST_LOG: "debug" }` |
| Background execution | `command "cargo watch -x test" background true` |

Background commands return a handle. Use the imperative command methods to inspect or cancel it:

```forge
task watch_once
  gives Text
  do
    handle = command "cargo watch -x test" background true
    status = command.status(handle)
    output = command.output(handle)
    command.cancel(handle)
    when output.sure -> give output.stdout
    else -> give "no output"
```

Background `status()` and `output()` confidence follow the process outcome, like foreground `command`, at both record and field level: 0.9 when the process completed successfully, 0.3 when it failed, was cancelled or timed out, and 0.5 while it is still running. A background `command` still running when `fn main` completes is ended with the run, which waits for its cleanup (worktree removal, command reaping) inside the one bounded wait described in section 6.

A background command's terminal status (`completed`, `cancelled` or `timed_out`) is published only after its output readers have drained within the 200 ms bound and stopped, so once `command.status(handle)` leaves `running`, `command.output(handle)` is final; on a natural exit a grandchild that keeps the pipes open cannot keep the readers alive past the bound, and what it writes later is not captured.

When a run stops, `command` and `exec` are killed with their process group on Unix; see **Process groups** under Run Budget in §6.

### Deterministic Gate (E150)

A command result is **unchecked** until the body dispatches it. Using `result.stdout` / `result.stderr` in `give` (including its `with key: value` metadata), in an `is` task body, in an `on fail: give`, in an `emit` argument, in a `memory` assignment or index, in a `reason` / `classify` prompt, or as a task/function/flow argument before the body gates the direct result is error **E150**: ``command result 'result' (line 4, column 9) used before checking 'result.success'``. Pending tokens follow fields, templates, constructors, collections, pipe `_pipe`, loop bindings and match patterns; `Historical` tokens produced in earlier loop iterations are never cleared by a gate and are reported as `from an earlier loop iteration`. The rule makes the #431 failure mode impossible -- an oracle verdict cannot reinterpret a failed command as success.

The fallback of `try ... or` is checked against every state the first operand can fail in, including intermediate binding updates made while it evaluates.

```forge
task run_tests
  gives Text
  do
    result = command ["cargo", "test"] timeout 10m
    if result.success
      give result.stdout
    else
      give "tests failed: {result.stderr}"
```

`if result.success` counts for both branches and for every statement after the `if`, and it also satisfies the `uncertain` gate on the same variable, so `give result.stdout` needs no extra `when result.sure`. The same token follows aliases of the result (`out = result.stdout`), so gating `result` clears `out` too, but an alias of the whole result is not itself a gate (`r2 = r; if r2.success` clears nothing), a name that may hold several results has `direct = None`, a template containing the command output never gates, and `requires` conditions give no gate credit. Passing an unchecked value as an argument to a task, function or flow call is E150 at the call site; the same rule applies to `spawn` options and alias expressions, and `say` of an unchecked value stays allowed. At the end of a flow stage, the names the stage binds at its top level (not names nested only in `for` bodies or `match` arms) are sinks when their flat-map value has non-empty pending, because stages export those bindings.

An unchecked `command` or `exec` result must be gated before it is piped into an oracle prompt; `exec "ls -la" >> reason "...{_pipe}"` is E150 until the `exec` result is gated:

```forge
output = exec "ls -la"
when output.sure -> give output >> reason "List the file count from: {_pipe}"
```

The field gate is only valid on a foreground `command` record, because only that value has `.success` / `.exit_code`; `if x.success` / `if not x.success` / parenthesised forms, `x.success == <bool literal>`, `x.exit_code == <number literal>` / `!= <number literal>` in either operand order, `match x.success` / `match x.exit_code`, confidence dispatch for a direct `command` or `exec` binding, and the pipe wrappers `x >> _pipe.success` / `x >> _pipe.exit_code` are the only gates. Boolean combinations (`and` / `or`), `try`/`or`, templates, calls, aliases, non-direct values and `requires` conditions never gate.

- `exec` returns `Text`, so `if x.exit_code != 0` on an `exec` binding is a runtime type error and is **not** a gate -- `when x.sure -> ...` is the supported dispatch for `exec`, and the checker reports the binding as unchecked (#507).
- A `command ... background true` handle has no such fields either; inspect it with `command.status(handle)` (also #507).
- Bindings use one flat map: loop variables, match pattern names and `_pipe` survive after their scope, and a new name kept by the checker is sound because the runtime would already reject reading it.
- `give` ends a path, so it does not enter later joins; `if` / `when` without `else` fall through, and a `match` has a no-match path unless covered by `_` or a bare binding arm.

See §17 for the full domain, gate table, sink list and limitations of the static rule.

---

## 19. Sessions, AgentResult, and Verification Metadata

`session` starts or resumes a long-running external agent session through a configured adapter. It supports Claude Code, Codex, generic CLI adapters, and project-local adapter configuration.

### Syntax

```forge
task review_patch
  gives AgentResult
  do
    result = try session "code-review" agent "claude" prompt "Review this patch for bugs" tools ["Read", "Grep"] timeout 5m budget 0.50 gives AgentResult or AgentResult(plan: "review failed", confidence: 0.0)
    when result.sure -> give result
    when result.unsure -> give result
    else -> give AgentResult(plan: "review failed", confidence: 0.0)
```

Supported modifiers:

| Modifier | Purpose |
|----------|---------|
| `agent "name"` | Selects an adapter by name |
| `prompt "text"` | Supplies the agent prompt |
| `tools [...]` | Requests adapter-specific tools |
| `timeout 5m` | Bounds runtime |
| `budget 0.50` | Bounds spend |
| `gives AgentResult` | Requests the typed agent result contract |
| `on progress -> emit Event(...)` | Emits progress events |
| `on complete -> emit Event(...)` | Emits completion events |
| `isolate worktree "branch-name"` | Runs the session in an isolated git worktree |

An isolated worktree is created before the session starts, as one operation:
nothing starts in it before creation is complete, and a session stopped while
the worktree is being created gets the finished worktree removed again. The
session holds it until it ends and the session expression, including its
hooks, is done; the last holder closes it, waits until no member of a process
group started in it is left, up to the stop limit, and removes it (see Spawn
and Find for the worktree lifecycle). A removal that fails is reported with
the path and never counts as done. A failed hook or a dropped expression
therefore waits for the session. A session without its own `isolate` holds
the caller's worktree instead, and the last holder removes that worktree too.
The worktree of a session that is still live when the program ends stays,
also when it inherited the worktree from an agent, with its stored state still
`running`; a session with an accepted stop is stored `cancelled` and gives up
its lease, and the last holder removes the worktree. A worktree that a process
group still holds at the stop limit stays too. Known limit: a process that
moves itself into another session or process group is not recognised as
holding the worktree.

Without `gives AgentResult`, a `session` expression is `Text`: its text is the
result's `plan` field, or `patch_summary` when `plan` is missing or empty; when
both are missing or empty, an `AgentResult` record yields empty text and any
other record yields its formatted fields. The confidence of the whole result is
kept, and `gives AgentResult` keeps returning the typed `AgentResult`.

### Hooks

```forge
event ReviewUpdate
  payload: Text

event ReviewDone
  payload: Text

task run_review
  gives Text
  do
    result = try session "code-review" agent "codex" prompt "Review src/runtime for bugs" on progress -> emit ReviewUpdate(it) on complete -> emit ReviewDone(it) or "review failed"
    when result.sure -> give result
    else -> give "review failed"
```

### Session Methods

`session.status(id)` returns a record with `status`, `cost_usd`, `started_at`, `updated_at`, and `error`. Session method results are uncertain and must be handled before `give`.

### Session States and Stops

A session goes through `starting`, `running` and `completing`, and ends in `done`, `failed` or `cancelled`. A terminal state is published only after the agent process has ended; while a kill has not succeeded the session stays live, its error names the failure, and a later `cancel` retries the kill.

A stop is accepted once per session and the first reason wins:

- A cancel asks the adapter to stop (on Unix, SIGINT to the session's process group), waits `cancel_timeout_secs` (default 5) for a graceful end, then forces the kill (SIGKILL to the process group on Unix); a valid result that is delivered and verified during the grace period still ends the session `done` with its output and `on complete`; a failure or closed event stream after a cancel ends it `cancelled` with the error. After escalation every completion ends `cancelled`.
- A timeout (`timeout`) or budget stop ends the session `cancelled` with its reason (`session timed out after Ns` or the budget error), with no output and no `on complete`, even when the agent reports success. The process stop follows the cancel rule above: SIGINT to the session's process group, up to `cancel_timeout_secs` grace, then group SIGKILL. A session whose final cost reaches the run budget, or exceeds its own budget, ends `failed` (not `cancelled`) with the budget error; after an accepted `cancel` the cancel rule above applies instead, and the cost still counts. The session's own timeout or own budget fails its `session` expression with that error, which `try ... or` catches; the run budget also fails the expression with the budget error, which `try ... or` does not catch.
- A cancel, timeout or budget accepted while the session is starting or resuming is carried to the handle once it arrives; the timeout and run budget are watched from the start of the attempt. The prompt is written in the background while the timeout already runs, so a large prompt to an agent that never reads stdin does not block the start.

A `session` expression succeeds only if the session ends `done`. Any other ending fails the expression with the session's stored error, or `session cancelled` when it has none; `try ... or` catches that error, and there is no default result and no `on complete`. Progress events that arrived before a failed or cancelled ending are still delivered to `on progress` until the first failing hook, which ends delivery: a catchable hook error does not replace the session's error, an uncatchable one (`BudgetExceeded`, `InboxOverflow`) does, and after the run budget is used up no further progress is delivered. A `done` session without an output keeps the default result, and a verification error or contradiction stays in `AgentResult.metadata.verification` of a `done` session. The run-budget error stays uncatchable (see the Run Budget section above).

Failures that are not stops keep their meaning: a start or driver failure ends `failed` with its error, and a state save failure after start or resume kills the process at once and ends `failed` with the storage error (on resume also `ResumeFailed`), while reported costs already queued or arriving later are still charged.

When a program run ends through an exit — every `forge` command and generated program that runs a program, success or error — it force-kills every session process group the process started, including sessions of spawned agents, system agents, pool workers, warden-restarted agents and wake-created agents, and a handle that arrives from a driver still in `start`/`resume`. The stored state stays as it was (`starting` or `running`), except a session with an accepted stop is stored `cancelled` unless its process could not be killed; worktrees stay for a session without an accepted stop, while an accepted stop (`cancelled`) removes its worktree. For `run`, `trace`, `test`, `send`, `agent`, generated executables and generated agent CLIs, Ctrl-C and SIGTERM stop the run's work the same way and exit `130` or `143` (#643); a second signal kills every live process group at once and exits with the second signal's code.

Generated executables and generated agent CLIs install their signal handlers first and use the same stop on every way out — normal end, `retire`, `exit(code)`, runtime error, failed setup and signal — within the 3-second limit; a signal during setup, including while default sessions are resumed, ends the program before its work starts. On a signal they print one line on stderr, `interrupted by SIGINT: <name> stopped` (or `SIGTERM`), and exit `130` or `143`; writing to a closed stdout or stderr does not panic on that path. A generated agent command with `--server` exits `130`/`143` on a signal with nothing to stop. The generated agent REPL reads input on its own thread so a signal ends it while waiting for input; `quit`, end of input, `retire` and `exit(code)` keep their exit codes.

Servers (`forge serve` and generated server binaries) treat the first SIGINT or SIGTERM as a clean stop (`0`, last line `Server stopped.`): they stop accepting connections, end `/__forge/events` streams at once, let requests already in progress finish within 1 second, then stop endpoint and webhook work, the system, command managers and sessions together within the existing 3-second stop limit, with the session stop starting together with an awaited system stop. Endpoint and webhook work refused after the stop answers `503`. A signal during setup ends before the server accepts; a bind or server error exits `1` after the same stop, and storage locks are released on every way out so the next start works. A stop that exceeds the limit or a second signal exits `130`/`143`, the second signal at once.

Before listening, both open their data store and wake-secret store; a configured
or existing store that cannot be opened stops the server with one `Error:` line
naming the root and exits `1` without reporting readiness or accepting
connections (#903; see Resuming stored agent state). A fatal state error while
the system takes over its initial agents' stored state also stops the server's
work within that stop limit, prints one `Error:` line and exits `1` without
reporting readiness or accepting connections (#615).

Sessions resumed at startup belong to the run owner created before resuming in
`forge run` and generated executables (not generated servers), so a run that
ends after the budget is used up cancels them with the run. At any other end
their processes are stopped as described above and their stored state stays
resumable.

### AgentResult

`AgentResult` is a built-in typed result contract for external agent work:

| Field | Meaning |
|-------|---------|
| `plan` | The intended or executed plan |
| `patch_summary` | Summary of code changes |
| `files_changed` | Files changed by the agent |
| `tests_run` | Verification commands attempted |
| `tests_passed` | Whether verification passed |
| `cost_usd` | Session cost |
| `confidence` | Agent-reported confidence |
| `approval_needed` | Whether human approval is required |
| `metadata` | Extensible runtime metadata |

`AgentResult()` builds a default result. Field initializers override defaults:

```forge
AgentResult(plan: "fix parser example", confidence: 0.8)
```

When runtime verification is enabled, `AgentResult.metadata.verification` contains a `VerificationResult` with `status`, `claims`, `evidence`, `contradictions`, and `risk_class`. Contradictions are reported to wardens that declare an `on contradiction:` policy, or handled by the runtime fallback policy.

---

## 20. Knowledge, Recall, Spawn, Find, and Retire

FORGE agents can own persistent searchable knowledge and spawn specialized child agents.

### Knowledge Store

```forge
exportable agent tutor
  lifecycle: TutorPhase
  memory
    interaction_count: Number
  knowledge store: ".forge-knowledge/tutor"
    max_entries: 50000
    retention: 365d
```

`recall "query"` searches the agent knowledge store and returns an uncertain
value with the default 2,000-estimated-token bound. Its confidence follows the
stored-confidence rule: the lowest of the match confidence and the stored
confidences of the entries actually returned, except that unknown beats every
number unless one value is `0.0`, which wins. An entry skipped for the token
bound neither lowers nor taints the result. A result with unknown confidence has
source `Unknown`; a known result has source `KnowledgeRecall`. No returned entry
gives empty text with confidence `0`.

Recall returns entries whole or skips them, never clipped: an entry that does not fit the remaining recall token target (2,000 estimated tokens, `ceil(UTF-8 bytes / 4)`) is skipped, and the separator joining returned entries counts toward the target. If nothing fits, the result is empty.

`knowledge.query(query: "...", max_tokens: 512)` is the caller-bounded form and returns the same uncertain result from the same retrieval path and stored-confidence rule as `recall`. Both named arguments are required: `query` must be `Text`, and `max_tokens` must be a non-negative whole `Number`. Validation errors name the argument; literal argument errors surface at `forge check` when visible there and at runtime otherwise. Tokens are an estimate of `ceil(UTF-8 bytes / 4)`; entries are returned whole or skipped, the separator counts toward the bound, and `max_tokens: 0` returns empty text with confidence 0. `knowledge.query` is an oracle everywhere `recall` is: rejected in `pure`, requires the same `when`/`match` confidence dispatch, and reports the same confidence source and information-flow behavior as `recall`.

```forge
task bounded_memory
  needs question: Text
  gives Text
  do
    prior = knowledge.query(query: "FORGE {question}", max_tokens: 512)
    when prior.sure -> give prior
    else -> give "no matching memory"
```

`knowledge.list(query: "...", limit: 5)` returns at most `limit` matching
references, best match first, as an uncertain list of records. Each record has
`id`, `source` (`direct`, `interaction`, `document`, or `transfer`),
`created_at` (RFC 3339 text), `confidence` (the entry's stored confidence), and
`tokens` (the entry's estimated size, `ceil(UTF-8 bytes / 4)`). The text of an
entry and the question of an interaction are never in a reference. `knowledge.list`
uses the same scope filter and match confidence as `knowledge.query`, returns an
empty list with confidence 0 when `limit: 0` or nothing matches, changes no
access counter, and writes nothing to the store. The list's confidence follows
the stored-confidence rule applied to the match and the returned records. Each
reference record carries that same result confidence and source, while its
`confidence` field is the entry's stored confidence: a deterministic `Number`
limited to a finite value in 0..1 (non-finite values become 0), or, when stored
confidence is unknown, `()` as text, JSON `null` in machine output, and an
unknown confidence field (so `.sure` is false). Stored confidence is limited the
same way when learned directly or from an interaction, when superseded, and when
`knowledge.list` or `knowledge.open` reads an older store.

`knowledge.open(id: "...", max_tokens: 512)` returns the whole text of one
entry in the agent's scope with its stored confidence as an uncertain value
(unknown if the entry's confidence is unknown). It updates the entry's access
metadata and saves the store like `recall`. It fails with an error that
`try ... or` catches when the id is unknown in the agent's scope (including an
id from another project scope), or when the whole entry is larger than
`max_tokens` estimated tokens; the size error names both sizes. It also fails
with an error naming the current id when the entry has been superseded.
Both calls require their named arguments exactly once: `knowledge.list` takes
`query: Text` and `limit: Number`, and `knowledge.open` takes `id: Text` and
`max_tokens: Number`; number arguments must be non-negative whole numbers.
Literal argument errors surface at `forge check` when visible there and at
runtime otherwise, naming the argument. Both calls are oracles everywhere
`knowledge.query` is: rejected in `pure`, requiring confidence dispatch, and
reporting the same confidence source and information-flow behavior as `recall`.

```forge
task show_references
  needs topic: Text
  gives Text
  do
    refs = knowledge.list(query: "FORGE {topic}", limit: 5)
    say "references: {refs.length}"
    for ref in refs
      entry = knowledge.open(id: ref.id, max_tokens: 512)
      when entry.sure -> say entry
      else -> say "unreadable {ref.id}"
    give "done"
```

`knowledge.supersede(id: "...", content: "...")` replaces the current entry
`id` with a new immutable revision and returns the current id as exact `Text`
(no confidence dispatch is needed). Both named arguments are required and must
be `Text`; validation follows the other knowledge calls. It is a write like
`learn`, not an oracle: rejected in `pure` (`E034`), flagged in `requires`
(`W073`), and its arguments are not information-flow sinks. The new entry has
source `direct`, the confidence of the `content` value limited to 0..1 (or
unknown), the category of the old entry, and the scope of the store; the old
entry gets `superseded_by` set to its successor in one write. If
another current entry in scope already has exactly `content`, no new entry is
stored: the old entry points to it, the existing entry's confidence follows the
duplicate-text rule below, and its id is returned. If `content` equals the entry
itself, nothing changes and its own id is returned. Superseding a text that only
a superseded entry has stores it anew.

Unknown ids (including ids from another project scope) and entries that are
already superseded fail with errors that `try ... or` catches; the superseded
error names the current id at the end of the chain. A damaged store file with a
link cycle is followed for at most as many steps as there are entries, and a
successor that is no longer stored (or is outside the scope) is reported by its
last known id instead of hanging.

Superseded entries are skipped by `recall`, `knowledge.query`,
`knowledge.list`, and `knowledge.open` (the last fails naming the current id);
they do not count for ranking (document count and term frequency), `entry_count`,
export (including category export, transfer, `forge export`, and the server
mastery view), or duplicate checks. Duplicate
imports and learned texts are checked against current entries only. Learning,
importing, or superseding text that a current entry already has keeps the more
certain confidence: a number replaces an unknown or lower stored confidence,
otherwise nothing changes. When the store is at capacity, eviction takes
superseded entries first (oldest access among them) and the new entry itself is
never evicted. A failed write leaves the entries and link as they were; a store
file written before this field existed loads with all entries current.

A transfer skips an incoming entry whose id is already stored as superseded,
so the replacement stays in force when a parent transfers the old entry again.

```forge
task supersede_fact
  needs old_id: Text, fact: Text
  gives Text
  do
    current = knowledge.supersede(id: old_id, content: fact)
    say "current revision: {current}"
    give current
```

A knowledge store with `project_id: "<id>"` persists and recalls under
`<store>/<id>/knowledge.json`; without it the store stays unscoped at
`<store>/knowledge.json`. `project_id` is a store filter, not access control:
it separates entries by repository or project, and any process that can read
the store path can open it with another id. `forge export` reads the declaring agent's scope.
`forge import <pkg> --into <store> [--project-id <id>]` opens `<store>` unscoped
by default, or `<store>/<id>/` with `--project-id`, and tags every imported
entry with that scope regardless of the package's original `project_id` (the
source agent stays recorded in each entry's source). Import adds entries
without evicting existing entries from the target store, even when it already
holds the default 10,000-entry cap. For `--project-id`, `/` is the only
separator: each component must be non-empty and neither `.` nor `..`, and the id
must not contain `\`, `:`, `{`, `}`, `"`, whitespace or control characters.
`repo-a`, `owner/name` and `my-repo_1.x/name` are valid; any other id is
rejected before anything is read or written. `--confidence-cap` caps each
imported confidence: a known confidence is lowered to the cap, unknown stays
unknown, a stored `0.0` stays `0.0`, and a `0.0` cap makes every entry `0.0`;
`spawn ... with confidence_cap` uses the same cap.

```forge
task answer_from_memory
  needs question: Text
  gives Text
  do
    prior = recall "FORGE {question}"
    when prior.sure -> give prior
    when prior.unsure -> give "partial memory: {prior}"
    else -> give "no matching memory"
```

`learn` stores the confidence of its value:

- `learn x` stores the confidence of `x`: a number limited to 0..1 or unknown.
- `learn from interaction(question, answer)` stores the confidence of `answer`; a third argument must be a `Number` (otherwise a runtime type error) and is stored as stated, limited to 0..1.
- `learn from document(path)` stores `1.0`.

A failed write fails the handler naming the store path and OS error; a damaged store file fails at startup.

Stored confidence is optional in `knowledge.json` and packages. Known confidence stays a JSON number as before, so old stores load unchanged; unknown confidence is `null`, which older readers reject instead of treating it as certain. Packages keep `format_version` `"1.0"`, and `avg_confidence` counts unknown as `0.0`. Filtering an export by confidence skips unknown entries.

Agents in one process that declare the same store file share one live store,
whatever the path spelling (`./store`, an absolute path, `a/../store`, or a
symlinked parent). Separate processes do not coordinate; their saves can
overwrite each other. Effective `max_entries` (default 10,000) and `retention`
(default none) must match for declarations on the same resolved file, otherwise
opening the store fails with a storage error; opening the same file under
another `project_id` is an error too. The store directory is created when the
store is opened (agent start or server start). While a run holds a store,
replacing its directory or file with a link is not supported.

Servers (`forge serve` and generated server binaries) open every declared store
before listening or starting any agent and refuse to start on a damaged store.
Endpoint `recall` and mastery use the first declared store; with more than one
distinct store, startup prints one stderr line naming it (its declared path, and
`project_id` if any).

A generated server binary's `--reset` deletes its runtime storage file, the
canonical wake-secret store written by `forge wake rotate`, and its vector
index (`<storage root>/vectors.json`) before storage or the index opens; run
`forge wake rotate` again after a reset.

```forge
learn "Tasks can call oracle primitives" category: "TASKS"
learn from interaction(question, answer, 0.7)
learn from document("docs/forge-reference.md")
```

### Spawn and Find

`spawn` creates a runtime agent instance from an agent template. It can assign an alias, filter knowledge, cap confidence, initialize memory, and request worktree isolation:

```forge
child = spawn specialist as "specialist_{topic}"
  with knowledge where category == topic
  with confidence_cap: 0.8
  with memory topic: topic
  isolate worktree "specialist-{topic}"
```

In an agent with a worktree, every operation that takes a relative path or
starts a process runs in that worktree: `file.read`, `file.write`,
`learn from document`, `exec`,
`command` (a relative `in "dir"` is relative to the worktree), skills, and
background commands. Absolute paths stay as written, and error messages show
the path as the program wrote it. Pools, tasks, sessions and spawned agents
started without their own `isolate` inherit the caller's worktree as another
holder. A nested `isolate worktree` still creates its worktree under the main
checkout's `.forge-data/worktrees/`. FORGE's own storage (`data`, memory,
knowledge stores, traces and `.forge-data`) stays where the program was
started, not in the worktree. So does the file of `retire with knowledge
export`, because the worktree is removed with the agent.

Starting a process keeps the working directory the caller gave the command:
FORGE never resolves or rewrites it for the spawn. Only a reservation, and
only while some worktree is active, resolves the canonical directory; a
directory the spawn cannot use, including an explicit `in ""`, is reported by
the spawn itself, not as a resolution error.

Worktree lifecycle: every child process started in a worktree reserves its
resolved working directory (relative to the parent's directory, symlinks
resolved) before it starts; the reservation ends when no member of its
process group is left (on Unix; on Windows it ends when the leader exits). A
descendant that outlives its parent keeps the worktree. Removing a worktree
first closes it for new processes, then waits for the reservations inside it,
compared by path components, and only then removes it. All removals use this
one path: the end of an agent (with or without a runtime), the rollback of a
failed start, the end of a session, and `retire`, which ends the target agent
before its worktree goes. An old removal only touches the worktree it was
started for: after a worktree is fully released, a new one can be created at
the same path, and the old removal never touches that recreated worktree.
Creation is refused while an old worktree at the same path still has a
reservation or exists; it succeeds after that worktree is removed. A process
group still holding the worktree at the stop limit (3 seconds) keeps it: the
worktree stays, a warning names the path (`warning: worktree '<path>' left
behind: <error>`), and the stop reports it as outstanding; nothing is removed
under a running process, and new processes in a closed worktree are refused. A
removal that fails is reported the same way with its path and never counts as
done; a path that cannot be inspected is a failed removal.

Removal trusts git's answer: `git worktree remove --force` runs with its
standard streams closed and a 30-second limit. When it reports success,
nothing more is deleted, so a directory recreated afterwards stays and is not
an error. Only a git removal that reports a failure and is not locked deletes
the directory directly and prunes its metadata; a git removal that fails to
start or is stopped at the limit leaves the worktree behind with the warning
and as outstanding. A worktree git records as locked, or whose lock cannot be
read, is kept without deleting or pruning anything, with the same warning and outstanding count, and the
rollback of a failed creation still removes its own directory and git lock.

Across FORGE processes, a creation takes an exclusive file lock for the
worktree name at `.forge-data/worktrees/.locks/<slug>` before the directory is
made and holds it until the worktree is really removed, also while it is left
behind. A second FORGE process that wants the same name gets the collision
error, the lock file itself is never deleted, and the system releases the lock
when its process dies.

Creating a worktree is one operation: a start and a creation cannot slip past
each other's check, starts in it are refused until it is complete, it is
tracked as cleanup of the run owner, and a program stop waits for it and
removes a worktree the stopped run dropped. A start whose working directory
does not exist is refused as not found, also if the directory is about to
appear in a worktree that is being created. When the first `git worktree add`
fails, the creation makes a missing branch in its own `git branch` step and
retries the add; in a repository without a commit git adds the worktree with
an unborn branch.
Rollback deletes only a branch made by that step, using `git branch -d`, so a
branch with commits of its own, one checked out elsewhere, or one made by
someone else stays and the refusal names the branch in the creation error; a
folder or branch that already existed also stays. When the rollback of a
failed creation fails, the creation error names the path or branch it could
not clean up and the failure. A process of another agent that explicitly runs
in this worktree (`in "<worktree>"`) is waited for too; processes elsewhere are
not. The last holder removes an inherited worktree: the end of the owner does
not wait for an inheriting child or session and does not remove the worktree
while one lives; at the end of the run all holders are stopped first and then
the worktree is removed. A session that is still live at the end of the
program keeps the worktree, also when it inherited it from an agent, because
it is needed to resume; an accepted stop gives up its lease and the last
holder removes the worktree. Known limits: a command that changes into the
directory by itself (`sh -c "cd ..."`) is not recognised (the reservation is
the directory the process was started in), a process that moves itself into
another session or process group is not recognised as holding the worktree, a
command that another FORGE process starts in this worktree is not seen, and
somebody who works by hand in `.forge-data/worktrees` is not protected.

The category in `with knowledge where category == <expr>` is any Text expression — a literal, an interpolation or a variable — evaluated when the agent is spawned; a non-Text value is a runtime type error.

Entries transferred with `with knowledge where` take the child store's scope: they are tagged with the child's `project_id` (or left unscoped when the child has none).

A spawned agent uses the store it declares, never its parent's; a child that
declares the same resolved file shares the parent's live instance. `with
knowledge where` onto the parent's own store is refused before the child is
created: drop `with knowledge where` (the child already sees every entry) or
give the child its own store.

`find "alias"` locates one runtime instance. `find all template where lifecycle == ready` locates matching instances by template and optional lifecycle.

```forge
existing = find "specialist_{topic}"
ready_specialists = find all specialist where lifecycle == ready
```

An instance's `status` is `running`, `stopping` or `ended`, both in `find` records and in `/__forge/inspect/agents`. An ended child keeps its registry entry so `fn main` can read its result: it is still found, reports `ended`, and does not count toward `max_agents` (a `stopping` instance still counts). `retire "alias"` removes the entry. Whenever an instance is registered, ended entries beyond the 1000 most recently registered ones are dropped, so an ended child can be found until about 1000 newer children have ended. Running and stopping instances do not count and are never dropped.

Inside an agent handler, `spawn` starts a detached child and the parent
continues; under `forge run` the system waits for detached children before it
exits. A detached child's terminal budget, retry-limit, inbox-overflow or
fatal state error fails the run (under `forge serve` it stops the system while
the server stays up), while ordinary child errors are discarded (logged under
`forge serve`).

`retire` shuts down an agent instance and can export knowledge:

```forge
retire "specialist_FORGE"
  with knowledge export: "exports/specialist.forgepkg.json"
```

`retire "<name>"` asks the target first: it looks the instance up by alias
only. A spawned agent (detached or inline under `fn main`) binds an alias only
when `as` gives one, a system agent binds its system binding's alias, and a
warden-managed agent has no alias; an agent without an alias is not matched by
its declaration name. It lets the target finish the handler it is in, deliver
its emitted events and save its state, and then the target ends like after a
plain `retire`. The wait ends when the target's result is settled — its state
saved and its emitted events delivered — not when its cleanup finishes. Only
a target that has not ended at the stop limit (3 seconds) is cut off. A target
that had already decided its result, for example through `proc.exit` or a
startup rejection such as a duplicate state or storage error, keeps that
result: cancellation while `finish_run` or startup error handling runs waits
for the decided result and its cleanup, bounded by the stop limit, instead of
cutting it off. A target cut off before it decided anything closes its inbox
(queued events fail delivery) and forgets its owned instance. An agent that
names itself retires normally. A target that still cannot be ended is an error
and stays registered.

---

## 21. Skills, Built-In Capabilities, and Project Manifests

FORGE source declares capabilities with `use`. Built-ins include LLM operations, web/data helpers, command execution, and project skills.

```forge
#! boundary: server

use
  llm.reason
  web.fetch
  data.store
  skill.repo_check
```

Built-in capability families:

| Family | Examples | Allowed in `pure`? |
|--------|----------|--------------------|
| LLM | `llm.reason`, `llm.classify` | No (`E034`; language forms `reason`/`classify` are `E030`) |
| Web | `web.search` (capability for `search "..."`, not a method), `web.fetch`, `web.post` | No (`E034`) |
| Data | `data.store`, `data.get`, `data.list`, `data.delete`, `data.embed`, `data.search` | No (`E034`) |
| Command | `command.status`, `command.output`, `command.cancel` | No (`E034`) |
| Files | `file.read`, `file.write` (server-only) | No (`E034`) |
| Structured Data | `toml.parse`, `json.parse` | Yes (parse failures return a zero-confidence value, not a runtime error; a successful parse is capped by its arguments' confidence) |
| Text | `text.to_number`, `text.replace`, `text.short_id` | `text.to_number`, `text.replace` yes (their result is capped by their arguments; `text.to_number` errors propagate to the caller); `text.short_id` no (`E034`) |
| Environment | `env.get` | No (`E034`) |
| Process | `proc.exit` | No (`E034`) |
| Knowledge | `knowledge.query(query:, max_tokens:)`, `knowledge.list(query:, limit:)`, `knowledge.open(id:, max_tokens:)`, `knowledge.supersede(id:, content:)` | No (`E034`) |
| Skills | `skill.<namespace>.<capability>(...)` | No (`E030`) |

The pure allow list is an allow list: a new registered capability is refused in
`pure` with `E034` until it is explicitly marked pure.

Removed in v0.3 (#485): the HTML and Markdown families (`html.layout`, `html.escape`, `markdown.render`) are gone with the `Html` type — a `use` of any of them fails with E010 and a pointer to the CHANGELOG; return `Text` and build the markup yourself. In the same release the `asset()` helper and static file serving (`[server.static]`, `FORGE_STATIC_ROOT`) left core — serve assets from the app or a web server — and `forge serve --watch` hot reload went with them; run your own dev loop.

`search "query"` is restricted to `#! boundary: server`.

Project skills are declared in `forge.project.toml`. Validate them through the project/manifest path (`forge check --manifest forge.project.toml`), not as isolated single-file examples, because the checker needs the manifest-provided skill registry.

```toml
[project]
name = "skill-project-demo"

[build]
entry = "main.forge"

[skills]
repo_check = {}
```

Then a FORGE file can use `skill.repo_check` and call declared capabilities. Skill calls are side-effecting and rejected inside `pure`.

A manifest project is checked as one composed program — `entry` plus every `[build] sources` file, so a lifecycle or task declared in one source resolves from another — while the resolver (`use` and skills) and the boundary check stay per file and every diagnostic names the source file its span belongs to, at that file's line and column; `forge check --manifest`, `forge run --manifest`, `forge build` and `forge check --merge` all check that composition.

### Built programs (`forge build`)

`forge build` packs the program sources into one binary. A built server also
packs every `*.md` under `content/` next to the first source (as `forge serve`
reads it), including subdirectories, with slugs that are file names without
`.md` in deterministic path order; they are seeded at startup as `page:<slug>`,
so duplicate slugs resolve as under `forge serve` and special characters in
file names are escaped. It does not pack skills: a `use` entry or call for a
skill fails the build with `E172`, naming the skill, its location and
`forge run` / `forge serve`, whether the skill is declared in
`forge.project.toml` or found through `skill_dirs`; its errors are reported
with the other diagnostics before `cargo` starts. Built servers wire
`[embeddings]` like `forge serve` (`<storage root>/vectors.json`, provider
failure warns) and read wake-webhook secrets where `forge wake rotate` writes
them, also when a knowledge store is declared without `[storage] root`; other
runtime data keeps its store and a shared file is opened once. A secret in an
older built server's runtime data store (knowledge-store path without a root)
is not read; run `forge wake rotate` again.

Typed skill capabilities may optionally declare deterministic execution metadata in `SKILL.md`. When present, the runtime expands capability arguments into a structured `argv` command and executes it directly; when absent, the existing LLM-mediated SKILL.md agentic loop remains the fallback. Deterministic skill executors do not make LLM requests and have zero token cost, but they still return skill confidence rather than deterministic confidence because they perform external side effects.

Model skills (the LLM-mediated loop) get confidence as `reason` does:
measured from token probabilities, or unknown, capped at the skill's
`default_confidence` (0.85 when the skill sets none). After the first tool
call, no probabilities are requested, so the result is unknown, or the
provider's `assumed_confidence`, still capped; the mock provider still
returns 0.85 and old version 1 recordings replay their old estimate.
Deterministic (command) skills return their `default_confidence` number as
before.

```yaml
capabilities:
  - name: add_reaction
    inputs: [Text, Text, Text]
    output: Text
    params: [channel, timestamp, emoji]
    executor:
      kind: command
      argv: [curl, -s, -X, POST, "https://slack.com/api/reactions.add", -H, "Authorization: Bearer {env:SLACK_BOT_TOKEN}", --data-urlencode, "channel={channel}", --data-urlencode, "timestamp={timestamp}", --data-urlencode, "name={emoji}"]
      result:
        success_path: ok
        error_path: error
```

Use `{param}` placeholders for capability arguments, `{env:NAME}` for environment variables, and `{json:param}` when an argument must be inserted as a JSON string literal inside a larger argv template. Use `{{` and `}}` for literal braces inside argv templates.

The `github` skill ships two parallel issue-creation capabilities:

| Capability | Shape | Executor | Use when |
|---|---|---|---|
| `skill.github.create_issue(repo, title, body)` | 3-arg, LLM-mediated | SKILL.md instructions | The caller does not need to guarantee a specific label set (the LLM decides whether to append `--label`). |
| `skill.github.create_labeled_issue(repo, title, body, labels_csv)` | 4-arg, deterministic | `[gh, issue, create, -R, "{repo}", --title, "{title}", --body, "{body}", --label, "{labels_csv}"]` | The caller must attach a known set of labels — e.g. cross-project handoff, where the target repo's `dev_cycle` routes on labels. |

`create_labeled_issue` keeps the CSV as a single argv element: commas travel through `tokio::process::Command::args` without shell interpolation, so `gh --label "clone-dev,from:T7"` is received as one argument that `gh` splits itself. Callers do not need to quote or escape commas.

---

## 22. Files and Structured Data

FORGE exposes three built-in capabilities for loading structured config from disk without per-use-case Rust escape hatches:

| Capability | Signature | Boundary | Notes |
|---|---|---|---|
| `file.read(path)` | `Text -> Text` | server-only | Not pure (`E034`). Reads a UTF-8 file and returns its contents. Errors surface as low-confidence text. |
| `toml.parse(text, "TypeName")` | `(Text, Text) -> TypeName` | any | Pure. Parses TOML into a typed record using the named `type` declaration as the schema. Unreadable input returns a zero-confidence value, not a runtime error (see Error Surfacing). A successful parse keeps at most the lowest confidence of its arguments. |
| `json.parse(text, "TypeName")` | `(Text, Text) -> TypeName` | any | Pure. Parses JSON into a typed record using the named `type` declaration as the schema. Unreadable input returns a zero-confidence value, not a runtime error (see Error Surfacing). A successful parse keeps at most the lowest confidence of its arguments. |

### Schema-Driven Parsing

The second argument to `toml.parse` / `json.parse` is a **string literal** naming a `type` declared in the same program. The checker uses that literal to refine the expression's return type to `Named(<TypeName>)`, so field access through `.field_name` is type-checked normally.

```forge
#! boundary: server

use
  file.read
  toml.parse
  llm.reason

type Persona
  name: Text
  tone: Text
  specialty: Text

task load_persona
  do
    raw = file.read("persona.toml")
    when raw.sure ->
      persona = toml.parse(raw, "Persona")
      when persona.sure ->
        give reason "Introduce {persona.name} who favors {persona.tone}"
      else ->
        give "Persona config malformed"
    else ->
      give "Could not read persona.toml"
```

### Coercion Rules

The runtime coerces format-native values against each declared field's `ForgeType`:

- **Text / Number / Bool**: coerced directly from the source literal.
- **Array[T]**: each element coerced to `T`.
- **Named(InnerType)**: recurses into a nested table/object using `InnerType`'s schema.
- **Missing fields**: filled with a type-appropriate default (empty text, zero, false, empty array, empty record).
- **Unknown type names**: parse returns a low-confidence error value; access through `.field` is still typed, but `result.sure` will be false.

JSON `null` is treated as "missing" and triggers the default-fill path.

### Error Surfacing

Every failure mode returns a `ConfidentValue` with confidence `0.0`, matching the `skill.*` pattern from issue #375:

| Failure | Source |
|---|---|
| File not found / IO error | `ConfidenceSource::ExecResult(0.0)` |
| Invalid TOML/JSON syntax | `ConfidenceSource::Derived(0.0)` |
| Schema mismatch (wrong shape, unknown type name) | `ConfidenceSource::Derived(0.0)` |

The compiler does not require callers to bind the result and discriminate with `when x.sure` / `else` before using it: like any computed value (method, template, built-in or call), a parsed record still needs no `when` before `give`; the runtime carries the lower confidence. A failed parse has confidence `0.0`, so `when x.sure / else` can route it.

This is why `toml.parse` and `json.parse` do not raise a runtime error like `text.to_number`: they are pure transforms over runtime-loaded structured text whose failure stays an uncertain zero-confidence `Text`, so `when x.sure / else` can route it even inside `pure`. A successful parse is capped by the confidence of its arguments, so parsing unsure text gives an unsure record. `text.replace` never rejects its input at all; it accepts any text and substitutes every occurrence.

### Boundary Rule for `file.read`

`file.read` is rejected in `#! boundary: client` and `#! boundary: shared` with a diagnostic, alongside the existing server-only rules for `search` and `data.*`. `toml.parse` and `json.parse` are pure string-to-record transforms and remain available on every boundary.

### Runtime Notes

- The schema index (`src/runtime/type_registry.rs`) is built once at `TaskExecutor::new` from all `TopLevel::TypeDef` items in the program.
- Coercion lives in `src/runtime/structured_parse.rs`; both formats normalize through a shared `Generic` intermediate so format-specific parsing is confined to the entry point.
- Tables keyed by arbitrary user strings (e.g. `[repos."<owner>/<name>"]`) are **not** expressible through `toml.parse`: the schema is drawn from a `type` declaration with named fields. Such a schema needs a loader outside FORGE; the clone-dev one that did this from core (`config.load_clone_dev`) moved to ncmlabs/forge-clone-dev in v0.3 (#505).

---

## 23. Text, Environment, and Process Built-ins

Small leaf intrinsics for runtime-only operations that don't fit the LLM/skill/data taxonomies. All resolved in `src/runtime/executor.rs` and registered in `src/resolver.rs`.

| Capability | Signature | Boundary | Notes |
|---|---|---|---|
| `text.to_number(s)` | `Text -> Number` | any | Pure. Parses text to a number: optional sign, digits, fraction and exponent, with surrounding white space. Empty text, `NaN`, `inf` and `infinity` are not numbers and raise a runtime error naming the function and showing the text (shortened to 80 characters on a character boundary). `try text.to_number(s) or 0` gives the old default explicitly. The result confidence is at most the lowest confidence of its arguments: sure text keeps `1.0`, an unsure text caps it at that confidence. |
| `text.replace(s, find, replacement)` | `(Text, Text, Text) -> Text` | any | Pure. Substitutes every occurrence of `find` in `s` with `replacement`. Empty `find` is a no-op. Accepts any text. The result confidence is at most the lowest confidence of its arguments: sure arguments keep `1.0`, an unsure argument caps it at that confidence. |
| `text.short_id()` | `() -> Text` | any | Not pure (`E034`, random). Returns an 8-char lowercase hex prefix of a v4 UUID. Not security-grade; useful for collision-resistant suffixes (~16M values). |
| `env.get(name, default)` | `(Text, Text) -> Text` | any | Not pure (`E034`). Reads an env var at runtime; returns `default` if unset. |
| `proc.exit(code)` | `Number -> Unit` | any | Not pure (`E034`). Ends the program with `code`, clamped to `0..=255` (`1` for a non-number). Not an error: no error text is printed. It is uncatchable by `try ... or`, pool strategy/`fallback`, or a warden (no signal, restart or escalation); running agents stop as on budget exhaustion, open sessions are stopped, and background commands are stopped at the end of `forge run`, `forge send` and `forge agent` (#643). The first terminal result decides the exit code; if two agents exit in the same moment, either code can win. With `--json` the envelope carries the output produced so far: `success` for `0`, else `error` with message `proc.exit(code)`, and the process exits with `code`. A serving request fails with HTTP `500` naming `proc.exit` while the server stays up. |

### Why `text.replace` exists

FORGE's `{var}` interpolation is parse-time only. A string loaded from TOML/JSON/file contents at runtime that *contains* `{var}` is inert text — the parser already passed. To render runtime templates (e.g. a `commit_template` like `"feat({issue_id}): implement"` loaded from a config TOML), substitute placeholders explicitly:

```forge
msg = template
  |> text.replace("\{issue_id\}", issue_id)
  |> text.replace("\{title\}", title)
```

The `\{` / `\}` escapes (Section 5) are mandatory on the `find` argument so the parser doesn't try to interpolate against the surrounding scope.

### Why `text.short_id` exists

Used by the dev-cycle workflow in ncmlabs/forge-clone-dev (`workflows/dev-cycle/agents.forge`) to suffix per-task workdirs as `{workdir_root}/{repo_slug}/{issue_id}-{short_id}`, so two concurrent invocations sharing a `repo_slug`/`issue_id` (rerun, retry, parallel) cannot collide on disk. 8 hex chars give ~16M distinct values per `(repo, issue)` pair — more than adequate for a single-host swarm; the value is never load-bearing for security.

### Boundary Rules

All five built-ins are accepted in every boundary (`server`, `client`, `shared`). Server-only restrictions apply to `file.read`, `search`, and `data.*` — not these.

---

## 24. Templates

`{expr}` inserts a value into a template string. Nothing is escaped: the result is exactly what the expression renders.
A multi-field record renders its field values separated by newlines in field-name order (a constructor's `_type` before `_value`, so the type name comes first); a single-field record renders only its value.

Removed in v0.3 (#485): raw interpolation `{!expr}` was removed with the `Html` type and its auto-escaping. `{!x}` still parses — so it cannot silently turn into the negation `{ !x }` — but the checker rejects it with E163. Write `{x}` instead. `html.layout`, `html.escape` and `markdown.render` are gone with the same removal; endpoints return `Text`.

```forge
endpoint page() -> Text
  body = "# Hello"
  give "<html><body>{body}</body></html>"
```

---

## 25. Example Validation Buckets

Examples are not all validated the same way:

| Bucket | Validation |
|--------|------------|
| Positive single-file examples | `cargo run -- check <file>` |
| Expected-error examples | Keep the expected diagnostic in the example name, comment, or test fixture |
| Live LLM/session examples | Check syntax locally; run only when real provider credentials and CLI adapters are available |
| Manifest skill examples | `cargo run -- check --manifest <forge.project.toml>` (the checker path that loads the manifest skill registry); `run --manifest` to execute |
| Multi-file examples | Validate through `forge.project.toml` or a merged-source command, not by checking dependent files in isolation |

When an example intentionally exercises a checker limitation, document the limitation beside the example or in the issue verification notes rather than treating a nonzero checker result as a passing smoke test.

---

## 26. Diagnostics and Error Codes

Every diagnostic emitted by `forge check`, `forge run`, `forge build`, `forge serve`, `forge send`, `forge agent` and `forge cost` carries a stable code (`Exxx` for errors, `Wxxx` for warnings). The full registry lives in `src/diagnostic_codes.rs`.

Diagnostics have a fixed order: by file in the order given, then by source position, then by code, then by message. Human and JSON output use the same order. Lists inside a message have a fixed order too.

| Range | Source |
|-------|--------|
| `E001`–`E009` | parser |
| `E010`–`E019` | resolver (capabilities, composition, arity, argument types) |
| `E020`–`E029` | uncertain checker |
| `W020` | uncertain checker (three-part `when` chain without `else`) |
| `E030`–`E039` | pure checker |
| `E040`–`E049` | states checker |
| `E050`–`E069` | boundary checker |
| `E070`–`E079` | requires checker |
| `E080`–`E089` | spawn checker |
| `E090`–`E099` | warden checker |
| `E100`–`E109` | allows checker |
| `E110`–`E129` | schedule checker |
| `E130`–`E139` | correlate checker |
| `E140`–`E149` | webhook checker |
| `E150`–`E159` | command gate checker |
| `E160`–`E164` | resolution checker (undeclared calls, impossible match patterns) |
| `E165` | emit checker (`emit` in `fn main`) |
| `E166` | emit checker (reserved warden event name declared or emitted) |
| `E167` | emit checker (invalid handler for a reserved warden event) |
| `E168` | resolution checker (undeclared name read) |
| `E169` | emit checker (handler parameter does not match its declared event) |
| `E170` | duplicate checker (duplicate top-level declaration) |
| `E171` | resolution checker (`give` whose certain type cannot be the declared type) |
| `E172` | build (skill in a built program) |
| `E173` | resolution checker (unknown built-in function or method) |
| `E174` | resolution checker (pool call argument count) |
| `E175` | resolution checker (call argument binding error) |
| `E176` | resolution checker (call argument type mismatch) |

The correlate checker (`E130`–`E139`) requires a `correlate ... emit: E` block to name a declared event (`E138`), to have an `on E` handler in the same agent for `mode: wake` and `mode: spawn` (`E135`), and every field declared by `E` to exist on the inbound event with the same type (`E139`, one error per field); fields that only the inbound event declares are allowed. A correlate without `emit:` must have an `on <inbound event>` handler in either mode (`E135`), and a reserved warden event name stays `E166` only.

### Runtime limits

- **Expression nesting:** source brackets (`()`, `[]`, `{}`) and template
  interpolations may nest at most **64** levels. Deeper nesting is a parser
  `E001` diagnostic at the opening bracket, never a stack overflow.
- **Call depth:** at most **500** FORGE function calls may be active in one
  chain. Every direct call to a `pure`, `task`, `flow` or other callable counts
  one level. Each `forge run`, HTTP endpoint request, agent handler, test and
  generated program starts at depth 0; flow stages and pool task workers
  inherit their caller's depth. Exceeding the limit returns the runtime error
  `call depth limit of 500 exceeded: function '<name>' at line <line>, column
  <column>` — in a multi-file program the file is named first and the
  line/column are within that file; with no source attached only the function
  is named. No byte range is reported. `try ... or` catches it and wardens
  supervise it like other runtime errors. The process and other requests
  continue. Deep evaluation grows the stack on demand, so the limit is
  reached safely in debug builds without raising `RUST_MIN_STACK`.
- **Postfix chains:** one expression may carry at most **256** postfix
  operators (`.field`, `.method()`, `[index]`). Longer chains are a parser
  `E001` diagnostic at the offending operator, never a stack overflow.
- **Deep request bodies:** a JSON request that exceeds the JSON parser's depth
  limit receives HTTP `400` and leaves the server running. A `POST` with
  `Content-Type: application/json` and a non-empty body that is not valid JSON
  also receives `400`; an empty (or whitespace-only) body carries no
  parameters, as before. A webhook (`/webhook/:name`) always requires a JSON
  payload, so an empty body is `400` there.

Warnings reuse the same range with a `W` prefix (for example `W070` is the "requires clause uses an LLM operation" warning).

Codes are part of the CLI contract: they are never renumbered or reused. `forge explain <code>` prints the code, its title, and a short explanation with a `Wrong:` and a `Right:` snippet:

```bash
forge explain E030     # pure function uses a stochastic operation
forge explain --list   # every registered code and title
```

An unknown code exits 1 with `unknown code <X>; run \`forge explain --list\``.

Diagnostics report the real source path (never `<unknown>`). Colour is emitted only when stderr is an interactive terminal: piping or redirecting output produces plain text, and setting `NO_COLOR` disables colour even on a terminal.

Conformance cases assert on codes instead of message substrings:

```json
"expected": {
  "outcome": "compile_error",
  "error_code": "E030",
  "error_contains": ["cannot use", "reason"]
}
```

---

## 27. Machine-readable output (`--json`)

Every in-scope CLI command can emit one JSON document instead of human text. JSON mode is on when `--json` is passed or when `FORGE_OUTPUT=json` is set; human output stays the default otherwise.

```bash
forge check --json examples/errors/uncertain_error.forge
FORGE_OUTPUT=json forge explain E020
forge check --json --fields diagnostics src/main.forge
```

### Envelope

```json
{
  "status": "success",
  "command": "check",
  "data": { "files": ["a.forge"], "diagnostics": [] },
  "context": "1 file(s) checked, no diagnostics",
  "next_steps": [],
  "warnings": [],
  "cost": 0.0,
  "error": null,
  "duration_ms": 3
}
```

| Field | Meaning |
|-------|---------|
| `status` | `success`, `error`, `warning` or `pending` |
| `command` | subcommand that produced the document (`check`, `run`, `explain`, ...) |
| `data` | command payload; filterable with `--fields` |
| `context` | one human sentence describing what happened |
| `next_steps` | concrete commands to run next (`forge explain <code>` for check errors) |
| `warnings` | non-fatal findings, also present in `data.diagnostics` for `check` |
| `cost` | USD spent by this command; `0.0` on paths with no LLM calls, `null` when spend cannot be measured (no path in the CLI reports `null` today — LLM spend on `run`, `trace`, `test`, `send` and pool workers is measured) |
| `error` | `null` on success, else `{type, code, message, suggestion}` |
| `duration_ms` | wall-clock time of the command |

`error.type` is `io`, `parse`, `config`, `runtime` for failures, `usage` when the command line itself was invalid, `check` when static diagnostics blocked execution, and `unsupported` for commands without a JSON contract.

### Exit codes

The meanings below are FORGE's own command outcomes. A FORGE program that
calls `proc.exit(code)` can end a run with any code from `0` to `255`,
including `2` or `3`.

| Code | Name | Meaning |
|------|------|---------|
| `0` | success | command completed |
| `1` | error | command failed, a run was blocked by errors, or the command line was invalid |
| `2` | warning | `check`, `cost` or `run --dry-run` found warnings but no errors |
| `3` | partial | reserved for partially completed work |
| `10` | needs input | reserved for approval / needs-input paths |
| `11` | async pending | reserved for async work that is still running |
| `130` | interrupted | interrupted by SIGINT (Ctrl-C): `run`, `trace`, `test`, `send`, `agent`, generated executables and generated agent CLIs stop their work and report the output and cost so far, or print `interrupted by SIGINT: <name> stopped`; servers stop cleanly with `0` unless the stop limit is exceeded or the second signal is SIGINT |
| `143` | terminated | interrupted by SIGTERM: as for `130`, with `143` when a server stop limit is exceeded or the second signal is SIGTERM |

Exit codes are semantic in both modes: `--json` does not change them, and human mode now uses them too (`forge check` on a warnings-only file exits `2`, where it previously exited `1`).

A run that calls `proc.exit(code)` exits with `code` (clamped to `0..=255`)
instead of the semantic table: `0` is success, and any other code reports a
`runtime` error whose message is `proc.exit(code)` with the output produced so
far. `forge test` without `--expect` follows the same rule; `--expect` treats a
non-zero exit as a failed replay and exits `1`.

A signal that arrives after the program's work is finished leaves the result
and exit code as they are; a setup that ends in an error of its own reports
that error.

### Usage errors

A command line clap cannot parse exits `1` in both modes — never clap's default `2`, which would collide with "warnings only". `--help` and `--version` keep printing and exit `0`. In JSON mode the error is one envelope on stdout:

```json
{
  "status": "error",
  "command": "check",
  "error": {
    "type": "usage",
    "message": "error: the following required arguments were not provided:\n  <FILES>...\n\nUsage: forge check <FILES>...",
    "suggestion": "run forge check --help"
  }
}
```

`command` is the subcommand named in argv, or `""` when none was given (the suggestion is then `run forge --help`). The message is clap's, with ANSI styling stripped, so the JSON string is plain text.

### `data` payloads

| Command | `data` |
|---------|--------|
| `parse` | `{file, ast}` (the debug AST tree) |
| `check` | `{files, diagnostics:[{code, severity, file, line, col, end_line, end_col, message, label, help}]}` — `line`/`col` are `null` when the diagnostic names a file that was not parsed (no span to translate), never a fake `1:1` |
| `explain` | `{code, title, explain}` or `{codes:[{code, title}]}` with `--list` |
| `run`, `trace`, `test` | `{file, output:[say lines], result, summary}` — `say` never writes to stdout in JSON mode, wherever it runs: `fn main`, a spawned agent, a pool worker, or a `system`'s agents (their lines join the same `output`). `cost` covers the whole run, spawned children, pool workers and system agents included. `summary` is the end-of-run summary below. `test` replays recorded fixtures (#478) and adds `{fixtures, expect, matched}` with `--expect` |
| `cost` | `{file, operations:[{kind, location, estimated_tokens_in, estimated_tokens_out, estimated_cost_usd}], effects:[{kind, location}], total_tokens_in, total_tokens_out, estimated_cost_usd}` — the same estimate and static check as `run --dry-run` (#477); warnings keep exit code `2` without blocking. When static checks fail the payload is `{file, blocked: true, diagnostics:[…]}` (`error.type` `check`, exit `1`). Its human output stays the cost table. The envelope's `cost` is `0.0` — nothing is spent; the estimate is `data.estimated_cost_usd` |
| `run --dry-run` | `{dry_run: true, file, operations:[…], effects:[{kind, location}], total_tokens_in, total_tokens_out, estimated_cost_usd}` — nothing is executed, so there is no `output`/`result`; the envelope's `cost` is `0.0` — nothing is spent; the estimate is `data.estimated_cost_usd`. A blocked plan is `{dry_run: true, file, blocked: true, diagnostics:[…]}` |
| `build` | `{path, output_name, binary_path, program_kind, release, dry_run, built}` |
| `export` | `{agent, layers, output, entries}` |
| `import` | `{package, into, imported, confidence_cap, project_id}` (`project_id` is `null` when `--project-id` is absent) |
| `inspect` | `{package, inspection}` |
| `send` | `{file, agent, event, result, output}` — the handler's `say` lines are in `output`, never on stdout, and `cost` is the dispatch's measured LLM spend (`0.0` when the handler made no LLM call). A blocked program is `{file, blocked: true, output: [], result: null, diagnostics:[…]}` |
| `wake` | `{action, ...}` per subcommand (`rotate` includes the one-time `secret`) |
| `store recover` | `{action, root, dry_run, healthy, broken, stores:[...]}` |
| `init` | `{dir, template, dry_run, files}` |

### Run summary

Every executed `run`, `trace` and `test` ends with its economics and trust signals (#479). Human mode prints one line to **stderr**, after the program's own output, so stdout stays the program's:

```text
12 LLM calls · 31.2k tok · $0.041 · confidence p50 0.86 / min 0.42 · 1 warden event · 3.4s
```

A program that made no LLM call prints `0 LLM calls · 0 tok · $0.000 · 0.1s` — the confidence part is omitted (no call to measure), the warden part when the warden emitted nothing. Token counts stay exact below 1000 and use one decimal in `k` above it; the duration is wall-clock time and rounded to one decimal. `FORGE_LOG_LEVEL=quiet` silences the line. A `system` run waits for every agent, including ones spawned at runtime, so their calls are included: the counters are read once the run is over. A child that subscribes to an event keeps the run alive until it retires, the same as a system's own subscribed agents.

JSON mode prints no summary line: the same data is `data.summary`.

```json
{
  "llm_calls": 12,
  "tokens_in": 20000,
  "tokens_out": 11200,
  "cost_usd": 0.041,
  "confidence": { "p50": 0.86, "min": 0.42 },
  "warden_events": 1,
  "by_agent": [
    {
      "agent": "coordinator",
      "instance_id": "6f1c2c5e-7d1a-4b9f-9a2e-0e1f2a3b4c5d",
      "attempt": 1,
      "llm_calls": 4,
      "tokens_in": 6000,
      "tokens_out": 3000,
      "cost_usd": 0.012,
      "confidence": { "p50": 0.88, "min": 0.55 },
      "warden_events": 0
    },
    {
      "agent": "implementer",
      "instance_id": "0c7d9b1e-3a4f-4c8d-8e2b-9f1a2b3c4d5e",
      "attempt": 1,
      "llm_calls": 3,
      "tokens_in": 5000,
      "tokens_out": 2500,
      "cost_usd": 0.010,
      "confidence": { "p50": 0.81, "min": 0.42 },
      "warden_events": 1
    },
    {
      "agent": "implementer",
      "instance_id": "8b2e4f6a-1c3d-4e5f-9a0b-7c8d9e0f1a2b",
      "attempt": 2,
      "llm_calls": 3,
      "tokens_in": 6000,
      "tokens_out": 3200,
      "cost_usd": 0.011,
      "confidence": { "p50": 0.86, "min": 0.60 },
      "warden_events": 0
    }
  ],
  "outside_agent": {
    "llm_calls": 2,
    "tokens_in": 3000,
    "tokens_out": 2500,
    "cost_usd": 0.008,
    "confidence": { "p50": 0.90, "min": 0.70 },
    "warden_events": 0
  },
  "duration_ms": 3400
}
```

| Field | Meaning |
|-------|---------|
| `llm_calls` | LLM calls the run made, spawned children, pool workers and skill calls included; equals the fold of the `by_agent` rows plus `outside_agent` |
| `tokens_in`, `tokens_out` | tokens those calls were billed for; `0` on paths with no LLM call; equal the fold of the rows plus `outside_agent` |
| `cost_usd` | same USD as the envelope's `cost`; includes session cost reported through `session_cost`; equals the fold of the rows plus `outside_agent` |
| `confidence` | `{p50, min}` pooled from every non-embedding/non-search confidence sample across all rows and `outside_agent` (Principle I — the spread is shown, not hidden), not composed from per-row percentiles; `null` when the run has no such sample |
| `warden_events` | actual warden interventions (`ward_action`: nudge, restart, replace, escalate); equals the fold of the rows plus `outside_agent`; the warden's `supervision_tree` start-of-run snapshot is not an intervention and is not counted |
| `by_agent` | one row per agent incarnation observed in the run, sorted by `(agent, attempt, instance_id)`; each row has `agent`, `instance_id`, `attempt`, `llm_calls`, `tokens_in`, `tokens_out`, `cost_usd`, `confidence` (`{p50, min}` or `null`) and `warden_events`. Zero-call agent rows keep zero metrics; `previous_instance_id` is trace-only and omitted here |
| `outside_agent` | calls and warden events not attributed to an agent instance (for example from `fn main`), with `llm_calls`, `tokens_in`, `tokens_out`, `cost_usd`, `confidence` (`{p50, min}` or `null`) and `warden_events` |
| `duration_ms` | wall-clock time of the command |

The `by_agent` rows plus `outside_agent` reconcile exactly with the run totals
for `llm_calls`, `tokens_in`, `tokens_out`, `cost_usd` and `warden_events`: the
totals are the fold of the rows in snapshot order, then `outside_agent`. Run
`confidence` is pooled from all samples across those buckets, not composed from
their per-row summaries. `forge agent`, `forge send` and generated runtimes
(`forge build`) produce no trace or summary.

### `--fields`

`--fields a,b` keeps only those top-level keys of `data`. Unknown names are dropped, and the rest of the envelope is untouched:

```bash
forge check --json --fields diagnostics src/main.forge
```

A `--fields` payload is a projection of the command's schema: `forge schema <command>` accepts it with every top-level key optional, since the projection can drop any of them (a kept value is copied whole, so nested keys are unchanged).

### Commands without JSON support

`serve`, `agent` (REPL), `agent-inspect` and `fleet` are interactive or long-running. In JSON mode they emit `{"status":"error","error":{"type":"unsupported", ...}}` and exit `1` instead of starting.

### Schemas and introspection

`data` payloads are built ad hoc as `serde_json::Value` at each call site, so the schemas are hand-written: `schemas/envelope.schema.json` plus one `<command>.data.schema.json` per command, embedded with `include_str!` through the table in `src/cli_schema.rs`.

```bash
forge schema check          # the envelope schema with check's `data` payload
forge schema                # the shared envelope, `data` left generic
forge schema --all          # {command: schema} for every command with a schema
```

`forge schema <command>` prints one JSON Schema (2020-12) document — the envelope with `properties.data` replaced by that command's payload — so a caller can validate a whole envelope, not just the payload. `forge schema --all` prints the same documents keyed by command. `data` accepts either the command's payload or `{}`: a command that fails before building one (`error.type` `io`, `config` or `runtime`) emits empty data. The objects shared by several payloads — the diagnostic of `parse`, `check`, `run`, `trace` and `test`, the `run`/`trace`/`test` run summary, and the plan operations/effects of `cost` and `run --dry-run` — live once in the envelope's `$defs`.

These two introspection surfaces print their document directly and are not wrapped in an envelope; an unknown command is still a usage error (exit `1`, the error envelope in JSON mode). Commands without a schema are the four above — `json_supported` in the index says so.

```bash
forge help --json
```

```json
{
  "commands": [
    {
      "name": "parse",
      "about": "Parse a .forge file and print the AST (useful for debugging grammar)",
      "args": [
        {"name": "file", "long": null, "required": true, "takes_value": true, "help": "Path to the .forge source file"},
        {"name": "json", "long": "json", "required": false, "takes_value": false, "help": "Emit one JSON envelope on stdout instead of human text (#475)"}
      ],
      "json_supported": true
    }
  ],
  "exit_codes": {"0": "success: command completed", "1": "error: command failed, a run was blocked by errors, or the command line was invalid", "2": "warning: static checks found warnings but no errors"},
  "env": [{"name": "FORGE_OUTPUT", "description": "json = emit one JSON envelope per command (same as --json)"}]
}
```

`commands` comes from clap's own definition, so it cannot drift from the CLI: every subcommand, nested actions as `wake register` / `store recover`, and their flags. `--json` and `--fields` are listed on every command because clap accepts them at any depth. `required` is clap's own flag too: an argument that is required only unless another is present (`check`'s `[FILES]...`, which `--manifest` replaces; `explain`'s code, which `--list` replaces) reports `false`, exactly as the usage line `--help` prints it. `json_supported` is `true` exactly for the commands with a schema, plus `schema` and `help` themselves; `exit_codes` is the table above; `env` mirrors the `ENVIRONMENT VARIABLES` block of `forge --help`.

The schemas are checked against reality by `tests/cli_schema_tests.rs`: it runs every command for real — mock provider, fixtures, temp dirs — and validates stdout against `forge schema <command>`, one test per command, plus a deliberately wrong document that must fail. `jsonschema` is a dev-dependency; the released binary does not link it. Adding a field to a payload therefore fails the suite until the schema under `schemas/` is updated, and adding a command fails until it has both a schema and a drift test.
