# Plan

The project brief: what anabasis is for, how it decides what to model, what v1
covers, the stack and why, the milestones and their acceptance tests, the
risks, and the decisions taken so far. The thesis and the contract are in the
[README](../README.md); the promises and the corpus in
[`corpus/README.md`](../corpus/README.md); the intermediate representation in
[`ir.md`](ir.md); the TLA+ model built from it in [`model.md`](model.md).

## How it decides what matters

1. **Promise.** What must always hold, such as `wallet.balance >= 0` or "a
   terminal status is never overwritten".
2. **Backward slicing.** Starting from the data the promise names: whatever
   writes that data is in the model; whatever decides those writes (`if`,
   `where`, status) is in; whatever decides those decisions is in; until it
   closes. The rest stays out.
3. **Data outside the slice becomes nondeterminism.** An `if` that depends on
   something cut away takes both branches in the model. This is what keeps the
   contract.
4. **Value precision.** Exact numbers blow up the model, so each numeric value
   is abstracted (its sign only, or a small bounded integer). In v1 the
   precision is fixed by configuration. Counterexample-guided refinement
   (CEGAR) comes later.
5. **The outside world.** Providers, queues and webhooks have no code to read.
   They enter as declared assumptions: "may arrive twice", "may arrive out of
   order", "answers A, B or nothing".
6. **Manual cut.** If a slice grows too large, the user marks "treat this
   function's return as any value". The report shows the slice size and where
   it grew.

## v1 scope

Narrow on purpose. The general version (arbitrary TypeScript with closures,
`any`, shared mutable objects and dependency injection resolved at run time) is
a research problem and would kill the project.

**Target:** NestJS + Prisma + Postgres.

**Promises**, built in, with nothing for the user to write (exact definitions
in [`corpus/README.md`](../corpus/README.md#the-promises)):

1. `terminal-is-final`: a terminal status is never overwritten.
2. `transition-is-guarded`: every status transition has a guard (the previous
   status is in the `where`, or the read and the write share a transaction that
   holds a lock).
3. `no-stale-transition`: two concurrent executions do not take the same record
   to different states.
4. `no-dead-state`: no status is unreachable, and no non-terminal status is a
   dead end.
5. `follows-transition-table`: when the code declares a transition table
   (`const X_PREDECESSORS = {...}`), the transitions it makes match it.

User-written promises (about counters or balances) arrive in M4.

**Patterns the extractor recognizes:**

| In the code | In the model |
|---|---|
| `enum XStatus` in `schema.prisma` | the set of states |
| `prisma.x.update` / `updateMany` / `upsert` with `data.status` | a transition; its guard comes from `where.status` (literal, `in`, `notIn`, `not`) |
| a status `update` with no status in the `where` | an unguarded transition |
| `$transaction(callback)` and configured wrappers (such as `runTransaction`) | its statements stay separate steps; the transaction contributes its locks and its rollback. Only `Serializable` is one atomic step, which may abort ([why](ir.md#what-the-corpus-changed)) |
| any database statement | a point where another execution can interleave |
| `SELECT ... FOR UPDATE`, `pg_advisory_xact_lock` in `$queryRaw` / `$executeRaw` | mutual exclusion by key |
| controller | a process with concurrent requests |
| consumer (Kafka, BullMQ) and webhook | a process with repeated and out-of-order delivery |
| cron | a process that fires at any time |

Configurable per project in `anabasis.toml`: transaction wrapper names and
which statuses are terminal. Helpers that write status need no configuration:
the extractor inlines them (with `via` in the IR).

**Out of v1:** liveness promises, exact monetary values, other ORMs, other
frameworks, automatic refinement of the abstraction.

## Architecture

```text
TypeScript + schema.prisma + promises
   │  oxc_parser, oxc_semantic, oxc_resolver
   ▼
Pattern extractor
   ▼
IR  (per entity: states, transitions, guards, atomic blocks, interleaving
     points, processes, the list of what was not covered)
   ▼
Slicer + value abstraction
   ▼
TLA+ generator  (.tla and .cfg)
   ▼
Model checker (everystate; TLC as the reference)
   ▼
Report: verdict, trace translated to file:line, not covered
```

The IR is the centre of the project. It is serializable to JSON and has its own
tests: the extractor is tested up to the IR, the generator from the IR.

## Stack, and why

- **Rust**, a CLI with `clap`, `serde` / `serde_json`, and `miette` for errors
  that point at the TypeScript.
- **Reading TypeScript: oxc** (`oxc_parser`, `oxc_semantic`, `oxc_resolver`):
  parser, scope analysis and import resolution. It has **no type checker**.
  `oxc_cfg` turned out unnecessary in M1: the IR is structured, and the
  extractor walks the AST. oxc 0.161 needs Rust 1.98, the workspace's
  `rust-version`.
- **Types:** there is no mature TypeScript type checker in Rust (`stc` was
  archived in January 2024; `ezno` is experimental). Do not write one. Resolve
  through syntax, imports and the Prisma schema; if a real case needs a type,
  ask the native TypeScript compiler (tsgo) as a helper process, at that point
  only.
- **Prisma schema:** a small parser of our own (`enum`, `model`, fields,
  `@default`). Prisma's parser is not on crates.io (`psl` there is the Public
  Suffix List) and lives only inside the `prisma-engines` monorepo.
- **Model checker: everystate** (`mattzcarey/everystate`, Rust, MIT, installs
  through npm, brew or cargo). Measured on version 0.4.3 against 26
  configurations of two real TLA+ models:
  - the same verdict as TLC on all 26, and the same number of distinct states on
    those that pass;
  - 5.4 million states in 31 to 43 s on an 8-core machine (TLC took 3 to 5 min
    per configuration on a CI runner, a different machine);
  - `-json` returns the verdict and the trace structured; exit code 0 passes,
    12 is an invariant violation, 150 a parse error;
  - `everystate conform` checks a JSONL log of a real run against the model;
  - it rejected `UNION {...} \ seen` without parentheses, which TLC accepts:
    **the generator always emits explicit parentheses**;
  - it accepts an operator parameter with the name of a variable, which TLC
    rejects (found by the M2 tests): **the generator never reuses a declared
    name**;
  - it keeps every state in memory; its README gives "a few million distinct
    states" as the practical limit;
  - the project was about three weeks old on 2026-11-30.
- **Portability:** the generated TLA+ must also run on TLC (`tla2tools.jar`).
  The test suite runs the corpus models on both and compares verdicts. That
  guards against a bug in everystate and keeps the checker replaceable.
- **everystate as a Rust library:** not verified. Start by calling the binary
  with `-json`.

## Milestones

Each milestone ends with an automated test passing. Do not move on with the
previous one red.

- **M0, corpus.** *Done (PR #1).* Seven mini backends with a planted bug each,
  their fixed twins, an expectation file per project, and an integration test
  per case that reproduces the bug on a real Postgres and shows the fixed twin
  does not have it. The corpus is the acceptance test of the whole project.
- **M1, extraction.** *Done (PR #4).* `anabasis extract <project>` prints the
  IR as JSON, or a Mermaid diagram per entity with `--format mermaid`.
  Acceptance: the IR of every corpus project matches its hand-written
  `expected-ir.json`, the not-covered list matches `expected.toml`, and a
  fixture of unrecognized patterns fails the build if any of them comes out
  silently. No case needed types, so tsgo was not used.
- **M2, TLA+ and checking.** *Done.* `anabasis check <project>` generates
  `.tla` and `.cfg`, runs the checker and translates the counterexample to
  file:line ([`model.md`](model.md)). Acceptance: on buggy twins it reports
  the expected promise; fixed twins pass; zero false alarms on the corpus; the
  same verdict on everystate and TLC. The test checks more: every violation at
  exactly the locations `expected.toml` lists, with exactly the offending
  transitions it lists, and the same number of states on both checkers. Each
  rule of the model also has a test of its own, and each of those tests was
  seen failing with its rule broken.
- **M3, background.** *Done.* `anabasis watch` (re-extracts on save, checks
  only the affected entities) and `anabasis check --changed` for CI
  ([how](model.md#checking-again-only-what-changed)). Acceptance: under 10 s
  per entity on the corpus. Each corpus entity takes 0.1 to 0.4 s, extraction
  included, and a save reaches the report in under a second on the test
  fixture; the tests also show a save rechecks only the entity it changed, a
  save that does not parse leaves the watch running, and `--changed` compares
  with the merge base.
- **M4, user promises and slicing.** Promises about counters and abstracted
  values, backward slicing from the promise, a report of the slice size, manual
  cuts. Promises are written in one dedicated, typed TypeScript file (see the
  decision table).
- **M5, trace conformance.** Instrumentation so integration tests write JSONL,
  and `everystate conform` checks that the real run is a behaviour of the
  extracted model. That closes the loop: the model contains the code, and the
  observed code fits the model.
- **After v1, refinement.** A person writes a small spec of the intent; the
  compiler extracts the model from the code; the checker proves every behaviour
  of the extracted model is allowed by the spec.

## Risks, most serious first

1. **Breaking the contract silently.** An unrecognized pattern that vanishes
   from the model. Defence: what the extractor cannot follow becomes `havoc`
   or a write of any status plus a not-covered entry; a write no entry point
   reaches is listed as not covered; `crates/anabasis/tests/unrecognized.rs`
   holds one line per known pattern and fails on any that comes out
   silently.
2. **False alarms.** If most findings come from the simplification, nobody uses
   it. Defence: "zero false alarms on the corpus" and the interleaved trace in
   the report.
3. **State explosion.** Defence: bounded concurrent instances (2 or 3 per
   process), symmetry, value abstraction, and the slice-size report.
4. **Scope.** The pull towards general TypeScript. Defence: a new pattern enters
   only with a corpus case.

## Related work

- SLAM / Static Driver Verifier (Microsoft): predicate abstraction and
  counterexample-guided refinement on C drivers.
- Bandera and Java PathFinder: model extraction and model checking for Java.
- Program slicing (Weiser) and cone of influence.
- Specula: an LLM translating code to TLA+. The alternative without a
  guarantee; understand the difference.
- Validating traces against TLA+ specs (everystate's `conform` follows this
  line).
- `mattzcarey/everystate`: README, `CONFORMANCE.md` and the
  `skills/formal-verification` skill.

## Project rules

- **Clean origin.** The idea came from looking at a private company backend.
  Nothing from it enters this repository: no entity name, business rule, code
  or model. The corpus is written from scratch with generic domains (order,
  payment, booking, subscription).
- MIT licence. README, code and docs in English.
- Tests check observable behaviour (the IR produced, the verdict, the trace),
  not mock calls.
- No large dependency without saying why.

## Decisions

| Decision | Outcome | When |
|---|---|---|
| A transaction is one atomic step | Replaced: only `Serializable` is; otherwise statements stay separate steps and the transaction adds locks and rollback ([ir.md](ir.md#what-the-corpus-changed)) | 2026-11-30, from case 02 |
| Prisma schema parser: own or reused | Own | 2026-11-30 |
| Project and binary name | `anabasis` | 2026-11-30 |
| IR shape after writing the extractor | IR v1: `via` is the call stack, no `return` (early returns restructured), rows name their unique field, `read_many` is a step, new `havoc` op ([ir.md](ir.md#what-changed-from-v0-and-why)) | 2026-11-30, M1 |
| Where user promises are written | One dedicated TypeScript file (proposed name `anabasis.promises.ts`), the only place: `promise<Entity>(name, row => expr)` typed against the generated Prisma client, so the project's own `tsc` catches a renamed or retyped field. anabasis reads it with oxc and accepts a small expression subset (comparisons, `&&`, `\|\|`, `!`, fields, literals); anything else is an error at file:line. Not code comments and not `anabasis.toml`: for agents a single typed place beats colocation (two places mean checking both, duplicates and two parsers), and the report plus `watch` / `--changed` give the feedback. How the `promise` type reaches the project (a types-only package or a `.d.ts` from `anabasis init`) is decided in M4 | 2026-11-30, with Israel |
| How the checker reports every violation | A step that breaks a promise (or reaches a status, or leaves one, for the first time) records an event; the only invariant is "no event"; the checker reruns with what it found until nothing is new. Works on any checker with invariants and gives every offending transition with a trace ([model.md](model.md#running-the-checker)) | 2026-11-30, M2 |
| When a transition is checked | When the write lands, not at commit; uncommitted writes are invisible to other runs. A write later rolled back can raise a false alarm | 2026-11-30, M2 |
| Filters the IR drops | Every read and write may miss a row whose status matches, since a dropped filter may exclude it | 2026-11-30, M2 |
| Failures the code does not show (deadlock, timeout) | Not modeled: the same as the run stopping before the transaction, within the instance bound | 2026-11-30, M2 |
| `RepeatableRead` and unknown isolation | As `ReadCommitted`; only `Serializable` is atomic | 2026-11-30, M2 |
| Concurrent runs per process | 2 by default, `[check] instances` in `anabasis.toml` (case 02 needs two `ship` runs to reach DELIVERED -> SHIPPED) | 2026-11-30, M2 |
| Ids made at creation | IR v2 adds `generated` per entity; a run names a row by such an id only after a create ran ([ir.md](ir.md#what-changed-from-v1-and-why)) | 2026-11-30, from case 02 fixed |
| Entities nothing creates | Their row may start in any status | 2026-11-30, M2 |
| Checker versions | everystate 0.4.4 runs the models; TLC 1.7.4 (`tla2tools.jar`, checksum pinned in CI) is the reference, and the tests require both to agree | 2026-11-30, M2 |
| What makes an entity affected | Its slice of the IR changed (the entity, its tables, the processes its model keeps or that touch it, the instance bound); the whole project is re-extracted every time. Not a file dependency graph: a constant moved to another file changes the IR with no location there ([model.md](model.md#checking-again-only-what-changed)) | 2026-11-30, M3 |
| How `watch` sees a save | Polls the size, modification time and inode of the files the loader may read (with the `tsconfig*.json` and `package.json` above the project), every 200 ms, until two polls agree; a change undone before that is none. No file system events: no dependency, and editors that save by renaming are seen the same way | 2026-11-30, M3 |
| What `--changed` compares with | The merge base of REF and `HEAD`, from a copy of the whole tree made through a temporary index (the repository and its worktrees are not touched). Unchanged entities are listed, not reported; a base that cannot be read, or holds a submodule inside the project, means checking everything | 2026-11-30, M3 |
