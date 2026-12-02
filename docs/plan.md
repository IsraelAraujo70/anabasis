# Plan

The project brief: what anabasis is for, how it decides what to model, what v1
covers, the stack and why, the milestones and their acceptance tests, the
risks, and the decisions taken so far. The thesis and the contract are in the
[README](../README.md); the promises and the corpus in
[`corpus/README.md`](../corpus/README.md); the intermediate representation in
[`ir.md`](ir.md); the TLA+ model built from it in [`model.md`](model.md).

Where it goes now is four product lines, in this order, each a milestone
([roadmap](roadmap.md)):

1. **TLA+ runtime** (v0.9): run hand-written specs (`.tla` + `.cfg`) on the
   in-repo Rust checker instead of TLC on the JVM.
2. **Bug hunter** (v0.8): built-in concurrency promises checked on real code
   in pull requests, with no spec to write.
3. **Stryker for TLA+** (v0.10), after a cleanup milestone: mutate real code
   and check that the specs notice.
4. **Spec creator** (long term): extract models precise enough to replace
   hand-written specs.

anabasis is becoming framework- and ORM-agnostic, with no per-framework
adapters (the last row of the decision table). The v1 scope below is what
the code reads today: NestJS + Prisma + Postgres.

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

User-written promises (about counters, balances and the status together)
arrived in M4: one typed TypeScript file, `anabasis.promises.ts`, each promise
checked on a model of its own slice ([`model.md`](model.md#user-promises)).

**Patterns the extractor recognizes:**

| In the code | In the model |
|---|---|
| `enum XStatus` in `schema.prisma` | the set of states |
| `prisma.x.update` / `updateMany` / `upsert` with `data.status` | a transition; its guard comes from `where.status` (literal, `in`, `notIn`, `not`) |
| a status `update` with no status in the `where` | an unguarded transition |
| `$transaction(callback)`, configured wrappers (such as `runTransaction`) and ambient ones (`runInTx(async () => ...)` with the clients it routes named in `[transactions] ambient`) | its statements stay separate steps; the transaction contributes its locks and its rollback. Only `Serializable` is one atomic step, which may abort ([why](ir.md#what-the-corpus-changed)) |
| any database statement | a point where another execution can interleave |
| `SELECT ... FOR UPDATE`, `pg_advisory_xact_lock` in `$queryRaw` / `$executeRaw` | mutual exclusion by key |
| controller | a process with concurrent requests |
| consumer (Kafka, BullMQ) and webhook | a process with repeated and out-of-order delivery |
| cron | a process that fires at any time |

Configurable per project in `anabasis.toml`: transaction wrapper names and
which statuses are terminal. Helpers that write status need no configuration:
the extractor inlines them (with `via` in the IR).

**Out of v1:** liveness promises (#26: they are `promise`s here, [why](model.md#promises-about-what-happens-later)), exact monetary values, other ORMs, other
frameworks, automatic refinement of the abstraction. Other ORMs and
frameworks will not come as adapters of their own
([roadmap](roadmap.md#no-per-framework-adapters)).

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
- **Model checker: everystate** (`mattzcarey/everystate`, Rust, MIT; since
  #134 its source is a crate of this repository, `crates/everystate`, from
  v0.4.6, called as a library). Measured on version 0.4.3 against 26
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
- **everystate as a Rust library:** done in #134. Its core reaches files,
  the clock and output only through a `Host` trait, so `check` hands it one
  that reads the generated modules and keeps what the model prints; three
  small changes (per-run string table, a cancel hook, no bundled community
  modules) are listed in `crates/everystate/UPSTREAM.md`.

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
- **M4, user promises and slicing.** *Done.* Promises about counters and
  abstracted values, backward slicing from the promise, a report of the slice
  size, manual cuts. Promises are written in one dedicated, typed TypeScript
  file (see the decision table), and `anabasis init` writes the declarations
  it is checked against. Cases 08 (a counter oversold) and 09 (a wallet
  closed with money in it) find their bugs on everystate and TLC alike, and
  their fixed twins pass. Acceptance:
  - two new corpus cases whose bugs only a user promise sees, a counter
    oversold by a read-then-decrement (on a model with no status enum) and a
    wallet closed while a deposit lands (a promise over status and balance
    together), each with twins, `expected.toml`, hand-written
    `expected-ir.json` and a scenario that reproduces the bug on Postgres;
  - on every corpus project, `check` gives each user promise the verdict
    `expected.toml` asks for, violations exactly at the locations it lists,
    zero false alarms on the fixed twins, and the same verdicts and state
    counts on everystate and TLC; the extractor produces every
    `expected-ir.json`, promises included;
  - an expression outside the subset, a field that is not the status or an
    `Int`, an unknown model or a duplicate name in `anabasis.promises.ts` is
    an error at its file:line, and the corpus typecheck covers every promises
    file, so a renamed field fails `tsc`;
  - each user promise is checked on a model built from its slice alone (a
    process that touches none of its fields is not in it), and the report
    gives the slice size and the processes it grew through;
  - editing only a promise, the value bounds or a cut changes that promise's
    slice (`tests/slices.rs`, seen failing with the rule broken), and the
    promises file is one of the files `watch` polls;
  - a cut makes a function's return value any value, so reads that only fed
    it leave the IR and the slice;
  - every new rule of the model has a hand-written-IR test in
    `tests/model.rs`, seen failing with the rule mutated.
- **M5, trace conformance.** *Done.* Instrumentation so integration tests write JSONL,
  and `everystate conform` checks that the real run is a behaviour of the
  extracted model. That closes the loop: the model contains the code, and the
  observed code fits the model ([how](model.md#trace-conformance)). Acceptance:
  - `anabasis init` writes `anabasis.trace.ts`, the instrumentation: it wraps
    the project's Prisma client in a test and records every query when it
    returns (its call stack, its transaction, what it found or changed), and
    `traceRun(fn)` marks one run. The corpus harness imports that same file
    from where the binary embeds it, and every corpus scenario writes the
    trace of both twins;
  - `anabasis conform <project> <trace>` checks each row the trace touched
    against the model of every slice `check` builds (the entity's, and each
    user promise's), on everystate, and exits 0 when every run conforms, 1
    when one does not, 2 on an error. Every corpus trace conforms to the
    model of its own twin;
  - a trace that leaves the model is reported at the first step the model
    cannot take, with the run (entry point), the statement's file:line and
    the call path, what the code saw, and what the model allowed there. The
    gate is seen failing: buggy twins' traces against the fixed twins'
    models (where the fix keeps the lines), and traces broken on purpose
    (a value changed, a step dropped, two steps swapped), and a real trace
    against a model with a transition dropped from its IR, from stored real
    traces in `cargo test`, without a database;
  - nothing in the trace is dropped silently: a query that matches no
    statement of the IR but can change what a model tracks (a create, a
    write of the status or of a tracked field, raw SQL that writes, a query
    with no call site) is an error at its file:line; one that cannot (a read
    nothing depends on, a write of untracked fields) is counted in the
    report; a run whose entry point is ambiguous is an error naming the
    candidates;
  - a trace that needs more concurrent runs or a wider range of values than
    `[check]` is checked on the same model with the bounds widened to fit,
    and the report says so; a row the test made outside the traced code may
    start in any state;
  - each new rule of the model conform runs on (the observed step, the
    initial row) has a hand-written-IR test in `tests/model.rs`, seen
    failing with the rule mutated;
  - CI runs conform on every scenario's traces, own twin and the negative
    pairs, and the step was seen failing on broken code before it was
    trusted.
- **v1.0, a stack-neutral IR (IR v4, issue #28).** The IR, the model and the
  checker speak of entities, states, statements, transactions, isolation
  levels and locks in generic terms; NestJS, Prisma and Postgres enter as
  adapters with a module each ([`ir.md`](ir.md#adapters)). It is a
  refactor: nothing a user sees in a verdict changes. Acceptance:
  - the IR carries `"ir": 4`, and none of its keys or fixed values names a
    framework, ORM or database: isolation levels are the SQL standard's in
    snake case, the advisory lock is a `key` lock, and Kafka and BullMQ
    triggers are `message` triggers whose `transport` says which (a label for
    the report, like an entity's name);
  - every `expected-ir.json` differs from its v3 form only by the version and
    those renames, and a script that applies the renames to the v3 files
    gives the v4 files exactly;
  - no corpus verdict, violation location, offending transition, state count
    (everystate and TLC), not-covered entry or conformance result changes:
    no `expected.toml` changes and the whole suite with TLC is green;
  - `src/adapter/` holds the framework (`nestjs`), data-access (`prisma`)
    and database (`postgres`) adapters, the framework and the database behind
    a trait each (since #146, the framework and data-access traits are gone:
    `adapter/framework.rs` holds a concrete `Framework` backed by a static
    NestJS table and `adapter/table/` exposes `TableAccess` directly); `ir`,
    `check` and the model side of `conform` name no stack, and everything the
    extractor and the trace reader know about NestJS decorators, Prisma's
    names and Postgres' SQL is reached through `src/adapter/`;
  - the database comes from the data-access adapter (Prisma's `datasource`),
    and a database with no adapter is an error naming it, not analysed with
    Postgres' rules (a test shows it);
  - [`ir.md`](ir.md) describes the generic IR and what each of the three
    adapters supplies, and the decision table says how the v1.x patterns
    (several rows and foreign keys, related-row promises, `Decimal`, ambient
    transactions, catch paths, outbox, leases, unique keys) enter v4 by
    adding fields, not by renaming or reshaping these.
- **After v1.** The four product lines above, each a milestone on GitHub;
  what is in flight and what shipped is in the [roadmap](roadmap.md).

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
| How the `promise` type reaches the project | `anabasis init` writes `anabasis.d.ts` (the declarations of `promise` and `cut`, owned by the anabasis version that wrote it) next to a starter `anabasis.promises.ts`; the project includes both in its `tsconfig`. No package to publish or keep in step with the binary, and it works offline. Neither file is application code: the loader leaves them out of extraction | 2026-11-30, M4 |
| Where manual cuts are written | In `anabasis.promises.ts` too, as `cut(Class.prototype.method)` or `cut(fn)`: the same single typed place, so `tsc` catches a renamed function | 2026-11-30, M4 |
| What a cut means | The function's return value becomes any value; its statements are still followed. Reads that only fed the value leave the IR. A cut can only add behaviours, so it keeps the contract | 2026-11-30, M4 |
| Which numeric fields the IR tracks | Only the `Int` fields some user promise names (the slicing criterion); a condition or filter on any other field stays opaque or dropped, which only adds behaviours. A model named by a promise is an entity even without a status enum | 2026-11-30, M4 |
| Value precision | Exact integers in a declared range, `[check] values` in `anabasis.toml` (`[-2, 2]` by default), widened per promise to every literal of its model and one past it (at most 32 wide; a literal left out is named in a note); inputs take any value in it. Like the instance bound, a pass holds within it. A step whose result leaves the range is reported as a note and not followed further, after the promises it breaks are checked on the exact value. A model with no initial state (no row in the range keeps the promise) is an error | 2026-11-30, M4, widened after review |
| When a user promise is checked | On the committed row, after every step: a write in a transaction counts when it commits, so a transaction that checks after writing and rolls back is not a violation. A promise applies to a row that exists; a row nothing creates starts with any values that satisfy it | 2026-11-30, M4 |
| What a user promise is checked on | Its own model, built from its slice: the processes with a statement that writes a field it names (or creates or havocs the row), plus processes holding a constant-key lock, with the status left out when the promise does not name it | 2026-11-30, M4 |
| Where the instrumentation lives, and how it reaches a project | A file `anabasis init` writes, `anabasis.trace.ts` (owned by the anabasis version that wrote it, like `anabasis.d.ts`): `traceClient(prisma, { file })` returns the client to hand the app in a test, and records each query from the innermost client extension, when it returns, before anything that holds the caller (the corpus `Interleaver`); a proxy over the client records the call site and the transaction. Not a wrapper of the corpus harness (users have none), not a package to publish | 2026-11-30, M5 |
| How a run is marked | `traceRun(fn)` around each call a test makes (an `AsyncLocalStorage` scope); a query outside any run is an error. A Nest interceptor that marks HTTP and message handlers by itself is left for later | 2026-11-30, M5, with Israel |
| How a query finds its statement | By its call stack, source-mapped to the TypeScript, matched against `via` and `at`: the innermost frame is the statement, the outer ones a subsequence of `via` (frames the runtime does not show, such as a caller that returns the promise without awaiting it, may be missing; callers outside the IR, such as the test, may be added). The stack of a statement inside an interactive transaction is joined to the stack of the `$transaction` call. A run's entry point is the one process every statement of the run fits | 2026-11-30, M5 |
| What a step observes | Which process, which of its concurrent runs, which statement, its outcome (hit, miss, locked) and the status and tracked values the statement saw or left. Not the model's own variables (`known`, `pc`, the committed copy): those follow from the steps, and logging them would tie the trace to how the model is written | 2026-11-30, M5 |
| What conform checks a trace against | The same model `check` builds from the same slice, plus a record of each step (`step` gains the statement, outcome and values, which it does not otherwise use) and an initial row in any state: a row a test inserted is not code under test. Bounds widened to fit the trace, and said | 2026-11-30, M5, with Israel |
| Rows | Every row of an entity some query found or changed is checked on its own, as the tracked row: statements on other rows leave the run, as they leave the model | 2026-11-30, M5 |
| Where a transaction's commit goes in the trace | At its last statement, as the model folds it there; a transaction that creates the row also gets the model's pause at its commit | 2026-11-30, M5 |
| Failures the code does not show (serialization, deadlock, unique violation) | The run stopped before the transaction (or the statement), as in the model: its statements leave the trace, and the report notes it | 2026-11-30, M5 |
| What the promise of `32-refund-unique` sums over (#41) | Per refund, not per payment: `Credit` rows of a `Refund`, at most its amount. A sum per payment of refunds keyed only by the provider's refund id cannot hold in any twin: two distinct refunds may add up past the payment unless the code caps them, and a cap also stops the duplicate, so the unique key would not be the fix. The fixed twin's key is `@@unique([refundId])`, the foreign key, not the provider's refund id: only a key on the foreign key tells the model that a refund has one credit (a key on a copied field would need that field never to change, which the IR does not know) | 2026-12-01, #41 |
| Which unique keys the model reads (#41) | A related row's key that is its foreign key alone: the model counts the related rows on the promise row and a create fails or skips when that count is not 0. Any other key may let a row in whenever it runs, and a create sees the committed count only, not another run's uncommitted row nor its own pending one (Postgres would make it wait, or fail it): both only add behaviours. Outside related rows a create may already insert nothing and go on, which covers a skip; #45's plain counts count a create that may skip in all their counters or none; an `upsert` skips on its own key. A `@@unique` with an argument we do not know (a partial index) is no key Alternatives: per-value bookkeeping of every key in every model (a new kind of state for every entity, for no corpus case), or composite keys counted per literal value (no case needs it yet) | 2026-12-01, #41 |
| How a promise relates several rows (#39) | A promise with a second parameter, `(a, b) => ...`, holds for every two different rows of its entity and may compare their ids and foreign keys; `anabasis.d.ts` declares `promise` with `(row, other)`, so a one-parameter promise still type-checks. Models that need it hold `[check] rows` rows per entity (2 by default), with symmetry over rows and concurrent runs. Count, sum, for all and exists over related rows (#40) are later terms of the same grammar. Alternatives: wait for `count(...) <= 1` from #40 (blocks the fronts that depend on #39), or a promise on the parent row (`Seat`) over its children (needs aggregates too) | 2026-11-30, v1.x |
| How the output formats are versioned | Each JSON document opens with a field named after its format holding its version (`ir`, `check`, `conform`, `watch`), as the IR already did; the version goes up on any change to the shape, an added field included, never on free-text wording ([formats.md](formats.md)). Not one number for all formats (they change apart), not semver strings (nothing to say beyond "same shape or not") | 2026-11-30, v1.0 (#20) |
| What a SARIF log holds | One result per violation at its line (one per write, its transitions as `codeFlows`), not-covered entries as warnings, notes on an entity or promise as `note` results (rule `caveat`), and the whole JSON report in the run's `properties`, so nothing the text report shows is missing. User promises are rules `promise/<name>`. Paths relative to the git repository's root. `--changed` with SARIF is refused: code scanning would close the alerts of the entities not checked | 2026-11-30, v1.0 (#18) |
| Where the SARIF proof runs | A workflow on pull requests from this repository only, on buggy cases 02, 06 and 09 and a fixture; not on `main`, where the planted bugs would stay open alerts in the Security tab | 2026-11-30, v1.0 (#18) |
| How a model holds several rows (#39) | Only the model of a promise over two rows holds several (`[check] rows`, 2 to 4): its rows are slots, and a run picks which slot each row it names is when it starts, so no action names a slot and the model stays symmetric. Relations are ids among `rows` model values (N rows of each other entity); a relation read through another entity's row is a fixed function when nothing writes it; a read whose whole filter the IR keeps finds nothing only when no slot matches; a lock on another entity's row is a lock on its id. Every other model keeps one row and its state counts. Alternatives: several rows in every model (multiplies every corpus model's states for promises about one row), ids as integers (no symmetry over them: 1,060,410 vs 20,592 states with 3 rows) | 2026-11-30, #39 |
| Symmetry (#23) | On by default (`[check] symmetry`): the runs of each process, the slots and the ids are model values in one `SYMMETRY` set (all their permutations at once). Off for `conform`, whose trace names runs. everystate and TLC agree on the counts with it | 2026-11-30, #23 |
| What `conform` does with a promise over two rows | Lists it as not checked: conform follows one row at a time, and pairing rows of a trace is its own work | 2026-11-30, #39 |
| Where the states grew (#23) | Read from the model, not the run: the row bound, the runs, symmetry, and the local states one run of each process can be in (statement nodes times the values of each local field), largest first, in every report | 2026-11-30, #23 |
| How a field test checks one entity at a time | `anabasis check --entity NAME` (repeatable): the other slices are listed as not selected, and the exit code speaks of the checked ones. A whole project's check gives no partial result, and on real code it does not finish | 2026-11-30, v0.6 |
| Where field-test findings come from when no full check finishes | A diagnostic (`docs/field-test/diagnose.py`, `examples/check_ir`): each entity's IR without the processes that only havoc it. It drops behaviours, so it is never a verdict: its findings of `terminal-is-final`, `no-stale-transition` and `follows-transition-table` are findings of the full model too, and `no-dead-state` is left out | 2026-11-30, v0.6 |
| What counts as a false alarm | A finding whose behaviour cannot happen (made by the model) or happens but is meant by the code or harmless (intended: an admin endpoint, a sync, an undo, a race that writes the same status again, a wrong terminal guess). Measured per location on modeled code and per finding; findings at a havoc are unsupported patterns, counted apart as noise | 2026-11-30, v0.6, after review |
| False-alarm target | Set, not measured: none made by the abstraction, and at most 20% of the flagged writes on modeled code (measured: 1 write, and 27.8%; per finding 19.4%). The next field run also aims at a full-check verdict on half the entities within 120 s, with unsupported findings at most 25% of the full check's | 2026-11-30, v0.6, after review |
| How a promise names related rows | `rows<Model>(where)` with `.count()`, `.sum(c => c.field)`, `.every(test)`, `.some(test)`, declared in `anabasis.d.ts`: one typed entry point that reads like an array, so `tsc` checks the child's fields and the filter. Not one function per aggregate (`count<Model>(where)`), where `sum` would need a second type argument TypeScript cannot infer next to an explicit one. The corpus cases keep money in `Int` cents, so #40 does not wait on #38; `sum` over `Decimal` comes with it ([model](model.md#related-rows)) | 2026-11-30, v1.x (#40) |
| How a model holds the related rows of a promise (#40) | Not as rows: as one number per term on the promise's row (how many related rows pass the filter, or their total), with the IR rewritten so that a related create adds to it, a related write moves it when the IR can tell, and a `count`/`aggregate` of exactly one term reads it ([model.md](model.md#related-rows)). Alternatives: the slots of #39 for the related entity plus the parent's own row (two entities with state in one model: a rewrite of the generator, and states multiplied by the row bound for promises that only count) | 2026-12-01, #40 |
| What a rewritten related write locks | Nothing: the database locks the related row, not the promise's row (Postgres' key share blocks only `FOR UPDATE` on the parent). In a transaction its change is the run's own until the commit, which then is a step of its own: two runs may hold pending changes of one number, and folding the commit into the last statement would hide two counts before either commit (seen: case 31's buggy twin passed). A take from a count inside a transaction is a havoc of the row | 2026-12-01, #40 |
| Two models of related-row counts (#40 after #45) | #45 checks plain counts (`rows(...).count()` with only the key) with its counters; #40 rewrites the IR for a promise with a filter, a sum, `every` or `some`, all its terms included. Unifying them (one rewrite, or counters with filters) is follow-up work; a promise mixing #40's terms with `calls` is an error at its line until then. Chosen to merge without moving #45's verdicts | 2026-12-01, #40 |
| What `conform` does with a promise over related rows | Lists it as not checked, as a promise over two rows: a trace shows the related rows one by one, and summing them into the model's numbers is its own work | 2026-12-01, #40 |
| Liveness promises (#26) | Not a form of their own. Both checkers support liveness (everystate 0.4.4 `PROPERTY` with `WF_`/`SF_`, exit 13 and a lasso; TLC 1.7.4 too, with our `VIEW`; seen giving the same verdicts and state counts on case 41). But in this model a run may die between statements and nothing has to start a run, so a liveness promise (`!holds ~> holds` under fairness on runs in progress) and quiescence (an invariant on states with no run in progress) have the verdicts of a `promise` on the committed row whenever every run in progress may die; a bound on deaths (the prototype's one per behaviour) would differ only by assuming what the code does not give. Crediting a cron's repair needs it to reach the row for sure, and its reads and writes may miss: fairness on a cron's paths was unsound (review), and an outbox consumer lacks declared redelivery. The liveness promise is that `promise`; a form that credits repairs waits for exact reads and writes in one-row models and declared retries ([model.md](model.md#promises-about-what-happens-later)) | 2026-12-01, v1.x (comment on #33) |
| What `--changed` compares with | The merge base of REF and `HEAD`, from a copy of the whole tree made through a temporary index (the repository and its worktrees are not touched). Unchanged entities are listed, not reported; a base that cannot be read, or holds a submodule inside the project, means checking everything | 2026-11-30, M3 |
| Stack-neutral IR (v4) | Renames only: isolation in the SQL standard's names in snake case, the advisory lock a `key` lock, Kafka and BullMQ triggers `message` triggers with `transport` and `channel` (an unnamed transport leaves `transport` out). `status.enum`, `fields`, `generated` and the `uncovered` texts stay: they are generic already, or quote the user's code. Every `expected-ir.json` is its v3 form with the renames ([ir.md](ir.md#what-changed-from-v3-and-why)) | 2026-11-30, #28 |
| What `isolation` records | The level the database runs, not the spelling the code used: the data-access adapter reads the level asked for, the database adapter gives its default for none and the level it really runs (Postgres: `ReadUncommitted` is `read_committed`, `Snapshot` is `unknown`). The model needs no adapter: only `serializable` is atomic, under the standard's meaning | 2026-11-30, #28 |
| Where the database comes from | The data-access adapter's schema (Prisma's `datasource` `provider`). A provider with no database adapter, or no datasource, is an error naming it: before v4 a MySQL or CockroachDB schema was checked with Postgres' rules in silence, which could pass a race. Undo: map those providers to `POSTGRES` in `adapter::prisma::database` | 2026-11-30, #28 (comment on #33) |
| Where the adapters sit in the code | `src/adapter/`: `nestjs` behind `Framework`, `postgres` behind `Database`, `prisma` (schema, names, datasource) as plain functions; the Prisma call layer stays in `extract/prisma.rs`, since it walks the interpreter's values. The data-access trait waits for a second library (v2.1) to show the seam; `check` and the model side of `conform` take no adapter; `conform`'s trace reader takes the `Database` | 2026-11-30, #28; replaced by the next three rows (#66) |
| The data-access trait (`DataAccess`) | Pulled forward from v2.1 so call resolution (#66) is generic: the interpreter asks the adapter whether a package import is its client class, what an import, a member of its namespace or an accessor on its client is, and hands every call on a value the adapter made (client, model accessor, namespace, a tagged template) to it; the safety nets ask it the shape of a call. The Prisma call layer moved from `extract/prisma.rs` to `adapter/prisma/calls.rs` unchanged, messages included. The ambient transactions of #37 (async-local storage) stay in the interpreter, which is generic, except the one data-access fact they need: which client method opens a transaction around a callback (`DataAccess::opens_transaction`, Prisma's `$transaction`); the ambient client's handle is resolved by the interpreter before a call reaches the adapter. Alternatives: wait for a second library (the plan of #28), which would have left #66, #36 and #37 adding Prisma names to the interpreter; a trait over syntax only (method names), which cannot say what a call writes. Undo: move `calls.rs` back and call it directly | 2026-11-30, #66 PR 1; superseded by #146 |
| How the framework answers dependency injection | `Framework::module` reads a module declaration (NestJS: `@Module`, `@Global`), `Framework::injection_token` the token a decorator names (`@Inject`), and `Framework::providers(graph, token, into)` answers with a set, nothing, or "cannot say"; the extractor resolves the expressions to tokens (a class, a string, a constant) and builds the values. NestJS scopes a lookup to the modules where the container builds the class (own providers, else exported by imports through re-exports, plus global modules; the union over several homes), and says nothing for a class no module holds or when part of the graph cannot be read (a spread, an import that is not a module it reads, a module class with a static method). Where the adapter cannot say, for a field without `@Inject`, or for a `useExisting`, `useValue` or `useFactory` provider, the declared type decides as before. Package dynamic modules are assumed not to bind the project's tokens. Seventeen cross-review rounds found fifty-three ways earlier versions gave a precise but wrong set: fields without `@Inject`, classes no module holds, constant imports, aliases, factory-built instances; modules through a barrel, a parent constructor's parameters under a subclass constructor, a parent's dependencies scanned in the parent's module; a decorator of the project's own naming a token, an empty `@Inject()` on a field; a class a factory or value also builds, an export written as a provider object; a project module handed to a package's call, an inherited `@OnEvent` or lifecycle method checked only with its declaring class's module. `super` resolving the parent's dependencies in the parent's module, the cache of what a function reaches shared between classes of `this`; an injection decorator other than `@Inject` (a project's from another file, a package's such as `@InjectRepository`), a module decorator the adapter cannot see (an alias, a re-export); an instance a constant holds handed out by a value or factory provider; a `useClass` or controller written as an expression the extractor cannot resolve, which may be a class's real home; a factory or value that calls anything; a constant alias of a class as a token; a project class handed to a package's module; classes the framework builds outside providers (guards, interceptors, pipes, filters, middleware). Round eleven (seven more, all a class or a binding reaching the container by a path the list of known patterns missed) replaced the list with an allow-list over every reference of the project: a project class named as a value keeps the graph's answer only inside the metadata of a module or injection decorator, as the target of `new`, as a parent class or as the object of a static member; anywhere else it counts as built by code or the framework. The module decorator used other than on a class, or a `{ provide }` object outside a module decorator, leaves the graph incomplete; round twelve made it refuse what it cannot resolve rather than pass it: a project import it cannot follow to its declaration (a namespace, a barrel), `require` and `import()`, a dynamic module written inline (`{ module: AppModule, ... }`), a module on a class the graph does not read (anonymous, inside a function), and a provider with several `use...` keys. Round thirteen: a module class handed anywhere but straight to a package's call (`NestFactory.create(AppModule)`) leaves the graph incomplete, and a constant is a token only when it is a unique `Symbol(...)` or reduces to a string. Round fourteen: metadata written by hand (`Inject` or `Module` called other than as a decorator, `Reflect.defineMetadata`, `SetMetadata` with a key the container reads) leaves the graph incomplete, and so does a factory or value that names a class other than to `new` it. Round fifteen stopped matching names: any use of `Reflect`, `__metadata` or `__decorate` other than reading metadata, a metadata writer (`SetMetadata`) used other than by a call, and `Global` used other than directly leave the graph incomplete; a class with a class decorator the project defines is built; an injected field the code assigns anywhere keeps its declared type. Round sixteen: a class the code builds with `new` anywhere outside the graph's metadata counts as built (its own dependencies are not the container's), and so does a class with an ancestor that declares an injection (NestJS inherits them by the prototype chain). Round seventeen fixed the root of the code-built cases: an instance carries whether the container was seen building it in a module the graph reads (an entry point, a provider the graph answered with); one the declared type of a field gives (the old rule) was not, so its dependencies keep their declared types at every level. And a string or constant token, in a module that imports a package's module (which may bind it too), is Unknown unless the module binds it itself. Every one of them was closed by narrowing: where the graph might be wrong it says nothing, and the old rule by declared type applies, so the narrowing cannot change a result that `main` gives. A configured ambient client keeps its handle whatever the module binds (round eight; only precision was at stake). Each has a test in `adapter/fakes.rs`, seen failing on the version before its fix. Alternatives: the union of every module's bindings (simpler, less precise); keeping the type rule in the interpreter (what #66 must replace). Undo: `injected` falls back to `value_of_type` alone | 2026-11-30, #66 PR 1 |
| Values with several targets | `Value::OneOf`: one of a set of values the code does not choose between. Member access maps over it (`this` of each method is its own alternative), and a call runs each alternative in an `if` with an opaque condition, the last one in the final `else`: the IR shape v4 already has, so no IR change. In PR 1 only a set of providers makes one; #66's resolution adds the rest. Alternatives: a new `choice` operation in the IR (needs a version bump and model rules for a shape `if` already covers). Undo: build `Unresolved` instead of `OneOf` | 2026-11-30, #66 PR 1 |
| How v1.x patterns enter v4 | By new fields and operations, never by renaming these: several rows per entity (#39) add `relations` (field, target entity, referenced field) and a row bound in `anabasis.toml`, and `row` gains a selector by a foreign key or a composite unique key (the row object already maps fields to names); related-row promises (#40) add aggregate terms to `holds` (`count`, `sum`, `all`, `exists`, each with the entity, the relation and a `where`); `Decimal` (#38) adds a `type` to each entry of `fields` (`int` when absent, `decimal` with a scale; values stay integers, scaled); unique keys (#41) add `unique` to the entity and a duplicate-key outcome to `create`; enum discriminators (#36) add enum fields to `fields` with their values, and compare-and-set adds a `where` against a bind; ambient transactions (#37) are a `transaction` with `wrapper` (a configured wrapper kind), and catch paths a new `try` op with `body` and `catch`; outbox (#45) adds to a `message` trigger the entity whose create sends it, matched by `channel`; leases (#46) add a clock value; a `delete` op (the research note) replaces the `havoc` of a delete. Readers deny unknown fields, so each addition bumps `ir`, and old fields keep their meaning | 2026-11-30, #28 |
| Refinement of a user promise's model (CEGAR, #24) | A violation that only an uncommitted value outside the range raised widens the range computed values are followed in (by its width on each side) and checks again, at most 3 times. A refined verdict is kept only from a model that stopped at no value (a stop that keeps the promise would hide a later commit, found in cross-review); otherwise the unrefined verdict stands, with a note. Chosen values (inputs, unknown values, havoc, first rows) keep the declared range, or refinement would never end. Each round is in the report ([model.md](model.md#refinement)) | 2026-11-30, v1.x |
| Refinement of filters the IR dropped | Not in #24: the IR does not keep a filter on an untracked field, so there is nothing to reintroduce. It comes after the neutral IR (#28) and related filters (#42) carry them, with a corpus case of its own | 2026-11-30, v1.x |
| How a consumer is tied to an outbox | Declared in `anabasis.promises.ts`, `delivers(Consumer.prototype.handle, outbox<Row>(m => ...))`, not inferred from a relay: the relay is often a change-data-capture connector with no code to read. The outbox names the row a message is about by a foreign key. A consumer with no such line stays free (#45) | 2026-12-01, v1.x #45 |
| How a promise counts calls to an outside API | `calls(Client.prototype.method, c => ...)`: each call is an event, after the method's own statements, on the row one argument field names, counted per value of at most one other argument field compared with a field of the row; no rollback undoes a call (#45) | 2026-12-01, v1.x #45 |
| How a promise counts related rows, before #40 | #40's form, `rows<Child>((c) => c.fk === p.id).count()`, built here for `.count()` only, as a committed count on the model of the promise's row (a create counts when its transaction commits). A model with a count keeps the status, which decides when a counted row is made or a call is made (#45) | 2026-12-01, v1.x #45 |
| How the npm package brings the binary | `optionalDependencies` on one package per platform (`@israelaraujo70/anabasis-linux-x64`, ...; scoped since 0.7.2, see below), each holding one binary, as esbuild and Biome do; the `anabasis` package is a launcher. No download at install time: it works with `--ignore-scripts` and pnpm's blocked install scripts, offline from a lockfile, and npm checks each tarball's integrity. The binaries are checked against the SHA-256 their build recorded before they are packed | 2026-11-30, v1.0 |
| everystate: bundled or a separate install | The npm package depends on everystate at the exact version CI runs (0.4.4) and hands its native binary to anabasis through `ANABASIS_EVERYSTATE`: one `npm install` gives a working check. Its binary is not copied into ours. `cargo install` and the archives leave it a separate install at the version the README names | 2026-11-30, v1.0 |
| Linux binaries | Static musl (`x86_64` and `aarch64-unknown-linux-musl`): one binary runs on any glibc and on Alpine. The code has no C dependency | 2026-11-30, v1.0 |
| How a promise about a step is written | `step<Row>(name, (before, after) => ...)`, next to `promise` in `anabasis.promises.ts`: checked on every step that changes the committed row (a transaction is one step); a create is not a step. A separate function, not a `promise` with two rows, so `tsc` and the reader see which form it is | 2026-11-30, #43 |
| How a promise asks about history | `ever(row, (r) => e)`, a function imported from `anabasis.d.ts` like `promise` (first a callback parameter, `(j, ever) => ...`; changed when #39 gave the second parameter to promises over two rows, which made `(x, y)` ambiguous): true when `e` held on some committed row since the create, up to the moment `row` is about (now; `before` in a step, where `ever(after, ...)` is refused); a nested `ever` names its own function's row. One boolean per `ever`, per row, only in the models that use it; not in a promise over two rows, whose model keeps no history | 2026-12-01, #43 |
| The history of a row nothing creates | Any history that agrees with its row: its past is unknown, and a made-up empty past could hide a violation | 2026-11-30, #43 |
| Fields a promise does not name but a kept write tests | They join the promise's model with their writes, until the set closes (backward slicing). Corpus case 35: the fix keeps a count of cancels and tests it in the retry's `where` | 2026-11-30, #43 |
| How #43 enters the IR | IR v10 (on top of #38's v9): `kind` on a promise, `row` on a field term in a step, `{"ever": e}` in `holds`, and `fields` grown by the filters of writes that change what a promise names. Added fields only; the version goes up as `docs/formats.md` asks | 2026-11-30, #43 |
| History across code the extractor cannot follow | No rule of its own: such code names no row, so it can run again from any state, and whatever rows it could pass through in one step it passes through in several. A rule that let each `ever` turn true at a `havoc` was written, and no model told it apart, so it was removed | 2026-11-30, #43 |
| Which step promises are accepted | Only one that holds whenever `before` and `after` are the same row; any other is an error at its line. The model sees a step only when what it holds of the row changes, so a write of other fields could break such a promise unseen (cross-review: `after.version > before.version`). Each comparison and each `ever` is read as an independent truth value: it may refuse a promise that holds, never accept one that does not | 2026-11-30, #43 |
| Providers (#22) in a step or inside `ever` | Not accepted: the model keeps no history of what a provider did, so only a `promise`, outside `ever`, reads it | 2026-11-30, #43 |
| A field only a filter brought in leaves the range | The promise is checked again without such fields, as if their filters were not there, and the report says so. Not following past the range would lose the steps after it: an optimistic-lock `version` in a write's filter turned a status-only violation into a pass (second cross-review) | 2026-11-30, #43 |
| How an ambient transaction is configured | `[transactions] wrappers` keeps the function that opens it (`runInTx`); a new `[transactions] ambient` names the injected clients (`Db`) that route each call to the transaction held in async-local storage. A wrapper whose callback takes no client is ambient: statements through an ambient client inside it join the transaction; a statement through the plain client inside it runs outside it and is havoc, as inside any transaction. No new IR: it is a `transaction` with `wrapper`. The wrapper's body must be the one shape modeled (`if (store.getStore()) return work(); return prisma.$transaction((tx) => store.run(tx, work), options)`); with one constant `AsyncLocalStorage` as both stores and `work` never reassigned; any other is havoc, since reading an arbitrary body would mean modeling async-local storage (review found bodies that run `work` twice, outside the store, or join on another store). That the proxy reads the same store is what `[transactions] ambient` vouches for Not a separate `[transactions.ambient]` table with its own runner list: the runner is a wrapper like any other, and one list of wrappers is one place to look | 2026-11-30, #37 |
| A `try/catch` around non-database calls | When the `try` block reaches no database statement and does not leave early (`return`, `break`, `continue`) or declare a `var` (it outlives the block), the catch is an `if` with an opaque condition (the caught error is unknown); otherwise havoc and a not-covered entry at the `try`, as before. Not the `try` op the IR v4 decision foresaw: with nothing of the database in the `try`, "the catch runs or not" is exactly an opaque `if`, so the model needs nothing new and the IR stays v4. Deciding which statements of a `try` that also touches the database ran before the throw stays out: it needs a model of partial execution | 2026-11-30, #37 |
| How a provider, queue or webhook is declared | In `anabasis.promises.ts`, typed against the code: `provider<Row, Outcomes>(name, outcomes)` is what the outside system did with each row (phantom state, decided once), `answers(p, fn, row)` and `callback(p, fn, report)` link a call and an entry point to it, `assume(p, 'honest')` says it reports only what it did. Nothing declared stays adversarial; "may arrive twice" and "out of order" need no declaration (the model already does both). Not `anabasis.toml`: the links name functions and fields, which `tsc` should check | 2026-11-30, #22 |
| Case 39's planted bug | Not the brief's "credit on any FAILED, even after PAID": under an honest provider whose outcome is decided once, a FAILED never follows a PAID, so that buggy twin would pass with the assumption. The bug is taking no answer (a timeout) for a decline, which an honest gateway allows ([#33](https://github.com/IsraelAraujo70/anabasis/issues/33)) | 2026-11-30, #22 |
| How the model holds a provider | One variable `did` with a field per provider: nothing yet, then one outcome, set by an action of the provider's own, once, at any moment, after which a user promise is checked too. An honest callback for the tracked row starts only after that and carries it; an honest answer is it or nothing; anything else (not honest, another row, a row the extractor cannot name) is any value. In `conform` the action is left out and `did` is chosen at the start ([model.md](model.md#providers-and-declared-assumptions)) | 2026-11-30, #22 |
| Case 39 names its payment by a client-chosen id | The IR has no name for the row a `create` returns (`payment.id` after `create` is `"?"`), so the answer to the charge could never be about the tracked row and the honest gateway would stay adversarial. A client-chosen id (an idempotency key) names it by an input; naming created rows belongs with the precision work of #36 | 2026-11-30, #22 |
| IR v5 for providers | Additions only (`providers`, `callback`, `ask`, `outcome` conditions, provider terms), bumped as `docs/formats.md` asks; other v1.x fronts bump again on top | 2026-11-30, #22 |
| How `Decimal` fields are modeled | Scaled integers: a `Decimal(p, s)` value is an integer number of `10^-s` units, exact for Postgres addition and subtraction, with the `Int` machinery (range in units, widened to literals). Not sign only: it cannot follow a `.lt` test followed by a decrement, so the fixed twin of case 27 would be a false alarm. Not both: sign as a fallback is left to refinement. IR v5 adds `"type": "decimal"` and `scale` to `fields`, as the v4 row above planned, but keeps literals exact (`{"dec": "0.5"}`), not in units: a literal compared only with an input has no column to take a scale from, so the model converts it. One unit per promise (fields of different scales in one promise are an error). Off-grid inputs (more places than the column) are a declared bound, said in the report; `.plus` and `.minus` are followed exactly; multiplication, division and rounding are `"?"` plus `uncovered`. Conform counts in the gcd of the values a trace shows, which only removes runs ([model](model.md#user-promises)) | 2026-11-30, #38 |
| How a lookup in a constant table indexed by a value the model does not hold is read (#44) | Split the run on the table's keys, one opaque branch per key, and fold the rest with that key's value; an index from an input also gets a branch where the lookup is `undefined` (the field is left alone). Joining the values would lose the tie between two lookups and a later test of them, and false-alarm | 2026-11-30, v1.x |
| What case 36 checks while promises are one row per entity (#44) | `no-dependents-before-done`: a step not DONE has `dependentsCreated = 0`, written in the same statement as its status, the one-row part of "a step exists only after its prerequisite is DONE". The whole promise waits on #39 and #40; the scenario checks it on Postgres | 2026-11-30, v1.x |
| How a lease is declared | `lease<Row>(name, (r) => r.takenAt, ms)` in `anabasis.promises.ts`, which gives two promises, `<name>/after-expiry` and `<name>/fenced`. One declaration of the lease, not two `promise` calls with a step vocabulary (#43 covers steps in general); the token is how the code keeps the promise, not part of it, so it is not declared ([model](model.md#leases)) | 2026-11-30, v1.x (#46) |
| When a lease is lost | When another run takes it over, not when it expires: a worker past its lease that nobody replaced may still write. Expiry only decides when a takeover is allowed | 2026-11-30, v1.x (#46) |
| How the model keeps time | An abstract clock that only moves forward: the time field holds a level, how many of the waits the code and the lease compare with have passed since its stamp. Time passes where a test reads it (a level grows by any amount there), and the row grows with a stamp the same step read. Comparisons it cannot read are opaque and not covered ([model.md](model.md#leases)) | 2026-11-30, v1.x (#46) |
| Which integers a lease's model tracks | Every required `Int` of its entity, not only the ones a promise names: the token that fences a takeover is the code's, not the promise's, and the model must compare it. Simpler than slicing by the filters of the slice's writes, at the cost of state on wide entities | 2026-11-30, v1.x (#46) |
| The fencing token of case 40 | The delivery's attempt number, which the broker raises on every redelivery, written on the take and required in the finish's `where`. Not one more than the row's token read back from the row `update` returned: the IR names no field of a write's result, a precision gap of its own (#36) | 2026-11-30, v1.x (#46) |
| Which app calls make a generated id (#36) | A call of a random id generator imported from a known package (`uuid`'s `v4`/`v7`, `randomUUID`, `nanoid`, `ulid`, cuid2's `createId`), written in the create's `data` itself. Not local helpers (the extractor would have to trust their body), not values in a variable (a run could use the id before the create) | 2026-11-30, #36 phase A |
| What case 24 checks for #36 (#36) | A promise over one row that reads `type` as a discriminator (`type !== DEBIT \|\| feesBooked <= 1`), on a counter the debit keeps; the count of FEE rows per debit is #40's, on the same scenario | 2026-11-30, #36 phase A |
| Compare-and-set (#36) | A write whose `where` sets the status to a read's status is `where: {"same_as": bind}`: it matches only while the row has the status that read saw, and is guarded. Only when nothing else in the filter speaks of the status; otherwise the filter is what it was (dropped), which only adds behaviours | 2026-11-30, #36 |
| Rows found only after a write (#36) | `set_later` (IR v7): an optional unique field with no default that no create sets; a statement finds the row by it only after a write gave it a value (`sets`), counted when the write lands. A create that sets it, opaque `data`, raw SQL on the table, `havoc`, or a lookup by it other than a unique `where` (where `null` is `IS NULL` and `undefined` drops the filter), a unique `where` that gives another unique field too, or a relation storing its key in the field (`connect`) drops it from the list; all three found in review. A required field is not one: Prisma refuses a create without it | 2026-11-30, #36 |
| Enum discriminators (#36) | An enum field a promise names is in `fields` with its `values`; the model holds the value's position, so the integer machinery of M4 (tests, filters, creates, the range) applies unchanged. Compared only with its own values, by `=` and `!=` | 2026-11-30, #36 |
| Mappers (#36) | Followed by the interpreter like any project function, object-literal methods included (they were ignored); a value handed to a project function stays known when the parameter that receives it is neither written nor handed on there, and a method call on an object literal is not handing it on when the method never reads `this`. A callee is trusted only as a function with a body that is not reassigned and reads neither `arguments` nor `eval`, or as a method of a `const` object literal every reference to which reads members, with no method reading `this`, no getter, setter or computed key, and no `import()` of its module; a class's static methods never (six review rounds kept finding new ways to replace one: decorators, accessors, inheritance, a later member, a merged namespace); a method that calls back with the value hands it on, and a file that calls `eval` keeps nothing known A call awaited inside another call's arguments is awaited | 2026-11-30, #36 |
| Locks on a parent row (#36) | `FOR UPDATE` of a parent row by a required foreign key read from the tracked row (`payout.transferId`) is a `lock` `key` whose row part names that row, so the single-row model (where the built-in promises run) keeps it with the key rules it already has; no IR change. Only when the key is one parent for good: required, read by a read that throws when it finds nothing, and nothing may change it (a write, `connect`, opaque `data`, raw `UPDATE`, `havoc`, or a write of the parent's referenced column, direct or nested, which cascades, make it `"unknown"`); never with `relationMode = "prisma"`, where the database keeps no foreign keys (these last conditions found in two review rounds). Trace conformance reads it as a step of the row whose foreign key the query was given. Case `48-payout-parent-lock`: case 31 (#40) puts its lock on the promise's own row, so it does not exercise this | 2026-12-01, #36 |
| How a baseline names a finding (#47) | Promise, entity, file, the function that holds the write, and the transition; a dead status by its name and kind. No line or column, no hash of the code: moving code keeps it known, and the file reads well in a pull request. Entries count, so a second identical write is new ([format](formats.md#the-baseline-of-known-findings)) | 2026-11-30, v1.x |
| Baseline entries no longer found (#47) | Reported, not a failure: fixing a bug must not break CI. `--update-baseline` drops them | 2026-11-30, v1.x |
| Baseline in SARIF (#47) | `baselineState` `new` / `unchanged`, an `external` suppression on known results, and a `partialFingerprints` entry with the line-free name on every result | 2026-11-30, v1.x |
| Findings at code the extractor cannot follow, in the baseline (#47) | Named `opaque = true` (a finding at the place of a not-covered entry): an ordinary entry never accepts one, and the file shows that such an entry accepts whatever that code does. Not refused outright: a project with raw SQL it cannot change would never get a green CI. From the cross-review | 2026-11-30, v1.x |
| How a baseline names the function of a write (#47) | The chain of named functions around it (`Class.method/inner`), with `static`, `get`, `set`, `#private`, `(default)`; anonymous callbacks skipped. From the cross-review: the innermost name alone made two local `apply` functions one | 2026-11-30, v1.x |
| A state promise for "a job starts only while its queue is ACTIVE" (case 33) | `paused-queue-runs-nothing` on `Queue`: a counter of running jobs, which a pause requires at 0 and a claim raises. A two-row state promise cannot stand in for the step promise: a claim that saw ACTIVE may commit after a pause, and a claim before a pause reaches the same state; the step itself is #43's | 2026-11-30, v1.x (#42) |
| A promise on a child row reading its parent | Through the to-one relation, `j.queue.status`, typed `promise<Job & { queue: Queue }>` (the generated `JobGetPayload` alias would need a `type` declaration the promises file does not allow); one required relation, its status only; enters with #42 because it is the same related-row read as a write's relation filter. Promises over a parent's children (count, for all) stay #40's. The model holds the parent as one more row, `par`, in the row functions of #39 (not a second set of variables), so every rule of locks, commits and rollbacks applies to it unchanged | 2026-12-01, v1.x (#42) |
| A write that changes nothing tracked, by unique row (#42) | A row lock in the IR (`throws` for `update`), when nothing else in its `where` can keep it from matching and its `data` surely sets a column (an inline literal, `new X()` or template, not an object, which may be `{ set: undefined }` or a nested write; the cross-review measured that Prisma sends no `UPDATE`, and takes no lock, for `{}` or all-`undefined` data): a claim that stamps its queue to serialize with the pause needs that lock, or the model reports a write skew the code does not have. Not every such write: one with a status or number filter locks only when it matches, and one whose data may set nothing stays out (case 03's shorthand `{ failedLogins }`), which only adds interleavings | 2026-12-01, v1.x (#42) |
| A job made before its queue (#42) | Not in the model: the tracked row is created only while the related row exists for the creating transaction, the foreign key's rule. Without it, a claim could lock a queue that does not exist yet and race with the pause, a behaviour Postgres forbids | 2026-12-01, v1.x (#42) |
| When a write's relation filter reads the related row | At the statement's snapshot, as a step of its own before the write, unless the transaction already holds that row's lock: Postgres neither locks the row an `EXISTS` reads nor reads it again after waiting for the written row | 2026-11-30, v1.x (#42) |
| A model over its budget (#92) | Stopped (a second invariant on the checker's distinct states, and a deadline that kills it) and reported as `too-large` on every promise of the model, with no findings: what a partial exploration found is not a verdict, and a dead state it did not reach is not one either. `check` exits 1 on a violation, else `[check.budget] exit` (3 by default, never 0) on a model too large. Defaults: 60 s and 5,000,000 states per model, 100 s for the check, so the check fits a job of two minutes. Alternatives: keep the violations found before the stop (sound, but a mixed verdict per model and dead states to exclude), the checker's own limits (everystate has none for states), a pass with a note (breaks the contract) | 2026-12-01, v1.x (#92) |
| A declared scope of entry points (#102) | `[scope]` in `anabasis.toml`, `include`/`exclude` patterns by class, method, route or trigger kind, applied to the processes before slicing; the IR keeps every process (the scope is an assumption of the check, not a fact about the code). Each slice carries the processes out of scope its unscoped slice keeps, and every verdict reports the counts and those processes, `writes` or not; check report v7. A pattern matching no entry point is an error. Alternatives: scope in the IR (`extract` would depend on a check option, and `conform` would see traces of processes the IR lacks); dropping excluded processes silently (breaks the contract); listing only excluded writers (an excluded lock can serialize writers in scope) | 2026-12-01, v1.x (#102) |
| Havoc-only processes (#101) | The processes of a model whose statements are only havocs outside a transaction, whose steps only run them, and that can take every step from idle back to idle, run as one per shape; its events are raised at every place it stands for (`Places` in the module), and the last step of a trace is shown as the process the event is at. Same behaviours both ways (`model.md`). Not in a lease's model (a havoc may take the lease for its run) nor in `conform` (traces name every process). Alternatives: one chaos action outside any process (needs its own step encoding and trace text), dropping duplicates by place only (loses places), keeping them and relying on the budget (no verdict on real projects) | 2026-12-01, v1.x (#101) |
| Paths past opaque tests, havoc-only processes that throw (#106) | An opaque test that narrows nothing is left out of a step and the paths from each point of the code are computed once (memoized), keeping each once in first-met order: same transitions as enumerating every way. A havoc-only process may end a run with a throw outside a transaction; havoc-only processes are merged while the model is built. Alternatives: deciding the slice without compiling (leaves the final compile exponential), collapsing before the first compile at the IR level (needs the IR to carry the places it stands for, and the processes with throws were not havoc-only), a cap on steps per process (drops behaviours) | 2026-12-01, v1.x (#106) |
| npm platform package names | Scoped, `@israelaraujo70/anabasis-<platform>`: npm's spam filter refused `anabasis-win32-x64`. The maintainer's user scope needs no organization. Users still install `anabasis`. The unscoped `anabasis-linux-x64`, `-linux-arm64`, `-darwin-x64` and `-darwin-arm64` 0.7.1 stay on npm, unused | 2026-12-01, with Israel |
| How `check` finds every event (#91) | One checker run per model: the action constraint `Report` prints each event the first time a step does it, with the trace kept in a ghost variable outside the fingerprint; a register (`TLCSet`) holds what was printed. Same events and counterexamples as the loop of runs it replaces. A user promise is first probed with the old invariant (`event = {}`, parallel, no trace kept): one that holds ends there, since keeping traces costs about 30% on a model with no event (case 28, fixed, 3 rows: 18.1 s against 13.8 s). Alternatives: TLC's `-continue` (everystate 0.4.4 has none, and it reports every violating state, not every event); dumping the state graph (`-dump` keeps every state in memory). Undo: restore the loop in `check/run.rs` and `Seen` in `check/tla.rs`. |
| How many models run at once (#91) | One per core, capped by the available memory at 2 GB each, `ANABASIS_JOBS` to override; TLC's heap is 1.5 GB. Each checker runs on one worker: the budget's `TLCGet` and `Report`'s `PrintT` keep everystate sequential. Alternatives: one per core (ran out of memory on a shared machine), a fixed 2 (wastes a CI runner's cores). Undo: `jobs` in `check/mod.rs`. |
| Variables outside the fingerprint under symmetry (#91) | None holds a run: `trail` is text (`ToString`), `step` holds the run's number (`RunNo`, a `CASE`): otherwise they decide which permutation stands for a state and one state can count twice. State counts went down on 8 corpus projects, nothing else changed. `ToString` of the run cost 13% of the time of a step; the number costs nothing measurable. Undo: `RunNo` in `check/tla.rs`. |
| A `try/catch` around database work (#99) | The catch is taken from every place an exception can leave the `try` (before each statement, before each early exit, at the end; a `throw` takes it): an opaque `if` holding the catch, then what follows the `try`. Outside a transaction what ran before stays; a transaction the exception leaves rolls back, so the catch is taken where it began, after a havoc of what its havocs could commit on other connections, and its tests are undone with its writes (`no-stale-transition` forgets them, as the rollback does). A transaction inside that asks a provider or makes a counted call stays havoc: those stay after the rollback, which the path from its start would lose. No new IR: the `try` op the IR v4 decision foresaw is again not needed, because a rollback leaves only time and locks behind, which the scheduler's freedom already covers. Alternatives: a `try` op with rollback-then-continue in the model (both generators, an IR bump) for no behaviour the opaque `if`s miss; keeping the transaction's tests on the catch's path (false alarms only, but nothing in the code ties the catch to them). Undo: restore the havoc branch of `exec_try` | 2026-12-01, #99 |
| Catch paths on real code (#111) | A `try` with a `return`, `break` or `continue` in it or its catch, or nested in or around another `try`, is written `if opaque [no exception] else [cut short; catch]`: the catch once, and what follows the `try` copied into at most the end of each branch and each `throw`. Before, each place the catch may be taken got a copy of what follows, so `extract` grew as the product of the throw points of such `try` blocks (a real backend: killed past 9 GB). A plain `try` (none of those) keeps the #99 form, so no corpus IR changed. Unit tests check both forms have the same runs (up to a havoc doing nothing) over every body of up to 3 statements. Alternatives: a flag or a `try` op in the IR (both generators, an IR bump) to write what follows exactly once; collapsing such `try` blocks to havoc (loses #99 on them). What remains: about 2 copies of what follows per such `try` in a row and about 3 of the body per level of nesting, as an `if`/`else` with a `return` in one branch already had. Undo: route every `try` with the #99 form (`once = false` in `route_to_catch`) | 2026-12-01, #111 |
| Joins in the IR (#115) | `block`/`leave` in the IR (v15): where two paths join again, what follows is written once inside a block they leave. The extractor still copies where only one path gets the tail, so code without joins keeps its v14 IR (no corpus IR changed). A `try` that is not plain (#111) is `block [block [body, each place leaving to the catch; leave past it]; catch]`: body and catch once each, so the IR grows linearly with the throw points, a callee's included. A `leave` never crosses a loop or a transaction: an exit inside a loop body ends the iteration and the block is left from after the loop, as copying did; the model lays a `leave` out as an edge to the node after its block, in both generators. Why: #111's form still doubled what follows per `try` with a `return` in a row and multiplied through inlined callees (a real backend aborted at 3 GB; a generated consumer of that shape was 857 MB of IR, now 0.66 MB). Alternatives: a `try` op whose places the model chooses (bigger model change, its own rollback rules in both generators); collapsing such `try` blocks to havoc above a size (loses #99 exactly where real code needs it). Undo: `eliminate_exits` always copies and `route` always writes the #99 form, IR back to v14 | 2026-12-01, #115 |
| A transaction wrapper on the client's subclass (#98) | A method of the project's `PrismaClient` subclass is followed when only one class extending the client declares a member of that name, with the client as `this`; the adapter says which names are the library's own (`DataAccess::client_member`), which a subclass method never shadows. The ambient wrapper shape grows an after-commit queue: the store holds `{ client: tx, queue }`, the store may live in another module (every reference in the project is checked), `getStore()` inside the transaction is that context, and every `getStore()` of the store in the project must only test it, read its client or `push` on its queue (else the wrapper is havoc); a pushed hook is run where it is queued, as outside every transaction, and its operations go after the transaction in a `for_each` over the hooks (any number, any order: pushes may sit under conditions or in loops). A havoc in the transaction makes the after-commit part a havoc. A member of the subclass other than a followed method is a value that may reach the database. Review round 1 found the run-once hooks, hooks losing their closure, the subclass's own fields, context aliases, a `var` in the catch and a join the shape did not have; all fixed with a line in `tests/unrecognized.rs`. Round 2 found a hook queued inside a loop of the transaction, whose loop-bound names the model cannot place after the commit: that class is havoc after the commit (the rule for the last round), with a line in `tests/unrecognized.rs`; following such hooks precisely is a follow-up. Alternatives: the context as a plain object (the escape rule for literals makes `push` opaque and every hook a havoc); dropping the hooks (a hook that writes runs after the lock is gone, case 98's bug). Undo: drop `client_subclass_method` and the queue form of `ambient_shape` | 2026-12-01, #98 |
| Write summaries for `void` work (#125) | `void this.service.method(args)` outside every transaction is the method's write summary: per entity, a `havoc` with the tracked `fields` its reachable writes set (on rows that exist), or a plain `havoc` when it may create or delete rows or runs code the extractor does not follow (IR v16). Computed once per method with every argument unknown, on a stack of its own; used only for a class method on an injected instance whose arguments reach no database. A model leaves out a summary none of whose fields it may read and takes any other as a havoc of the entity. Alternatives: following the work precisely at the call (pulls whole subsystems in, and the hook's own `runTransaction` read as a recursion on the caller's stack); a per-call summary (no recursion through the hook); a summary that also keeps reads and locks (they change nothing a model reads, and a lock left out only adds interleavings). Undo: drop `eval_void_call` and `resolve_summaries`, and `fields` from `havoc` | 2026-12-01, #125 |
| The excluded list of a declared scope, and the budget of building a model (#116) | A scoped check slices only the processes in scope; the excluded list is read off each process's statements (a statement on an entity the slice holds or on an outbox its promise counts, a lock on a key whose rows are all of those, a call when the promise counts calls), which may list a process the model would not keep, never miss one. Building a model is inside its budget: past the deadline, or with an entry point that starts in more cases (2^named rows) than a run has states, it is too large. Alternatives: keep the exact list by building every model (what hung on a real project); bound only the time of building (the cases of one entry point pile up in memory until the deadline, and 64 named rows overflow their count); run the build in a thread and abandon it (it keeps the CPU and memory). Undo: restore the unscoped slicing in `slices_of` | 2026-12-01, v1.x (#116) |
| An ambient store as a static field (#121) | `<class>.<field>` is the store when the class is a module constant under a longer name: no parent, no decorator, only that field (`new AsyncLocalStorage()`), static helpers `return <class or this>.<field>.getStore();` and an empty constructor; every reference to the class, followed through `export *` and `export { } from`, is a `getStore()`, the wrapper's `run` or a helper call. Barrels are followed for every store, a constant one too, instead of making the store havoc. Not general static-field tracking: a class with any other member, a subclass, a write, an async helper or a namespace import stays havoc, since each is a way to enter the store the extractor would have to model. Undo: drop `StoreRef::field` and the `export *` walk | 2026-12-01, #121 |
| Entry points without a framework adapter (#136) | `[entry_points] mode = "generic"`, opt-in: every exported function and public method of an exported concrete class whose reachable code reaches the database is a process with the new trigger `exported` (IR v17); the framework adapter, wrapped by `adapter::Generic`, keeps its triggers and its dependency injection as a precision layer. What found each entry point is derived from the trigger and listed in the check report (v9, `entry_points[].found_by`). Private methods and abstract classes are left out (their code runs inside the entry points that call it); code reached from nothing exported is listed as not covered. Review round 1 found the reach scan dropping entries (typed parameters, static calls, function fields, overloads) and export shapes; fixed with tests. Round 2 found false passes in shapes still not read and values not resolved: each class collapsed (the scan no longer drops an entry alone; a parameter whose type is neither database access nor plain data, and `this` in an object's `function` member, may reach the database, so a call through it is a havoc; every exported shape holding code that is not read is listed as not covered), with a test seen failing when the rule is broken; the precision given up is #150. Alternatives: generic mode on by default, or whenever the framework finds no entry point (silent switch, and NestJS projects would get every service method as a process); a `found_by` field on each IR process (redundant with the trigger); treating every function, exported or not, as an entry point (a large blow-up for code that only exported code calls). Undo: drop `Trigger::Exported`, `adapter::generic` and `EntryPointMode` | 2026-12-02, #136 |
| The rest of a destructuring (#122) | `const { a, ...rest } = obj`: the rest of a known object is it without the taken keys; of anything else, an opaque object with those keys `absent` (`Obj::absent`), which `get` answers with `undefined`. A `data` that lacks a relation field writes nothing through it; any relation it may hold is still a nested write (`havoc`), and a `data` that lacks none keeps the old havoc of every reachable model. Not TypeScript types as the shape: at run time an object holds more than its type says, while a key the pattern took is surely gone. The rest no longer makes its source escape; it is checked like the pattern's other names, at the source's level since it holds the same nested values. Undo: bind the rest to unknown again | 2026-12-01, #122 |
| A data-access library is a table (#135) | What each call of the data-access library reads, writes, locks or opens is a TOML file read at start (`adapter/prisma/table.toml`, format in `docs/data-access-table.md`) by a generic adapter that names no library; Prisma's table reproduces the previous behaviour byte for byte, and a table that would miss an effect is refused at load. Format 1 describes Prisma-shaped libraries only (one options object per model call, `method(callback, options?)` transactions), and `Project::load` always takes Prisma's table. Alternatives: a Rust adapter per ORM (the status quo), or a general format covering query builders and positional arguments now, designed before any second library has corpus cases; that is format 2, with v2.1. Undo: move the table back into match arms in `adapter/table/calls.rs` | 2026-12-02, #135 |
| The model checker in the repository (#134) | everystate's Rust source from upstream tag v0.4.6 (commit d29a5f4, MIT, copyright Matt Carey) is the crate `crates/everystate`, called as a library from `check` and `conform`; the npm package and the release no longer install or ship the everystate binary, and `ANABASIS_EVERYSTATE` is gone. Upstream's crates.io name `everystate` is taken, so the crate is published as `anabasis-everystate`, at anabasis's version and with it (a path dependency alone would break `cargo install anabasis`); the library keeps the name `everystate`. Left out: upstream's tests (part under other licenses), its embedded CommunityModules/TLAPS library (the models extend only standard modules) and its binary. Changed, each marked `anabasis:`: a string table per run (one per process makes the order of values, so which counterexample of one length is found, depend on the runs before it in the process), a cancel hook on its host that the evaluator, the symmetry closure and the search ask for the deadline, `rustfmt::skip` on its modules. Alternatives: keep the npm binary (an abandoned upstream stops anabasis); depend on upstream's crate from crates.io (same risk, no patches); move the source into the `anabasis` crate (edition 2024 breaks `mod gen`, and the workspace forbids `unsafe`). Undo: restore `Checker::Everystate { bin }` and the process call in `check/run.rs` and `conform`, and the npm dependency | 2026-12-02, #134 |
| Product direction: four lines, no adapters | Four product lines in this order: (1) TLA+ runtime on the in-repo Rust checker, v0.9 (#145); (2) bug hunter, v0.8; then a cleanup milestone (#146); (3) Stryker for TLA+, v0.10 (#147); (4) spec creator, long term. Framework- and ORM-agnostic with no per-framework adapters: #29 and #30 closed as not planned, the milestones v1.0, v1.x richer promises, v1.x check fits in CI and every v2 one closed, extractor precision and model-size issues moved to "Spec creator". Why: the checker already gives TLC's verdicts and state counts on every corpus model, so running hand-written specs is the fastest win; the bug hunter needs no spec; Stryker reuses both; full extraction is the long bet. Alternatives: keep the extraction-first roadmap with per-framework adapters (v2.x). Undo: reopen the closed milestones and issues ([#33](https://github.com/IsraelAraujo70/anabasis/issues/33)) | 2026-12-02, with Israel (#148) |
| `anabasis tla`: what it answers as, and what it refuses (#145) | It answers as TLC 1.7.4 (the latest release, the jar CI pins): its exit statuses, including 255 for a configuration that does not parse, where everystate gave 151. What could give a different answer from TLC 1.7.4 is refused by name with status 255 before checking: TLC options other than `-config`, `-deadlock`, `-workers` and the ones without effect; what TLC 1.7.4 does not run (`TLCExt`, `Reals`, Unicode operators, the configuration keywords `ALIAS`, `POSTCONDITION`, `_PERIODIC`, `_POSSIBLE`, `_RL_REWARD`); what changes between TLC runs or the counterexample TLC rebuilds (`RandomElement`, `JavaTime`, `Randomization`, `TLCGet`/`TLCSet` except `TLCGet("distinct")` in an invariant and integer registers in an ASSUME or an action constraint, the forms the generated models use); decimals, integers past 2^31 - 1, a module after the first one's end, files that are not UTF-8; CommunityModules (the checker replaces their operators with native code not compared with TLC), any module neither standard nor next to the spec (TLAPS among them). `-workers N` gives TLC's one-worker answer, since TLC's multi-worker counts at a violation change from run to run. Alternatives: following TLC 1.8.0 (a pre-release the day this was decided), warning instead of refusing (everystate's own command line). Undo: drop a name from a refusal list once a parity run against TLC with that feature agrees ([tla-parity.md](tla-parity.md)) | 2026-12-02, #145 |
| Callees chosen at run time (#66, function values) | A run-time choice among values the code names (`?:`, `??`, `\|\|`, a function's several `return`s, the locals after a split) is the set of them (`OneOf`) when every candidate is exactly known (a project function, instance or class, or `undefined`/`null` a fallback drops; not an object literal, whose methods run with `this` unknown: review round 2), at least one is code, and there are at most 8; a call on it runs each as an alternative of the IR. Otherwise it stays what it was (havoc when called with database access). A constant table may map keys to code (strategy objects, functions, instances): the run splits on the key as for data tables. A method call on a key the table lacks throws, unless the method's name is one a member of `Object.prototype` has. An object held by a `const` table escapes only through the table's references, and a method call on it does not hand it out when its own method never reads `this`. The check report counts call sites (`calls`, v8). Alternatives: the issue's separate Andersen-style points-to pass (the interpreter already inlines every call path and carries values per path, so a second pass would duplicate it, and the budget is the 8-target cap plus the existing split limits); keeping `undefined` among a set's alternatives as "anything" (false alarms on every exhaustive `switch` without `default`); counts as notes (free text, and `--changed` tests count notes). Undo: drop `callee_set` from `merge`, `fallback_set` from `eval_logical`, `entry` from `split_of`, and `calls` from the report (back to v7) | 2026-12-02, #66 |
| The framework and data-access traits are gone (#146) | `trait Framework` and its `Generic` forwarding wrapper are replaced by one concrete `Framework` (`adapter/framework.rs`) with generic mode as a flag and all NestJS-specific names in one static Rust table (`NESTJS`), so the decorator and container-resolution code names no framework itself; `Project::data` is `&'static TableAccess` directly with the data-access methods inherent on `TableAccess` (keeping `trait Database` and `adapter/postgres.rs` as they are). The `Container` and `Store` test fakes are gone; the real DI and data-access table tests live in `adapter/tests.rs`. Why: under the no-adapter direction (#135, #136, #148), each trait had only one real implementation and no second framework adapter or data-access implementation will be written. Alternatives: a TOML framework table with a format and validator like #135's `table.toml`, rejected because no one will write a second framework table so a file format and validator would be machinery for a case that will not come. Undo: restore `trait Framework` and `adapter/generic.rs`, restore `trait DataAccess`, and change `Extractor::framework` and `Project::data` back to trait objects | 2026-12-02, #146 |
| What the havoc step breaks is reported once (#143) | Check report v10: the events of the havoc step are one finding with the places they stand for (`kind: havoc` with `places` and `transitions`; for a user promise, `places` and one `trace`) instead of one write finding per place with a counterexample per place and transition, which made the report of a large project 80 MB and its building the peak and the time of `check`. What a reader gets per place is exactly version 9's: a place that also breaks the promise on its own keeps an ordinary finding and is not in the group. The text report, the SARIF log (results, fingerprints, `baselineState`) and the baseline file are unchanged byte for byte: they expand the group as they print, and the baseline still counts one finding per place and transition. Alternatives: a violation per havoc place with no trace per transition (the issue's second option: loses the counterexample a person checks the finding with); a table of traces that findings point into by index (general, but every reader has to resolve an index, and only the havoc step repeats traces); keeping version 9 and only sharing the trace in memory (the JSON stays 80 MB). Undo: expand the group where the report is built (`PromiseReport::per_place`, `UserReport::per_place`) and go back to `check` 9 | 2026-12-02, #143 |
