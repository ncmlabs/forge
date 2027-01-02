---
tier: M
protocol_version: 1
slices: 3
issues: [711, 716]
---
# One live instance per resolved knowledge store

Goal: an agent reads and writes exactly the store it declares; all agents in a process that resolve to
the same store use the same live instance. Confirmed today: under `forge run` two agents with one
store erase each other's entries (#716); a spawned child's entries land in the parent's store (#711).

## Decisions

| # | Point | claude | codex | agy | Decision and evidence |
|---|---|---|---|---|---|
| 1 | Where | process-wide `Weak` map | same | same | Process-wide `Weak` map in `knowledge_store.rs`. The map lock is held across lookup, open and insert; only successful opens are stored; dead entries pruned on open. |
| 2 | Key | resolved file | path + `project_id` | path + `project_id` | **Resolved `knowledge.json` path**, computed in this order: expand `~/`, join `project_id` and `knowledge.json`, join the current directory if relative, canonicalize the longest existing ancestor (the file itself if it exists), then apply the rest component by component. **Loads and saves use that same resolved path**; errors and messages keep the declared path. The instance remembers its `project_id`; the same file with another `project_id` is a storage error. A two-part key would keep the overwrite bug for `root/proj` unscoped vs `root` + `proj`. |
| 3 | Different `max_entries` / `retention` | first wins | error when effective values differ | round 1: error only when both explicit; round 2: codex's rule | **Effective values must be equal** (omitted = 10,000 entries, no expiry); otherwise a storage error naming the store and both values. Revised after round 2: adopting a later value lets the default cap evict entries first. No program in the repository has two agents on one resolved store. |
| 4 | Filtered spawn (`with knowledge where`) when child and parent resolve to the same store | dedup, no-op | reject | reject | **Reject before the child is created**, with `RuntimeError::Storage` (terminal in `fn main`, systems and wardens; a crash type would restart-loop). Compared from the parent's live store, because a spawn site has no parent declaration. |
| 5 | Old plumbing | delete | narrow | delete/narrow | **Delete** `with_shared_knowledge_store`, `set_shared_knowledge_store`, the blueprint field and `inherited_ks`. Eight test files construct the field as `None`; only that line is removed there. Keep the `AgentProcess::new` parameter (over 100 call sites); production passes `None`. |
| 6 | Endpoint `recall` and mastery with several stores | first declared | first declared | ambiguity error, merged mastery | **First declared, as today**, documented, plus one startup line on stderr naming it when several distinct stores are declared. agy's variant adds a type and changes working servers; recorded as dissent. |
| 7 | Startup of servers | open first | open all | open all | `forge serve` and generated servers open every declared store before listening, hold them for the server's lifetime, and exit non-zero on any damage. |
| 8 | Warden start-up error timing | — | — | fix here | Out of scope: #615. The store error itself still reaches every agent. |

## Slices (serial; integration branch `feature/716-store-instances` from `development`)

1. **Registry — high (data loss).** `src/runtime/knowledge_store.rs` only. `open_shared(path, project_id,
   max_entries, retention_days) -> Result<SharedKnowledgeStore, RuntimeError>`,
   `open_declared(&KnowledgeDecl)`, and `is_declared_by(&self, &KnowledgeDecl) -> bool` on a live store. `new` / `new_scoped`
   unchanged (export, import, tests). Tests: concurrent first opens give one instance; path spellings
   and symlinked parents; not-yet-existing path stays the same key after the first save; reload after
   the last holder drops; damaged file not cached; decisions 2 and 3 in both orders.
   Accept: `cargo test --lib knowledge_store`.
2. **Runtime wiring — high. Needs #603 merged.** `src/runtime/{agent,executor,system,warded,
   agent_lifecycle}.rs`, new `tests/knowledge_identity_tests.rs`. Every declared store is opened through
   slice 1; decision 4; decision 5 deletions, including the field in the eight test files that name it. Tests run real programs and check `recall` and the file:
   two agents one store, concurrent writers, parent/child same and different stores, warden restart,
   pool workers, filtered transfer to a different store unchanged, same-store filtered spawn refused
   with the parent's entries intact.
   Accept: `cargo test --test knowledge_identity_tests --test knowledge_tests
   --test knowledge_transfer_tests --test warded_tests --test warden_events_tests`.
3. **Servers and docs — high.** `src/main.rs`, `src/build.rs`, a server test file,
   `docs/forge-reference.md`, `CHANGELOG.md`. One shared "open every declared store" helper for both. The
   codegen string assertions in `src/build.rs` move to the new generated code; the storage-root
   fallback assertion stays. Decisions 6 and 7, for `forge serve` and a compiled
   generated server. Accept: full suite.

Every slice: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test -q`. No
existing assertion weakened.

**Not built:** locking between processes, merge on save, per-event scope, new syntax or dependency,
a store service, a checker pass for conflicting limits.

**Strongest reason it fails:** process-global state. A key that differs for one file silently brings
the overwrite back, and a leaked holder hides later changes on disk.

## Round 2

All blockers accepted: decision 3 reversed; resolved path used for I/O; key order specified; error type
and comparison source for decision 4; test files added to slice 2. An earlier claim that a fixture has
mixed limits on one store was wrong and is removed.
