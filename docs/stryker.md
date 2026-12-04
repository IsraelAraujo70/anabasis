# Stryker for TLA+

Line 3 of the [roadmap](roadmap.md): tell a team whether its specs would
notice a real concurrency bug in its code, the way
[Stryker](https://stryker-mutator.io) tells a team whether its unit tests
would. This is the design and behaviour of `anabasis mutate`
([#147][#147], [#165][#165]). Its JSON report is versioned
(`"mutate": 2`, [`formats.md`](formats.md#mutate-report)).

```sh
anabasis mutate path/to/project                              # every mutant, the score, the survivors
anabasis mutate path/to/project --format json                # the same, as JSON ("mutate": 2)
anabasis mutate path/to/project --min-score 80               # CI gate: pass at >= 80% overall score
anabasis mutate path/to/project --typecheck                  # run project's tsc --noEmit per mutant (overlay)
anabasis mutate path/to/project --operator drop-row-lock     # only this operator (repeat for more)
anabasis mutate path/to/project --entity Order               # only the models of this entity (repeat for more)
```

## What it answers

A mutant is the project's code with one small change that a tired person
could have made and that matters under concurrency: a status guard gone
from a write, a lock not taken, a transaction not opened. anabasis makes
each mutant, checks the project's promises on it, and says which mutants no
promise noticed.

**What a spec is here.** The spec of a project is everything `anabasis check`
checks: the five [built-in promises](../corpus/README.md#the-promises) on
every entity with a status, the promises the team wrote in
`anabasis.promises.ts`, and any hand-written `.tla` refinement specs declared
under `[[refinements]]` in `anabasis.toml` ([`refinement.md`](refinement.md),
[#25][#25]), each checked by the built-in model checker on the TLA+ model
anabasis extracts from the code. A standalone `.tla` spec (what `anabasis tla`
runs) is linked to the code by a `[[refinements]]` mapping so `anabasis mutate`
can score it directly against code mutations.

**What it does not answer.** Whether the code is right (that is `check`),
or whether a promise is the right one. A score of 100% says every mutant
of this catalog was noticed, within the bounds `check` works in.

## How a run goes

1. Read the project and check it as `anabasis check` does, on the built-in
   checker. This is the **original**: its findings are what the mutants are
   compared with.
2. Find every **mutation site** in the project's source files, by syntax,
   the schema, and the project's [data-access table](data-access-table.md)
   ([operators](#mutation-operators)).
3. For each mutant, read the project again with that one file replaced in
   memory (nothing is written to disk, so a run that dies leaves the
   project as it was), extract the IR, and check only the models the
   mutation changed.
4. Give the mutant a [status](#statuses-and-the-score) and report.

A mutant changes one site: mutants are first order. A bug that needs two
changes at once (the two locks of `02-order-ship-cancel`) is two mutants.

## Mutation operators

Each operator removes a protection, and is built so that its mutants parse
and keep their types, with no type checker to ask: a site where that
cannot be told from the syntax and the schema is not mutated.

| Operator | Site | The mutant | Corpus twin it reproduces |
|---|---|---|---|
| `drop-status-guard` | a model `update` call from the data-access table (e.g. Prisma's `update`, `updateMany`, `updateManyAndReturn`) whose options object has `<data>` and a `<where>` object literal with a `status` property | the `status` property is removed from `<where>` | `20-order-cas-webhook`, `124-payment-logged-cas` (the same text) |
| `relax-conditional-update` | the same calls; each `<where>` property that is a field of the model, is not `status`, is not `@id` or `@unique`, and is not a logical filter combinator from `[filter]` (a number tested, a fencing token, a filter on a related row) | that one property is removed from `<where>` | `33-job-queue-paused`, `34-job-claim-parent-filter` (the same text); `09-wallet-close-deposit`, `08-stock-oversell` (the same race) |
| `drop-row-lock` | a statement that is only an `await` of a client `raw_template` or `raw_text` method (`[client.methods]`, e.g. `$queryRaw`, `$executeRaw`, `$queryRawUnsafe`, `$executeRawUnsafe`) with a SQL `SELECT` holding `FOR UPDATE` or `pg_advisory_xact_lock` | the statement is removed | `31-transfer-lock-parent` (the same text); `02-order-ship-cancel`, `22-order-uuidv7` (one mutant per lock, the twin drops both) |
| `unwrap-transaction` | a client `transaction` method (`[client.methods]`, e.g. `$transaction`) or a configured/ambient `[transactions] wrappers` call (`wrap(callback[, options])`, `wrap(client, callback[, options])`, or `client.wrap(callback[, options])`) with an inline arrow or function callback | the callback runs at once on the plain client (or `()` for a zero-arg ambient wrapper): its statements commit one by one | `41-payment-failed-refunded` (the same two autocommit writes) |
| `drop-status-check` | an early-exit `if (...) { throw \| return }` testing `<var>.status` (equality, `.includes`, `Set.has`, or a local helper predicate), either standalone or as a `||` branch | the `if` statement (or that `||` branch) is removed | `02-order-ship-cancel`, `23-order-mapper` |
| `drop-count-check` | an `if` testing `result.<count>` (or a destructured `<count>`, from `[results] count`) of a count-returning bulk write (`create_many`, or non-throwing non-unique `update`) (`=== 0`, `< 1`, `<= 0` with an early exit, or `> 0`, `>= 1`, `=== 1` guarding a follow-up block) where code after the check or an earlier write depends on it | the early-exit `if` is removed, or the positive `if (...)` header is blanked so its block runs unconditionally | `29-ledger-double-post`, `37-order-outbox-ship`, `38-job-paid-call` |
| `widen-status-list` | a `status: { <in>: [...] }` (`[filter] in`) array literal in the `<where>` of a model `update` call whose model's status enum has a status not yet in the list | one missing status from the model's enum is appended (preferring `<data>.status` — unwrapping `[write] set` if used — when non-terminal, then a terminal status, then any other enum value) | `01-payment-late-failure`, `38-job-paid-call` |
| `change-lock-key` | a `pg_advisory_xact_lock` statement through a client `raw_template` or `raw_text` method (direct or via a 1-statement local helper) | the key prefix or key argument is replaced with a distinct string literal so concurrent paths stop colliding on the same lock | `03-account-lock-keys` |
| `drop-idempotency-marker` | a `create_many` call with `<skip_duplicates>: true` and `<data>` (`[args]`) immediately followed by its sole `<count>` check (`=== 0`/`< 1`/`<= 0` early exit or `> 0`/`>= 1`/`=== 1` guard block) | both the marker declaration and its paired count check (or positive `if (...)` header) are removed together | `37-order-outbox-ship` |
| `move-write-after-commit` | inside a configured ambient 0-param transaction wrapper callback, an `await <call>;` immediately preceding `<obj>.afterCommit(<cb>)` | the awaited statement is removed from the transaction body and appended to the end of the `afterCommit` callback | `98-payment-client-subclass-tx` |

Rules common to the operators:

- `<model>` is a model of `prisma/schema.prisma` matched through `[client]
  accessor` (`lower_first` or `name`), and every library-specific method
  name, options key (`where`, `data`, `skip_duplicates`), filter/write key
  (`in`, `and`, `or`, `negate`, `set`), client class, and result-count field
  comes from the project's [data-access table](data-access-table.md). SQL
  lock syntax (`SELECT ... FOR UPDATE`, `pg_advisory_xact_lock`) stays
  database-level rather than ORM-specific. A `<where>` that is not an object
  literal written in the call (a variable, a spread, or logical combinators)
  is not a site.
- A property is removed with the comma that separated it. Update methods
  with `unique_where = true` (e.g. Prisma's `update`) need a unique field in
  their filter: the site exists only if an `@id` or `@unique` field of the
  model stays. A filter left with no property is not a site.
- What is removed is replaced by spaces, keeping line breaks, so no other
  statement of the file moves and no model changes because a location did.
  Operators that replace rather than erase (`unwrap-transaction`,
  `widen-status-list`, `change-lock-key`, `move-write-after-commit`) edit
  only the targeted spans and never shift unrelated lines. For
  `unwrap-transaction`, a callee written over several lines is not a site
  (a `return` followed by a line break would return nothing).
- `drop-row-lock` removes only a whole statement: a lock whose result is
  used is not a site, and neither is a lock taken inside a statement that
  also writes (a `WITH ... FOR UPDATE` before an `UPDATE`).
- Code written without semicolons: a site exists only where the mutant
  cannot join two statements. An unwrapped call starts with `(`, so what
  comes before it must be an operator, a bracket, a `;` or a keyword such
  as `return` or `await` (not a property of that name, as in
  `step.return`); a removed statement (`drop-row-lock`, `drop-status-check`,
  `drop-count-check`, `drop-idempotency-marker`) is emitted only when the
  statement before it ends with `;` or what follows cannot continue an
  expression.
- Two operators never give the same mutant: `drop-status-guard` removes
  the whole `status` property while `widen-status-list` keeps `status` and
  appends to `status.in`; `relax-conditional-update` never touches
  `status`; `drop-status-check` inspects `if` guards, never `where`
  clauses; `drop-idempotency-marker` removes both the `createMany`
  declaration and its paired count check while `drop-count-check` removes
  only the count check.

Tracked separately on [#196][#196] (deferred from [#165][#165]): **lowering a
transaction's isolation level** is not implemented yet. The extractor maps
Postgres `ReadUncommitted` to `ReadCommitted` (no modeled change), models
`RepeatableRead` as a non-fresh snapshot rather than stronger than
`ReadCommitted`, and only models `Serializable` as atomic — and none of the
corpus fixed twins uses `Serializable` (all `isolationLevel` options in the
corpus are already `ReadCommitted`). Emitting a no-op operator would only add
`not_covered` noise, so it waits until a corpus case uses `Serializable` or the
extractor distinguishes `RepeatableRead` snapshot anomalies.

## From a mutant to the promises that cover it

The mapping is computed, not declared, and on the IR, not on files, for
the reason `check --changed` uses the same unit
([model.md](model.md#checking-again-only-what-changed)): a helper inlined
into three entry points is in three models, and a file says nothing of
that.

Every check reads a *slice* of the IR: an entity's built-in promises read
the entity and every process its model keeps; a user promise reads its own
slice; a hand-written `.tla` refinement (`[[refinements]]`) reads its
`RefinementSlice` (`<Entity>: refinement/<name>`). A mutant **is covered by**
the slices that differ between the original's IR and the mutant's (a slice
whose model could not be built within its budget is taken to differ). Those
are the models checked for the mutant, and the report names them
(`covered_by`). The promises and refinements that **notice** it are the ones
with a finding on the mutant that the original does not have (`killed_by`).
Built-in and user-promise findings are named as the
[baseline](formats.md#the-baseline-of-known-findings) names them (promise,
entity, file, function, transition), without line numbers; refinement kills
carry `promise: "refinement/<name>"`, `entity`, `file`, `function`, `kind`
(`init` / `step` / `invariant` / `property`), and `property`. Because
refinement checking stops at the first counterexample, a refinement that is
already violated on the original project cannot soundly diff against mutant
counterexamples: `anabasis mutate` skips re-checking it on mutants, never
allows it to kill a mutant, and gives any mutant that changes it (and is not
killed elsewhere) `unknown` so neither BFS-depth reordering (false kill) nor
counterexample masking (false survivor) can occur.

A mutant that changes no slice is covered by nothing: either no promise
reads what was mutated (a `where` on a field no promise names is not in
the IR), or no entry point reaches the code. The model cannot tell the two
apart from a change that makes no difference.

## Statuses and the score

| Status | When | Counts as |
|---|---|---|
| `killed` | a promise has a finding the original does not have, at code the extractor follows | detected |
| `survived` | at least one model changed, every changed model was checked, and no finding is new | undetected: a gap in the promises (or a change that makes no difference, which only a person can tell) |
| `not_covered` | no model changed | undetected: a gap in the mapping, no promise reads this code |
| `not_modeled` | the mutant has a not-covered entry of the extractor, or a call not followed, that the original does not have; or its only new findings sit at code the extractor does not follow | no verdict |
| `invalid` | the mutated file does not parse, the project no longer extracts, or per-mutant `tsc --noEmit` reports a type error | no verdict |
| `unknown` | a model or refinement the mutant changed went over its budget, on the mutant or already on the original; a refinement the mutant changed was already violated on the original; the checker or `tsc` failed to run; or, with `--entity`, the mutant changes the IR, none of the selected models changed, and an excluded entity's model or refinement may read the mutated code | no verdict |

The order matters, and each rule is there against a wrong `killed`:

- `not_modeled` is decided **before** `killed`. Code the extractor does
  not follow is modeled as "anything may happen", which breaks promises by
  itself: a finding there is the model being coarse, not a promise
  noticing the bug.
- `invalid` is never `killed`: a mutant that does not parse was noticed by
  the parser.
- A model over its budget has no verdict. It is `unknown`, never
  `survived`, and never a pass, as in `check`.
- A finding the original already had kills nothing. Names are counted: a
  second finding with a name the original has once is new, as for the
  baseline.
- A mutant whose IR is the original's is not covered, before anything
  else: the models are built from the IR alone.
- A model over its budget on the original takes the verdict of the mutants
  that change it, and of no other: which models a mutant changed is known
  whether or not they were checked. Slices that already went over their
  budget on the original are not re-checked on mutants — their mutants get
  `unknown` with the same reason without spending checker work on them,
  while in-budget slices of the same mutant still run. The exception is a
  model that could not even be built within the budget. Nothing says what
  it would keep, so it counts as changed by every mutant that changes the
  IR (and is likewise skipped without rebuilding).
- `--entity` builds and checks only the selected models (including when a
  selected model went over budget on the original). Before compiling any
  selected model for a mutant, an IR-level dependency check tests whether the
  IR diff can affect any selected entity's slice: mutants that only affect
  unselected entities skip compiling and checking selected models altogether.
  When no selected model changes, the same IR check tests whether any
  unselected entity's model may read the mutated code: if one may, the mutant
  has no verdict (`unknown`, never a false `not_covered`); if none can, the
  mutant is `not_covered`. A survivor under `--entity` survived the selected
  models, and the report says so next to the score.
- A kill, like a finding of `check`, is a kill in the model: it may rest
  on behaviours only the model has.

```text
score          = killed / (killed + survived + not_covered)
covered score  = killed / (killed + survived)
```

Mutants with no verdict are in neither, and are listed by name: nothing is
left out of the report. With no mutant to score, the score is `n/a`, not
100%.

**Per-mutant TypeScript type check (`--typecheck` / `[mutate] typecheck`).**
By default (`off`), `anabasis mutate` skips `tsc` because the built-in
operators are built to keep types by construction. Pass `--typecheck` (or
`--typecheck=on`, or `[mutate] typecheck = "on"` in `anabasis.toml`) to
require the project's own `tsc --noEmit` (discovered from `node_modules/.bin/tsc`
walking up ancestors, else `PATH`), or `--typecheck=auto` to use it when
`tsconfig.json` and `tsc` are present and clean on the unmutated project (and
skip with a note otherwise). `tsc` runs inside an isolated temporary overlay
directory outside the project tree — the user's source files on disk are
never touched. A mutant that fails `tsc` is classified as `invalid` (never
`killed`, `survived`, or `not_covered`).

Not checked: whether a survivor is equivalent to the original. Each survivor
needs a look.

## The report

```text
$ anabasis mutate corpus/cases/09-wallet-close-deposit/fixed
Mutants: 7 (4 killed, 3 survived, 0 not covered; no verdict: 0 not modeled, 0 invalid, 0 unknown)
Score: 57.1% (4 of 7); of the covered ones 57.1% (4 of 7)

Survived: every promise checked still holds with the mutation in place
  src/wallets/wallets.service.ts:32:20  drop-status-guard
    removes `status: WalletStatus.ACTIVE` from the `where` of wallet.updateMany
    checked on: Wallet, Wallet: balance-never-negative, Wallet: closed-wallet-is-empty
  src/wallets/wallets.service.ts:43:12  unwrap-transaction
    runs the callback of this.prisma.$transaction on the plain client
    checked on: Wallet, Wallet: closed-wallet-is-empty
  src/wallets/wallets.service.ts:45:7  drop-status-check
    removes status check `if (wallet.status !== WalletStatus.ACTIVE)`
    checked on: Wallet, Wallet: closed-wallet-is-empty

Killed
  src/wallets/wallets.service.ts:18:20  drop-status-guard
    removes `status: WalletStatus.ACTIVE` from the `where` of wallet.updateMany
    noticed by: closed-wallet-is-empty (Wallet)
  src/wallets/wallets.service.ts:32:49  relax-conditional-update
    removes `balance: { gte: amount }` from the `where` of wallet.updateMany
    noticed by: balance-never-negative (Wallet)
  src/wallets/wallets.service.ts:54:22  drop-status-guard
    removes `status: WalletStatus.ACTIVE` from the `where` of wallet.updateMany
    noticed by: transition-is-guarded (Wallet)
  src/wallets/wallets.service.ts:54:51  relax-conditional-update
    removes `balance: 0` from the `where` of wallet.updateMany
    noticed by: closed-wallet-is-empty (Wallet)
```

Notes (`note:`) come right after the score: they say what the score is
of (`--entity`, `--operator`, a model over its budget). Sections come in
this order, each only when it has a mutant: Survived, Not covered, Not
modeled, Invalid, Unknown, Killed. Every mutant is in exactly one; a
mutant with no verdict has a `why:` line. All three
survivors here make no difference: a withdrawal of a positive amount never
matches a closed wallet, which is empty; `close` is one read and one
conditional write, which no transaction makes safer; and the pre-check on
line 45 is backed up by the conditional `updateMany` on line 54
([the others](#on-the-corpus-twins)).

`--format json` ([`formats.md`](formats.md#mutate-report)):

```json
{
  "mutate": 2,
  "checker": "everystate",
  "score": {
    "mutants": 7, "killed": 4, "survived": 3, "not_covered": 0,
    "not_modeled": 0, "invalid": 0, "unknown": 0,
    "score": 0.5714285714285714, "covered_score": 0.5714285714285714
  },
  "original": { "findings": 0, "too_large": [] },
  "mutants": [
    {
      "id": "relax-conditional-update@src/wallets/wallets.service.ts:54:51",
      "operator": "relax-conditional-update",
      "at": "src/wallets/wallets.service.ts:54:51",
      "what": "removes `balance: 0` from the `where` of wallet.updateMany",
      "status": "killed",
      "covered_by": ["Wallet", "Wallet: closed-wallet-is-empty"],
      "killed_by": [
        { "promise": "promise/closed-wallet-is-empty", "entity": "Wallet", "file": "src/wallets/wallets.service.ts", "function": "WalletsService.close" }
      ]
    }
  ],
  "notes": []
}
```

`"mutate": 2` is the versioned report format (`docs/formats.md`). `score` and
`covered_score` are `null` when there is nothing to divide by. When
`--min-score <PERCENT>` (or `[mutate] min_score` in `anabasis.toml`) is set,
the JSON carries `"threshold": { "min_score": <0..1>, "met": true | false | null }`
and the text report prints a `Threshold:` line right after `Score:`. A mutant
with no verdict has a `why`.

Exit status:

- Without a threshold: `0` only when every mutant was killed (or there was no
  site, which the report says); `1` when one survived or is not covered;
  otherwise `3` (`[check.budget] exit`) when one has no verdict; `2` on an
  error.
- With `--min-score` / `[mutate] min_score` (a percentage in `[0, 100]`): `1`
  when there are scored mutants and overall `score` (`not_covered` included)
  is below the threshold; otherwise `3` (`[check.budget] exit`) when any
  mutant has no verdict (`not_modeled`, `invalid`, `unknown`); otherwise `0`;
  `2` on an error (including out-of-range or non-finite thresholds).

## On the corpus twins

Each buggy twin of the [corpus](../corpus/README.md) is a mutant of its
fixed twin, written by hand before this existed, with the promises it
breaks in `expected.toml`. That is the ground truth of the prototype:
`crates/anabasis/tests/mutate.rs` checks, without a database, that on the
fixed twins the operators make the buggy twin's change and the promises
kill it.

**The buggy twin is generated and killed.** Where the planted bug is one
of the operators, the operator makes it on the fixed twin, and the
mutant is killed by the buggy twin's findings:

| Twin | Operator | The mutant against the buggy twin | Killed by |
|---|---|---|---|
| `20-order-cas-webhook`, `124-payment-logged-cas` | `drop-status-guard` | the same text, comments and spaces aside | exactly the findings `check` gives on the buggy twin |
| `33-job-queue-paused`, `34-job-claim-parent-filter` | `relax-conditional-update` | the same text | exactly the buggy twin's findings |
| `31-transfer-lock-parent` | `drop-row-lock` | the same text | exactly the buggy twin's findings |
| `02-order-ship-cancel`, `22-order-uuidv7` | `drop-row-lock` | the twin drops two locks: the two mutants together are its text | each by part of the buggy twin's findings, the two by all of them |
| `41-payment-failed-refunded` | `unwrap-transaction` | the same two autocommit writes, written otherwise | the same promises as the buggy twin (`failed-payment-is-refunded`) |
| `09-wallet-close-deposit`, `08-stock-oversell` | `relax-conditional-update` | the same race (the twin also drops the status and the `count` test) | the user promise the twin breaks |
| `02-order-ship-cancel`, `23-order-mapper` | `drop-status-check` | drops the `if (order.status !== ...)` guard in `ship`/`cancel` | `terminal-is-final`, `transition-is-guarded`, `no-stale-transition` |
| `29-ledger-double-post`, `37-order-outbox-ship`, `38-job-paid-call` | `drop-count-check` | drops the `if (res.count === 0)` gate after a conditional write | the user promise the twin breaks (`at-most-one-reversal`, `order-ships-once`, `one-paid-call-per-attempt`) |
| `01-payment-late-failure`, `38-job-paid-call` | `widen-status-list` | widens `status: { in: [...] }` with a status that must not transition | the buggy twin's findings (`terminal-is-final`, `one-paid-call-per-attempt`) |
| `03-account-lock-keys` | `change-lock-key` | changes the advisory lock key on one path so concurrent paths no longer serialize | exactly the buggy twin's findings (`no-stale-transition`) |
| `37-order-outbox-ship` | `drop-idempotency-marker` | removes the `processedEvent.createMany({ skipDuplicates: true })` declaration and its count check | the buggy twin's user promise (`order-ships-once`) |
| `98-payment-client-subclass-tx` | `move-write-after-commit` | moves the awaited write into the `afterCommit` callback | exactly the buggy twin's findings (`terminal-is-final`, `no-stale-transition`, `transition-is-guarded`) |

**A weak spec scores lower.** On `09-wallet-close-deposit`, the mutant that
removes `balance: 0` from `close` is killed by `closed-wallet-is-empty`;
with that promise deleted it survives, checked on two models that still
pass; with no promises file it is not covered, since no model reads the
balance any more.

**Every mutant of every fixed twin.** The 52 fixed twins, each checked with
its own `anabasis.toml`, release build, built-in checker
(the run is the pull request's evidence; `tests/mutate.rs` pins two of
the reports and holds every one to the invariants of a report):

| Operator | Mutants | Killed | Survived | Not covered | Not modeled |
|---|---|---|---|---|---|
| `drop-status-guard` | 117 | 113 | 2 | 1 | 1 |
| `relax-conditional-update` | 20 | 13 | 1 | 6 | 0 |
| `drop-row-lock` | 22 | 22 | 0 | 0 | 0 |
| `unwrap-transaction` | 50 | 7 | 9 | 1 | 33 |
| `drop-status-check` | 39 | 27 | 12 | 0 | 0 |
| `drop-count-check` | 16 | 6 | 8 | 2 | 0 |
| `widen-status-list` | 13 | 11 | 2 | 0 | 0 |
| `change-lock-key` | 4 | 3 | 1 | 0 | 0 |
| `drop-idempotency-marker` | 1 | 1 | 0 | 0 | 0 |
| `move-write-after-commit` | 4 | 4 | 0 | 0 | 0 |
| **all** | **286** | **207** | **35** | **10** | **34** |

No mutant is invalid and none is unknown. The score is 82.1% (207 of 252),
and 85.5% of the covered ones (207 of 242). The fixed twins have no finding
of their own, so every kill is a finding the mutation made.

The 35 survivors:

- **The 12 from the first four operators are unchanged.** Nine are gaps in
  the promises: eight unwrapped transactions whose second write touches a
  table no promise constrains (`27`, `29` twice, `33`, `36`, `37` twice,
  `99`, whereas `41-payment-failed-refunded` has the promise and kills its
  mutant), and `40-job-lease`'s takeover write that changes no status.
  Three make no difference (`09` twice, and `24-ledger-entry-type`'s
  immutable `type` filter).
- **23 from the new operators:**
  - Twelve `drop-status-check` early-exit guards whose following write
    already carries the same `status` guard (`04`, `09`, `26`, `40`, `44`,
    `97`, `150a`, `150b`, `150c`, `150f`) or a second guarded write (`126`
    twice), so dropping the pre-check changes the model's control flow
    without exposing an unguarded write.
  - Eight `drop-count-check` gates whose guarded follow-up or rollback
    affects a table or counter no promise constrains (`24`, `30` twice,
    `33`, `34` twice, `36`, `41`).
  - Two `widen-status-list` mutants in `35-job-step-history`, where adding
    a status to `status.in` is allowed by the project's promises.
  - One `change-lock-key` mutant in `03-account-lock-keys` (`accounts.service.ts:56`),
    whose path does not break the promises when its lock key diverges alone
    (the other three lock sites in `03` are killed).

The first run had a thirteenth, and it was neither: the claim of
`34-job-claim-parent-filter` without its transaction, a real bug that
`check` passed. The write that stamps the queue lets go of the queue's row
when its statement ends, so a pause can mark the queue and list its jobs,
not yet committed, while the claim reads the queue as ACTIVE and starts
the job; the model took that write as a row lock and kept the lock outside
a transaction ([#162][#162]). With that fixed, the mutant is killed by
`no-job-runs-in-a-paused-queue`. A survivor is worth reading even when the
promises are right.

The 10 not covered: the same 8 from the first four operators (six date or
foreign-key conditions in `04`, `06`, `07` twice, `33`, `34`, plus the
status guard and transaction around `07`'s unmodeled `currentPeriodEnd`-only
write) and 2 from `drop-count-check` (`07`'s count check after that same
unmodeled write, and `26`'s `if (failed.count === 1)` guarding only an
unmodeled external notification/return). Not all are harmless: without
the `queueId`, `finish` of `33` ends a job of another queue and decrements the
wrong queue's count, a gap in both the promise and the model.

Of the 34 not modeled, 33 are `unwrap-transaction` (19 from direct
`$transaction` calls, plus 14 from configured/ambient wrappers in `02`,
`25`, `98`, `121`, and `125`). Twenty-five hit a `FOR UPDATE` or advisory
lock outside a transaction, which the extractor lists as not covered even
though leaving the lock out matches Postgres ([#164][#164]); four mutate
the `$transaction` inside a wrapper's own body (`25`, `98`, `121`, `125`);
and four unwrap wrapper calls in `98` and `125` that schedule an
`afterCommit` callback outside a transaction. The 34th is a status guard
dropped in `39-payment-honest-provider`, whose only new finding sits at a
write whose value the extractor does not follow.

**What the built-in promises give for free.** 22 of the 207 kills are
noticed by `transition-is-guarded` alone, which looks at each write for a
guard and so sees a dropped guard by construction. The other 185 are
noticed by at least one more promise: 145 mutants by `terminal-is-final`,
48 by `no-stale-transition`, 6 by `follows-transition-table`, 52 by a
promise the project wrote. A team reads `noticed by` to see which of its
own promises earn the score.

**A project that already has findings.** The same run on the 52 buggy
twins, which have 192 findings between them: 238 mutants, 140 killed, every
one by a finding its twin does not have (zero pre-existing false kills), 66
survived, 10 not covered, 22 not modeled, 0 invalid, 0 unknown. On the
first prototype run one of them was unknown: the checker failed on the
mutant, a bug of `check` ([#163][#163]) reported as no verdict, and fixed
since.

## Next

- **Locks on the plain client.** A lock taken outside a transaction is
  left out of the model and listed as not covered; `mutate` then gives the
  mutant no verdict, though the model is exact there. Telling the entries
  that leave something out exactly from the ones that mean "anything may
  happen" would give 25 of the corpus's 33 `unwrap-transaction`
  not-modeled mutants a verdict ([#164][#164]).
- **Lowering a transaction's isolation level.** Deferred from [#165][#165] to
  [#196][#196] until a corpus twin exercises `Serializable` or the extractor
  distinguishes `RepeatableRead` snapshot anomalies.
- **Cost.** A mutant reads the whole project again; only the models it
  changed (and that stayed within budget on the original) are checked. A
  file-level cache of the parse is the first thing to add when a real
  project makes it slow.

[#25]: https://github.com/IsraelAraujo70/anabasis/issues/25
[#147]: https://github.com/IsraelAraujo70/anabasis/issues/147
[#162]: https://github.com/IsraelAraujo70/anabasis/issues/162
[#163]: https://github.com/IsraelAraujo70/anabasis/issues/163
[#164]: https://github.com/IsraelAraujo70/anabasis/issues/164
[#165]: https://github.com/IsraelAraujo70/anabasis/issues/165
[#196]: https://github.com/IsraelAraujo70/anabasis/issues/196
