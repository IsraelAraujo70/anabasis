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
| `drop-row-lock` | a statement that is only `await x.$queryRaw` or `$executeRaw` with a template whose text holds `FOR UPDATE` or `pg_advisory_xact_lock` | the statement is removed | `31-transfer-lock-parent` (the same text); `02-order-ship-cancel`, `22-order-uuidv7` (one mutant per lock, the twin drops both) |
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
  used is not a site.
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
original's IR and the mutant's. Those are the models checked for the
mutant, and the report names them (`covered_by`). The promises that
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
| `killed` | a promise has a finding the original does not have | detected |
| `survived` | at least one model changed, every changed model was checked, and no finding is new | undetected: a gap in the promises (or a change that makes no difference, which only a person can tell) |
| `not_covered` | no model changed | undetected: a gap in the mapping, no promise reads this code |
| `not_modeled` | the mutant has a not-covered entry of the extractor, or a call not followed, that the original does not have | no verdict |
| `invalid` | the mutated file does not parse, or the project no longer extracts | no verdict |
| `unknown` | a changed model went over its budget, the checker gave an error, or the model the mutant may be in was already over its budget on the original | no verdict |

The order matters, and each rule is there against a wrong `killed`:

- `not_modeled` is decided **before** `killed`. Code the extractor does
  not follow is modeled as "anything may happen", which breaks promises by
  itself: a finding there is the model being coarse, not a promise
  noticing the bug.
- `invalid` is never `killed`: a mutant that does not parse was noticed by
  the parser.
- A model over its budget has no verdict. It is `unknown`, never
  `survived`, and never a pass, as in `check`.
- A finding the original already had kills nothing.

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
Mutants: 5 (4 killed, 1 survived, 0 not covered; no verdict: 0 not modeled, 0 invalid, 0 unknown)
Score: 80.0% (4 of 5); of the covered ones 80.0% (4 of 5)

Survived: every promise still holds with the mutation in place
  src/wallets/wallets.service.ts:33:44  relax-conditional-update
    removes `balance: { gte: amount }` from the `where` of wallet.updateMany
    checked on: Wallet, Wallet: balance-never-negative

Killed
  src/wallets/wallets.service.ts:54:50  relax-conditional-update
    removes `balance: 0` from the `where` of wallet.updateMany
    noticed by: closed-wallet-is-empty (Wallet)
```

(The numbers above show the shape; the measured ones are
[below](#on-the-corpus-twins).) Sections come in this order, each only
when it has a mutant: Survived, Not covered, Not modeled, Invalid,
Unknown, Killed. Every mutant is in exactly one.

`--format json`:

```json
{
  "mutate": 0,
  "checker": "everystate",
  "score": {
    "mutants": 5, "killed": 4, "survived": 1, "not_covered": 0,
    "not_modeled": 0, "invalid": 0, "unknown": 0,
    "score": 0.8, "covered_score": 0.8
  },
  "original": { "findings": 0, "too_large": [] },
  "mutants": [
    {
      "id": "relax-conditional-update@src/wallets/wallets.service.ts:54:50",
      "operator": "relax-conditional-update",
      "at": { "file": "src/wallets/wallets.service.ts", "line": 54, "column": 50 },
      "what": "removes `balance: 0` from the `where` of wallet.updateMany",
      "status": "killed",
      "covered_by": ["Wallet", "Wallet: closed-wallet-is-empty"],
      "killed_by": [{ "promise": "promise/closed-wallet-is-empty", "entity": "Wallet", "file": "src/wallets/wallets.service.ts", "function": "WalletsService.close" }]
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

<!-- corpus:results -->

## Next

- **Hand-written specs.** Two ways to make a `.tla` spec say something of
  a mutant: check that the model extracted from the mutant still refines
  the spec under a declared mapping ([#25][#25]), or record the mutant's
  test runs and check them against the spec, as `conform` does against the
  extracted model. The first needs no test to reach the race, and is the
  one this line goes for.
- **A type check per mutant**, by the project's own `tsc`, for the
  operators that cannot keep types by construction.
- **The next operators**, in the order above, each with the corpus twin it
  reproduces.
- **Cost.** A mutant reads the whole project again; only the models it
  changed are checked. A file-level cache of the parse is the first thing
  to add when a real project makes it slow.

[#25]: https://github.com/IsraelAraujo70/anabasis/issues/25
[#147]: https://github.com/IsraelAraujo70/anabasis/issues/147
