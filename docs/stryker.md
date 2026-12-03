# Stryker for TLA+

Line 3 of the [roadmap](roadmap.md): tell a team whether its specs would
notice a real concurrency bug in its code, the way
[Stryker](https://stryker-mutator.io) tells a team whether its unit tests
would. This is the design, and what the first prototype
(`anabasis mutate`, [#147][#147]) does. The prototype's report is not a
versioned format yet.

```sh
anabasis mutate path/to/project                  # every mutant, the score, the survivors
anabasis mutate path/to/project --format json    # the same, as JSON
anabasis mutate path/to/project --operator drop-row-lock   # only this operator (repeat for more)
anabasis mutate path/to/project --entity Order   # only the models of this entity (repeat for more)
```

## What it answers

A mutant is the project's code with one small change that a tired person
could have made and that matters under concurrency: a status guard gone
from a write, a lock not taken, a transaction not opened. anabasis makes
each mutant, checks the project's promises on it, and says which mutants no
promise noticed.

**What a spec is here.** In the prototype the spec of a project is what
`anabasis check` checks: the five [built-in promises](../corpus/README.md#the-promises)
on every entity with a status, and the promises the team wrote in
`anabasis.promises.ts`, each checked by the built-in model checker on the
TLA+ model anabasis extracts from the code. A hand-written `.tla` spec
(what `anabasis tla` runs) says nothing about the code until something
links the two, and that link is not built: see [Next](#next).

**What it does not answer.** Whether the code is right (that is `check`),
or whether a promise is the right one. A score of 100% says every mutant
of this catalog was noticed, within the bounds `check` works in.

## How a run goes

1. Read the project and check it as `anabasis check` does, on the built-in
   checker. This is the **original**: its findings are what the mutants are
   compared with.
2. Find every **mutation site** in the project's source files, by syntax
   and the Prisma schema ([operators](#mutation-operators)).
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
| `drop-status-guard` | `x.<model>.update` or `updateMany` whose argument is an object literal with `data` and a `where` object literal that has a `status` property | the `status` property is removed from the `where` | `20-order-cas-webhook`, `124-payment-logged-cas` (the same text) |
| `relax-conditional-update` | the same calls; each `where` property that is a field of the model, is not `status` and is not `@id` or `@unique` (a number tested, a fencing token, a filter on a related row) | that one property is removed from the `where` | `33-job-queue-paused`, `34-job-claim-parent-filter` (the same text); `09-wallet-close-deposit`, `08-stock-oversell` (the same race) |
| `drop-row-lock` | a statement that is only `await x.$queryRaw` or `$executeRaw` with a template that is a `SELECT` holding `FOR UPDATE` or `pg_advisory_xact_lock` | the statement is removed | `31-transfer-lock-parent` (the same text); `02-order-ship-cancel`, `22-order-uuidv7` (one mutant per lock, the twin drops both) |
| `unwrap-transaction` | `client.$transaction(callback)` or `client.$transaction(callback, options)` with the callback written in place (an arrow or a function expression with at most one parameter) | the callback is called at once with the plain client, `(callback)(client)`: its statements commit one by one | `41-payment-failed-refunded` (the same two autocommit writes) |

Rules common to the four:

- `<model>` is a model of `prisma/schema.prisma` in lower camel case, so
  the call is a data-access call and the property names can be read against
  the model's fields. A `where` that is not an object literal written in
  the call (a variable, a spread, `AND`/`OR`/`NOT`) is not a site.
- A property is removed with the comma that separated it. `update` needs a
  unique field in its `where`: the site exists only if an `@id` or
  `@unique` field of the model stays. A `where` left with no property is
  not a site.
- What is removed is replaced by spaces, keeping line breaks, so no other
  statement of the file moves and no model changes because a location did.
  `unwrap-transaction` cannot: it blanks `client.$transaction`, keeps the
  parenthesis, and writes `)(client)` where the call ended, which moves
  only what follows on that last line. A callee written over several lines
  is not a site (a `return` followed by a line break would return nothing).
- `drop-row-lock` removes only a whole statement: a lock whose result is
  used is not a site, and neither is a lock taken inside a statement that
  also writes (a `WITH ... FOR UPDATE` before an `UPDATE`).
- Code written without semicolons: a site exists only where the mutant
  cannot join two statements. An unwrapped call starts with `(`, so what
  comes before it must be an operator, a bracket, a `;` or a keyword such
  as `return` or `await` (not a property of that name, as in
  `step.return`); a lock is removed only when the statement before
  it ends with `;` or what follows cannot continue an expression.
- Two operators never give the same mutant: `drop-status-guard` takes only
  `status`, `relax-conditional-update` never takes it.

Not in the prototype, in the order they would come: a status test in an
`if` that throws or returns (`if (order.status !== PAID) throw`), the
`count === 0` test after a conditional update, a transaction opened by a
configured or ambient wrapper, a write moved out of a transaction that
stays (the after-commit hook of `98-payment-client-subclass-tx`), a lock
key changed (`03-account-lock-keys`), a status list widened
(`38-job-paid-call`), an isolation level lowered, an idempotency marker
dropped. Write calls are named in the code of the prototype (`update`,
`updateMany`); they belong in [the data-access table](data-access-table.md).

## From a mutant to the promises that cover it

The mapping is computed, not declared, and on the IR, not on files, for
the reason `check --changed` uses the same unit
([model.md](model.md#checking-again-only-what-changed)): a helper inlined
into three entry points is in three models, and a file says nothing of
that.

Every check reads a *slice* of the IR: an entity's built-in promises read
the entity and every process its model keeps; a user promise reads its own
slice. A mutant **is covered by** the slices that differ between the
original's IR and the mutant's (a slice whose model could not be built
within its budget is taken to differ). Those are the models checked for
the mutant, and the report names them (`covered_by`). The promises that
**notice** it are the ones with a finding on the mutant that the original
does not have (`killed_by`). A finding is named as the
[baseline](formats.md#the-baseline-of-known-findings) names it (promise,
entity, file, function, transition), without its line, so a project that
already has findings can be mutated: only a new one counts.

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
| `invalid` | the mutated file does not parse, or the project no longer extracts | no verdict |
| `unknown` | a model the mutant changed went over its budget, on the mutant or already on the original; the checker gave an error; or, with `--entity`, the mutant changes the IR but none of the selected models | no verdict |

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
  whether or not they were checked. The exception is a model that could
  not even be built within the budget. Nothing says what it would keep, so
  it counts as changed by every mutant that changes the IR.
- `--entity` builds only the selected models, so it cannot say that no
  model reads a mutant: one that changes the IR and none of the selected
  models has no verdict (`unknown`). A survivor there survived the selected models,
  and the report says so next to the score.
- A kill, like a finding of `check`, is a kill in the model: it may rest
  on behaviours only the model has.

```text
score          = killed / (killed + survived + not_covered)
covered score  = killed / (killed + survived)
```

Mutants with no verdict are in neither, and are listed by name: nothing is
left out of the report. With no mutant to score, the score is `n/a`, not
100%.

Not checked by the prototype: that a mutant still passes the project's
type checker (the operators are built so that it does) and that a
survivor is not equivalent to the original. Each survivor needs a look.

## The report

```text
$ anabasis mutate corpus/cases/09-wallet-close-deposit/fixed
Mutants: 6 (4 killed, 2 survived, 0 not covered; no verdict: 0 not modeled, 0 invalid, 0 unknown)
Score: 66.7% (4 of 6); of the covered ones 66.7% (4 of 6)

Survived: every promise checked still holds with the mutation in place
  src/wallets/wallets.service.ts:32:20  drop-status-guard
    removes `status: WalletStatus.ACTIVE` from the `where` of wallet.updateMany
    checked on: Wallet, Wallet: balance-never-negative, Wallet: closed-wallet-is-empty
  src/wallets/wallets.service.ts:43:12  unwrap-transaction
    runs the callback of this.prisma.$transaction on the plain client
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
mutant with no verdict has a `why:` line. Both
survivors here make no difference: a withdrawal of a positive amount never
matches a closed wallet, which is empty, and `close` is one read and one
conditional write, which no transaction makes safer
([the others](#on-the-corpus-twins)).

`--format json`:

```json
{
  "mutate": 0,
  "checker": "everystate",
  "score": {
    "mutants": 6, "killed": 4, "survived": 2, "not_covered": 0,
    "not_modeled": 0, "invalid": 0, "unknown": 0,
    "score": 0.6666666666666666, "covered_score": 0.6666666666666666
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

`"mutate": 0` says the format is the prototype's and may change without a
version. `score` and `covered_score` are `null` when there is nothing to
divide by. A mutant with no verdict has a `why`.

Exit status: 0 only when every mutant was killed (or there was no site,
which the report says); 1 when one survived or is not covered; otherwise
3 (`[check.budget] exit`) when one has no verdict; 2 on an error.

## On the corpus twins

Each buggy twin of the [corpus](../corpus/README.md) is a mutant of its
fixed twin, written by hand before this existed, with the promises it
breaks in `expected.toml`. That is the ground truth of the prototype:
`crates/anabasis/tests/mutate.rs` checks, without a database, that on the
fixed twins the operators make the buggy twin's change and the promises
kill it.

**The buggy twin is generated and killed.** Where the planted bug is one
of the four operators, the operator makes it on the fixed twin, and the
mutant is killed by the buggy twin's findings:

| Twin | Operator | The mutant against the buggy twin | Killed by |
|---|---|---|---|
| `20-order-cas-webhook`, `124-payment-logged-cas` | `drop-status-guard` | the same text, comments and spaces aside | exactly the findings `check` gives on the buggy twin |
| `33-job-queue-paused`, `34-job-claim-parent-filter` | `relax-conditional-update` | the same text | exactly the buggy twin's findings |
| `31-transfer-lock-parent` | `drop-row-lock` | the same text | exactly the buggy twin's findings |
| `02-order-ship-cancel`, `22-order-uuidv7` | `drop-row-lock` | the twin drops two locks: the two mutants together are its text | each by part of the buggy twin's findings, the two by all of them |
| `41-payment-failed-refunded` | `unwrap-transaction` | the same two autocommit writes, written otherwise | the same promises as the buggy twin (`failed-payment-is-refunded`) |
| `09-wallet-close-deposit`, `08-stock-oversell` | `relax-conditional-update` | the same race (the twin also drops the status and the `count` test) | the user promise the twin breaks |

**A weak spec scores lower.** On `09-wallet-close-deposit`, the mutant that
removes `balance: 0` from `close` is killed by `closed-wallet-is-empty`;
with that promise deleted it survives, checked on two models that still
pass; with no promises file it is not covered, since no model reads the
balance any more.

**Every mutant of every fixed twin.** The 46 fixed twins, each checked with
its own `anabasis.toml`, release build, built-in checker
(the run is the pull request's evidence; `tests/mutate.rs` pins two of
the reports and holds every one to the invariants of a report):

| Operator | Mutants | Killed | Survived | Not covered | Not modeled |
|---|---|---|---|---|---|
| `drop-status-guard` | 97 | 93 | 2 | 1 | 1 |
| `relax-conditional-update` | 20 | 13 | 1 | 6 | 0 |
| `drop-row-lock` | 22 | 22 | 0 | 0 | 0 |
| `unwrap-transaction` | 36 | 7 | 9 | 1 | 19 |
| **all** | **175** | **135** | **12** | **8** | **20** |

No mutant is invalid and none is unknown. The score is 87.1% (135 of 155),
and 91.8% of the covered ones (135 of 147). The fixed twins have no finding
of their own, so every kill is a finding the mutation made.

The 12 survivors, each read by hand:

- **Nine are gaps in the promises.** Eight are a transaction unwrapped
  whose second write is to a table no promise is about, so that a run
  dying between the two commits leaves what no promise forbids: the ledger
  entry of a deposit (`27`), the debit entry and the reversal of a payment
  (`29`, twice: its promises say "at most one reversal", never "a failed
  payment has one"), the running count of a queue (`33`), the dependent
  steps of a finished step (`36`), the outbox message of a paid order and
  the shipment of a processed message (`37`, twice), the shipment of a
  shipped order (`99`). `41-payment-failed-refunded` has the promise the
  others lack, and its mutant is killed. The ninth is `40-job-lease`: a
  takeover that no longer asks for a RUNNING job, on a write that changes
  no status, where no promise says a finished job is not leased again.
- **Three make no difference**, and the model agrees with the code: the
  two of `09` above, and `24-ledger-entry-type`, where the `type` removed
  from the `where` is never written after the row is created.

The first run had a thirteenth, and it was neither: the claim of
`34-job-claim-parent-filter` without its transaction, a real bug that
`check` passed. The write that stamps the queue lets go of the queue's row
when its statement ends, so a pause can mark the queue and list its jobs,
not yet committed, while the claim reads the queue as ACTIVE and starts
the job; the model took that write as a row lock and kept the lock outside
a transaction ([#162][#162]). With that fixed, the mutant is killed by
`no-job-runs-in-a-paused-queue`. A survivor is worth reading even when the
promises are right.

The 8 not covered: six conditions on a date or a foreign key that no
promise names (`04`, `06`, `07` twice, and the `queueId` next to the `id`
of `finish` in `33` and `34`), and in `07` a status guard and a
transaction around a write that changes only the period's end, a field no
promise names, so the write is in no model. Not all are harmless: without
the `queueId`, `finish` of `33` ends a job of another queue and takes one
off the count of the queue in the request, which can then pause with a job
running. That is a gap, in the promise (it speaks of the count, not of the
jobs) and in the model, which does not read the foreign key; in `34` the
same removal only accepts the wrong queue in the request.

Of the 20 not modeled, 19 are `unwrap-transaction`. In 15 the transaction
took a `FOR UPDATE` or an advisory lock; on the plain client that lock is
released when its statement ends, and the extractor lists it as not
covered (it leaves the lock out, which is what the database does, so these
could be given a verdict: [Next](#next)). In the other four the mutated
`$transaction` is the one inside a wrapper (`runInTx` of `25`, the client
subclass of `98`, `121` and `125`), which the extractor then no longer
reads as a transaction. The twentieth is a status guard dropped in
`39-payment-honest-provider`, whose only new finding sits at a write whose
value the extractor does not follow: the missing guard is real there, but
a finding at such code is not taken for a kill.

**What the built-in promises give for free.** 16 of the 135 kills (15
`drop-status-guard`, one `drop-row-lock`) are noticed by
`transition-is-guarded` alone, which looks at each write for a guard and
so sees a dropped guard by construction. The other 119 are noticed by at
least one more promise: 92 mutants by `terminal-is-final`, 34 by
`no-stale-transition`, 4 by `follows-transition-table`, 41 by a promise
the project wrote. A team reads `noticed by` to see which of its own
promises earn the score.

**A project that already has findings.** The same run on the 46 buggy
twins, which have 174 findings between them: 138 mutants, 96 killed, every
one by a finding its twin does not have, 23 survived, 9 not covered, 10 not
modeled. On the first run one of them was unknown: the checker failed on
the mutant, a bug of `check` ([#163][#163]) reported as no verdict, and
fixed since.

The 175 mutants of the fixed twins took 13 to 18 s on a Cloud Run job with
8 vCPUs, over six runs (a ballpark: the corpus projects are small, and
this says nothing of a real backend).

## Next

- **Hand-written specs.** Two ways to make a `.tla` spec say something of
  a mutant: check that the model extracted from the mutant still refines
  the spec under a declared mapping ([#25][#25]), or record the mutant's
  test runs and check them against the spec, as `conform` does against the
  extracted model. The first needs no test to reach the race, and is the
  one this line goes for.
- **Locks on the plain client.** A lock taken outside a transaction is
  left out of the model and listed as not covered; `mutate` then gives the
  mutant no verdict, though the model is exact there. Telling the entries
  that leave something out exactly from the ones that mean "anything may
  happen" would give 15 of the corpus's 19 not-modeled mutants a verdict
  ([#164][#164]).
- **A type check per mutant**, by the project's own `tsc`, for the
  operators that cannot keep types by construction.
- **The next operators**, in the order above, each with the corpus twin it
  reproduces ([#165][#165] tracks what is left open).
- **Cost.** A mutant reads the whole project again; only the models it
  changed are checked. A file-level cache of the parse is the first thing
  to add when a real project makes it slow.

[#25]: https://github.com/IsraelAraujo70/anabasis/issues/25
[#147]: https://github.com/IsraelAraujo70/anabasis/issues/147
[#162]: https://github.com/IsraelAraujo70/anabasis/issues/162
[#163]: https://github.com/IsraelAraujo70/anabasis/issues/163
[#164]: https://github.com/IsraelAraujo70/anabasis/issues/164
[#165]: https://github.com/IsraelAraujo70/anabasis/issues/165
