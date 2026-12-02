# Roadmap

Where anabasis goes after M4. The milestones M0 to M5 and their acceptance
tests are in [`plan.md`](plan.md); this file orders what comes next and why.
Each phase ends with an automated check or a measurable result, as in the
plan: do not start the next phase with the previous one red.

The order follows the risks in `plan.md`: first close v1 and prove the
contract on real code (risks 1 and 2), then make it easy to adopt, then
scale (risk 3), then widen the scope (risk 4) only with corpus cases.

## Goal: a stack-agnostic core

anabasis stays a tool for TypeScript backends, but its core (the IR, the
model and the checker) knows no framework, ORM or database. Each of those
enters as an adapter, and an adapter enters only with corpus cases, as any
new pattern does. v1 ships one adapter of each kind: NestJS, Prisma,
Postgres.

The three kinds differ in cost and in risk to the contract:

| Adapter | What it supplies | Cost |
|---|---|---|
| Framework (NestJS, Express, Fastify, Hono) | Where entry points are: routes, crons, consumers | Low: the IR already speaks of `http`, `cron`, `consumer` |
| Data access (Prisma, TypeORM, Drizzle, Kysely, raw SQL) | The schema, and which calls read, write, lock or open a transaction | Medium |
| Database (Postgres, MySQL, MongoDB, DynamoDB) | The concurrency semantics: isolation, locks, what is atomic | High: wrong semantics here is a silent false pass, so each database needs its rules in the model and corpus scenarios on the real database |

Hence the order after v1: frameworks, then SQL data-access libraries, then
other SQL databases, and document and key-value stores last, as research.

## Now: v0.5, close v1 (M5, trace conformance)

Status: done (M5 in [`plan.md`](plan.md#milestones); how it works and
what it cannot see in [`model.md`](model.md#trace-conformance)). Every
scenario of the nine cases records a trace of both twins, `anabasis conform`
checks it in CI against both twins' models, and stored real traces show it
failing on broken traces and on a model with a dropped transition.

- Instrument the corpus integration tests so each run writes a JSONL trace
  of the database statements per process.
- Map the trace onto the variables and actions of the generated model.
- Run `everystate conform` on every corpus scenario, buggy and fixed.

Done when: every Postgres scenario of the nine corpus cases conforms to its
extracted model, in CI, and a deliberately broken model (a dropped
transition) fails conformance in a test.

## Next: v0.6, first contact with real code

Status: in review ([`field-report.md`](field-report.md)). Four projects,
every finding triaged. On modeled code, 27.8% of the flagged writes (19.4%
of findings) are false alarms, one made by the abstraction; the target set
from it (at most 20% of writes, none from the abstraction) is not met yet.
The full check gives no verdict on any of the 57 entities within 120 s, so
the next field run waits on the patterns the report ranks first (#57, #61,
#64, #65), with a target of its own: a verdict on half the entities.

The corpus is written by us. The biggest open question is how many false
alarms and how much "not covered" anabasis gives on a backend it has never
seen.

- Pick 3 to 5 public NestJS + Prisma projects with status enums (MIT or
  similar), run `extract` and `check`, and record per project: entities,
  not-covered entries, verdicts, time, states.
- Triage each finding: real bug, false alarm, or unsupported pattern.
- Each unsupported pattern worth covering becomes a corpus case first (the
  rule in `plan.md`), then extractor work.
- Report real bugs upstream only after a person confirms them.

Done when: a public report (`docs/field-report.md`) with those numbers
exists, and the false-alarm rate on those projects is known and below a
target we set from the first run.

Acceptance, in detail:

- 3 to 5 projects, each with a permissive licence, status enums in Prisma,
  concurrent writes to those statuses and an active upstream; the report
  gives each one's URL, exact commit, licence and why it was picked. No
  project code enters this repository.
- `docs/field-test/` reproduces the run from scratch (`run.sh` clones each
  project at its commit, adds the `anabasis.toml` written for it, extracts
  and checks every entity within a time budget); the report says on what
  machine and with what budget.
- Per project: entities, processes, not-covered entries (and the distinct
  locations, by pattern), each entity's verdicts, time and states, or that
  the budget ran out.
- Every finding is triaged as a real bug, a false alarm or an unsupported
  pattern, in `docs/field-test/triage.tsv`, and the report gives the
  false-alarm rate and a target derived from it.
- Each unsupported pattern worth covering has an issue that starts with a
  corpus case. A bug found in a project is a draft in the report, never an
  issue or pull request upstream: a person confirms it first.

## v1.0, easy to adopt

- Distribution: prebuilt binaries per platform on GitHub Releases,
  `cargo install anabasis`, and an npm wrapper (the users are TypeScript
  teams), with everystate pinned or bundled.
- A GitHub Action that runs `check --changed origin/main` on pull requests,
  and `--format sarif` so violations show as code-scanning annotations on
  the right TypeScript line.
- A quickstart: from `anabasis init` to the first verdict on your own
  project in under 10 minutes, tested in CI against a sample project.
- Stable formats: version the IR and the JSON report, with a changelog.
- A stack-neutral IR: today it names Prisma and Postgres (an entity is a
  Prisma model with a `status` enum, isolation uses Prisma's names, the
  `advisory` lock is Postgres'). Split each into a generic meaning plus what
  the NestJS, Prisma and Postgres adapters supply, with no change in any
  corpus verdict. Cheap now, expensive after other adapters exist. Done
  when the acceptance list in [`plan.md`](plan.md#milestones) (IR v4) holds.
  Status: done (IR v4; the generic IR and the three adapters are in
  [`ir.md`](ir.md#adapters)).
- Contributor path: `CONTRIBUTING.md` ("a new pattern enters with a corpus
  case"), issue templates for "unsupported pattern" and "false alarm",
  labels, and a few `good first issue` items.

Done when: a person outside the project installs it, adds the Action and
gets a verdict on their repository without help, and the release is tagged
`v1.0.0`.

### Quickstart (#19)

Status: done. The README quickstart runs on `examples/quickstart`; the
`quickstart` CI job follows it from the README. It was seen failing in CI
with the sample's bug fixed, and, running the same script on a copy of the
repository, with a command broken, a step changed, the README's output out
of date, a diff that no longer applies, a block left without a directive
(fenced, indented or with tildes), a step still running when the budget
ran out, and the budget exceeded.

Acceptance:

- The README has a quickstart that goes from installing anabasis to a
  first verdict, then to a fix and a passing check, with the output a
  person should see. Until distribution lands it installs with `cargo
  install --path`; it switches to the release binaries then.
- It runs on `examples/quickstart/`, a small NestJS + Prisma backend
  written from scratch for it (not a corpus case) with one planted bug
  that a built-in promise finds, and on a person's own project with the
  same commands and their own path.
- A CI job takes the quickstart's commands out of the README itself (not
  a copy), runs them in order on a clean runner with no Rust cache, and
  fails when a command fails, when the verdicts or the counterexample
  differ from the output the README shows, or when the commands take
  more than 10 minutes.
- The job is seen failing before it is trusted: with the bug fixed in the
  sample (no verdict to find), with a quickstart command broken, and with
  the README's output out of date.

### Contributor path (#21)

Status: done. `CONTRIBUTING.md`, the "False alarm" and "Unsupported
pattern" issue forms with their labels (`false-alarm`,
`unsupported-pattern`, `triage`), and four `good first issue` items:
#49, #50, #51, #52.

Acceptance:

- `CONTRIBUTING.md` says how to build, run the test suite and the corpus,
  that a new pattern enters only with a corpus case (both twins,
  `expected.toml`, hand-written `expected-ir.json`, a scenario on
  Postgres), what tests must check (observable behaviour, a new rule seen
  failing with it broken), and the clean-origin rule.
- `.github/ISSUE_TEMPLATE` has a form for an unsupported pattern and one
  for a false alarm, each asking for what triage needs (the code, the
  `anabasis` output, the version), and the labels they apply exist.
- At least three real `good first issue` items are open, each with what
  to change, where, and how to know it is done.

### Distribution and the Action (#15, #16, #17)

Status: in review. Nothing is published until the maintainer tags a
release; until then each piece is proven by a dry run in CI.

- **Binaries (#15).** `.github/workflows/release.yml` builds
  `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` (static, so any
  glibc or musl distribution runs them), `x86_64-apple-darwin`,
  `aarch64-apple-darwin` and `x86_64-pc-windows-msvc`, each on a runner of
  its own architecture with no build cache, and packs each into an archive
  with a SHA-256 next to it. On a `v*` tag it checks that the tag, the
  crate and the npm package carry the same version, then creates the GitHub
  Release with the archives and `SHA256SUMS`, and publishes the crate and
  the npm packages. Run by `workflow_dispatch` it is always a dry run: the
  same builds and tests, the archives uploaded only as workflow artifacts,
  and no job that holds a secret or writes to the repository runs.
  `cargo publish --dry-run` passes in it, so `cargo install anabasis
  --locked` works once published.
- **npm (#16).** `npm/` is the `anabasis` package: a launcher, an
  `optionalDependencies` entry per platform (`@israelaraujo70/anabasis-linux-x64`, ...,
  each holding one binary), and everystate as a dependency pinned to the
  exact version CI uses, which the launcher hands the binary through
  `ANABASIS_EVERYSTATE`. `npm/scripts/pack.mjs` makes every package from
  the dry run's artifacts and refuses a binary whose SHA-256 differs from
  the one its build recorded. On every platform's runner a job installs
  the tarballs into an empty directory, with no Rust and no global
  everystate, and `npx anabasis check` reports the planted bug of
  `corpus/cases/02-order-ship-cancel/buggy` and passes its fixed twin.
- **Action (#17).** `action.yml` at the root, a composite action: installs
  the npm package (everystate with it), runs `anabasis check --changed
  origin/<base>` on pull requests and the full `check` elsewhere, fails
  with a clear message on a shallow clone, and writes the report to the job
  summary. A `format` input is passed through to `--format`, so SARIF needs
  no change to the Action's interface. `.github/workflows/action.yml`
  uses it (`uses: ./`) on every pull request against corpus cases.

Done when: on the pull request, the dry run passes on all five targets,
and each gate is seen failing where it should: a missing platform binary
(`npx anabasis` exits non-zero naming the platform), a wrong checksum
(`pack.mjs` refuses it), versions out of step (the version check
refuses them), a buggy corpus case (the Action's step fails) and a shallow
clone (the Action stops before checking).

### Stable formats and SARIF: acceptance

Status: done (#20, #18). How each format is versioned and how a report
maps to SARIF is in [`formats.md`](formats.md).

Versioned formats (#20):

- every JSON document anabasis prints opens with a field named after the
  format whose value is its version: `ir` in the IR (`extract`), `check`
  in the report of `check --format json`, `conform` in the report of
  `conform --format json`, `watch` on each line of `watch --format json`;
- the rule for when a version goes up is written once
  ([`formats.md`](formats.md)), and every bump is a `CHANGELOG.md` entry;
- tests read each format from the real binary and check its version field
  against the number the docs state, and each test is seen failing with the
  field removed or its number changed;
- `CHANGELOG.md` lists the changes since M0, from PRs #1 to #34 and the
  decision table.

SARIF (#18):

- `check --format sarif` prints one SARIF 2.1.0 log; it exits as `check`
  does (0, 1, 2);
- each violation is a result at its TypeScript file:line (a status no run
  reaches or leaves points at its line in `schema.prisma`), with the
  counterexample in the message text and as a `codeFlow` (one per offending
  transition), and every not-covered entry is a `warning` at its line;
- nothing the text report shows is missing: every verdict (holds and n/a
  too), note, slice size and unchanged entity is in the log, the whole JSON
  report rides in the run's `properties`, and a test checks that every
  location and every trace step of the JSON report appears in the results;
- paths are relative to the root of the git repository holding the
  project (to the project when there is none), so code scanning finds the
  file; `--changed` with `--format sarif` is refused, since code scanning
  would close the alerts of the entities left unchecked;
- a note on an entity or a promise (a pass with limits) is a `note`
  result, so code scanning shows it even when nothing is violated;
- a test validates the log of every corpus case against the official
  SARIF 2.1.0 schema, and is seen failing on a broken log;
- a workflow runs `check --format sarif` on buggy corpus cases on every
  pull request and uploads the logs with `github/codeql-action/upload-sarif`;
  the violations show as code-scanning alerts, and as annotations on the
  lines a pull request changes, on this repository's pull request.

## v1.x, the outside world and scale

- Declared assumptions for providers, queues and webhooks ("may arrive
  twice", "out of order", "answers A, B or nothing"), written in
  `anabasis.promises.ts` next to the promises.
- State explosion: symmetry between concurrent runs, and a report that says
  where the state space grew when a check gets slow.
- Counterexample-guided refinement (CEGAR): when a violation depends on a
  value outside the declared range or a dropped filter, refine instead of
  raising a false alarm.

Done when: each item has its corpus case and the corpus stays at zero false
alarms with the same verdicts on everystate and TLC.

### Declared assumptions (#22)

Status: done. Corpus case 39 (`39-payment-honest-provider`) gives its
verdicts on everystate and TLC and its traces conform on Postgres; the
reader, the extractor (IR v6) and the model follow the declarations; each
new rule has a hand-written-IR test in `tests/model.rs` seen failing with
the rule mutated; how it is modeled is in
[`model.md`](model.md#providers-and-declared-assumptions).

A provider, a queue or a webhook has no code to read. Without a
declaration the model stays adversarial, as today: an answer or a
callback may say anything, at any moment, any number of times. A
declaration can only take behaviours away, so each one is an assumption
the user states and the report repeats.

Acceptance:

- `anabasis.promises.ts` declares a provider and what it did with each
  row, decided once: `const gateway = provider<Payment, 'PAID' |
  'FAILED'>('gateway', ['PAID', 'FAILED'])`. That is the provider's
  phantom state; the database does not hold it, and a promise may read it
  (`gateway(p) !== 'PAID' || p.creditReturned === 0`).
- `answers(gateway, GatewayClient.prototype.charge, (id) => ({ id }))`
  says a function asks the provider about one row and returns one of its
  outcomes or nothing (`undefined` or a throw: a timeout, after which the
  provider may or may not have acted). `callback(gateway,
  Webhook.prototype.handle, (e) => ({ row: { id: e.paymentId }, outcome:
  e.status }))` says an entry point reports what the provider did with a
  row; it may arrive twice, late and in any order, which needs no
  declaration because it is what the model already does.
- `assume(gateway, 'honest')`: an answer or a callback says only what the
  provider has already done. Without it the provider is adversarial: its
  phantom state still exists, but an answer or a callback may say any
  outcome, whatever it did.
- Every declaration is typed against the code: a renamed method, a row
  field that is not on the model, an outcome the function cannot return
  or a report that reads a field of the wrong type fails the project's
  `tsc` (seen failing on case 39). What anabasis cannot read (a link whose
  row or outcome is not a plain path of the arguments, a function no
  entry point reaches, an entry point that is not a process) is an error
  or a note at its file:line, never a silent assumption.
- The model: the provider is an action of its own that takes the row's
  phantom state from nothing to one outcome at any moment and never again;
  an honest callback for the tracked row runs only after that, with that
  outcome; an honest answer is that outcome or nothing. A promise that
  names the provider keeps it in its slice; a slice whose processes link
  to an honest provider keeps its phantom state too, and otherwise the
  links stay adversarial, which only adds behaviours.
- Case 39 gives its verdicts on everystate and TLC: the buggy twin (no
  answer taken for a decline, credit given back) violates
  `no-credit-back-for-a-charged-card` at the write that gives the credit
  back; the fixed twin (no answer leaves the payment PENDING) holds; and
  the fixed twin without `assume(gateway, 'honest')` is violated at the
  same write by a forged FAILED, which a model test shows.
- `conform` reads the corpus traces with the phantom state chosen at the
  start and not observed: a trace conforms when some outcome explains
  every answer and every callback it shows, so a fake provider in a test
  that breaks its own declared honesty does not conform.
- Each new rule (the decision made once, honest callbacks after the
  decision, an honest answer that may be nothing, adversarial without the
  assumption) has a hand-written-IR test in `tests/model.rs`, seen failing
  with the rule mutated. The outbox and external calls as events (#45)
  build on these declarations.

#### Refinement (#24): acceptance

Status: done for the range (#24). The check report went to v3 for the
`refinements` it lists. How it works, and why it keeps the
contract, in [`model.md`](model.md#refinement).

- A user-promise violation that only an uncommitted value outside the
  followed range raised is refined: the range computed values are followed
  in widens (inputs and other chosen values keep theirs) and the promise is
  checked again, at most `MAX_REFINEMENTS` (3) times. A refined verdict is
  kept only from a model that stopped at no value; otherwise the unrefined
  verdict is reported, with a note.
- The report lists every refinement (range before and after, the
  statements that asked for it), in text and JSON.
- `docs/model.md` states the soundness argument: refinement removes only
  the assumption that a run commits a value it holds, never a step of the
  code.
- Corpus case `42-cegar-voucher-top-up`: the fixed twin (a top-up checked
  after its write and rolled back) was a false alarm on main, from the
  range; it passes with one refinement, and the buggy twin (the excess
  committed, then undone by a second write) stays violated at the same
  line. Both reproduce on Postgres, and their traces conform.
- `tests/model.rs`, hand-written IR: a value followed to its rollback (and
  the non-transactional twin untouched),
  a refined round that still stops (the unrefined verdict stands), the
  cross-review's case (a stop on a value that keeps the promise must not
  hide a later commit), and the limit. Each was seen failing with the rule
  mutated: no refinement, refining every violation, the followed range
  ignored, inputs widened with it, the limit off by one, keeping a round
  that stopped.
- Same verdicts and state counts on everystate and TLC.
- Not in #24: reintroducing a filter the IR dropped. The IR does not keep
  those filters; once it does (#28, #42), that refinement needs its own
  corpus case (decision in `plan.md`).

### v1.x, richer promises and real-backend patterns

Real NestJS + Prisma backends state their invariants over more than one row
and use patterns the extractor does not follow yet. This phase comes before
the v2 adapters: depth on one stack before breadth across stacks. Each item
is an issue in the milestone of the same name, with a corpus case in a
neutral domain.

- Precision: compare-and-set against a status read earlier, rows found only
  after a write sets the lookup field, app-generated ids, mapper functions,
  locks on a parent row, enum discriminators (#36).
- Ambient transactions through async-local storage, and catch paths around
  non-database calls (#37).
  Acceptance for #37 (cases 25-order-ambient-tx and
  26-payment-provider-catch). Status: done, in review; no new IR shape (an
  ambient transaction is a `transaction` with `wrapper`, a catch path an
  opaque `if`), so the IR stays v4:
  - `[transactions] ambient` in `anabasis.toml` names the injected clients
    that route each call to the transaction a wrapper keeps in async-local
    storage. A configured wrapper whose callback takes no client
    (`runInTx(async () => ...)`) is a `transaction` in the IR around every
    statement its callback sends through an ambient client, however deep in
    repositories; a statement through such a client outside any wrapper is a
    plain statement, and one through the plain client inside the wrapper
    runs outside the transaction and is havoc, as inside any transaction. A
    wrapper called while one is open joins it. An ambient client handed to
    code the extractor cannot read, and an ambient wrapper whose body opens
    no `$transaction` the extractor can follow, are havoc with a not-covered
    entry (`tests/unrecognized.rs`); so is any ambient wrapper whose body is
    not `if (store.getStore()) return work(); return
    prisma.$transaction((tx) => store.run(tx, work), options)` on a
    store of its own file that nothing else enters (`docs/ir.md`).
  - A `try/catch` whose `try` block reaches no database statement (no
    Prisma call, no call to a function that makes one, no call that is
    handed a client) and does not leave early is an `if` with an opaque condition whose `then` is the
    catch body; the caught error is an unknown value. A `try` that can reach
    the database keeps today's rule: havoc and a not-covered entry at the
    `try`, unless the catch only rethrows. `tests/unrecognized.rs` holds a
    `try` with a provider call and a database write, which stays havoc, a
    guard inside a database-free `try` (it guards nothing: its throw goes to
    the catch) and a catch write of a status the `try` reassigns (unknown).
  - Case 25 gives `stock-never-negative` violated at the decrement in the
    buggy twin (the stock read before `runInTx` opens) and holds in the
    fixed twin (lock, read and decrement in it); case 26 gives
    `terminal-is-final`, `transition-is-guarded` and `no-stale-transition`
    violated at the catch's `FAILED` write with `PAID -> FAILED` in the
    buggy twin, and every promise holds in the fixed twin. Both scenarios
    reproduce the bug on Postgres and conform (M5); everystate and TLC
    agree on verdicts and state counts.
  - `tests/model.rs` pins the verdicts both IR shapes must give: a lock
    taken after the read protects nothing the code tested, and a catch path
    is one more branch after the read.
- `Decimal` and fixed-point fields in promises (#38).
- Bounded models with several rows per entity and foreign keys, with
  symmetry (#39, with #23).
- Promises over related rows: count, sum, for all, exists (#40).
- Unique constraints (#41); write filters on a related row and fields read
  by `findMany` (#42).
- Promises about a step and about history (#43); constant lookup tables
  beyond transition tables (#44).
- Outbox causality and external calls as events (#45, with #22); time and
  leases (#46, done).
- A baseline of known findings, so CI fails only on new ones (#47).
- Calls resolved through dependency injection and function values, with a
  budget (#66). In two steps:
  - *PR 1, the seams (in progress).* The interpreter knows no stack by
    name: a `DataAccess` trait with Prisma behind it (every Prisma name
    under `src/adapter/prisma`), the framework answering "which providers
    does the container inject for this token into this class" (NestJS
    from the `@Module` graph: a set, nothing, or "cannot say"), and a value
    that is a set of alternatives, whose calls become alternatives of the
    IR. Done when no corpus verdict, trace, not-covered entry or
    `expected-ir.json` changes (the suite with TLC is green), each trait
    has a unit test with a fake implementation, and `git grep` finds no
    Prisma name in `src/extract`.
  - *PR 2, the resolution.* An inclusion-based points-to analysis with
    1-CFA and a budget on depth and size for function values (callbacks,
    constant maps of strategies, factories) and the providers PR 1 leaves
    to the type (`useValue`, `useFactory`); calls resolve to a set of
    targets taken as alternatives, and where the budget runs out or the
    value comes from outside, `havoc` and an `uncovered` entry. Corpus
    cases 43-order-di-tokens, 44-payment-strategy-map, 45-job-callback;
    the report counts calls resolved to one target, to several and to
    `havoc`. Done when the three cases give their verdicts on everystate
    and TLC, the corpus verdicts do not change, each resolution rule has a
    test seen failing with the rule mutated, and `tests/unrecognized.rs`
    has a line for each case that must stay `havoc`.
- Liveness promises (#26): answered, they are `promise`s on the committed
  row until repairs can be certain ([why](model.md#promises-about-what-happens-later));
  corpus case `41-payment-failed-refunded` kills a run between two
  autocommit writes on Postgres.
- The two shapes that made every consumer and request path of a large
  real monorepo havoc (#99, #98). Status: done, in review; no new IR
  shape, so no IR bump:
  - A `try/catch` around database work (#99, case
    `99-order-consumer-catch`, a generic consumer base class whose
    `consume` wraps the handler): the catch is taken from every place an
    exception can leave the `try`, a transaction it leaves rolled back
    (outside one, what ran stays); a catch that rethrows is a run that
    stops. A `try` with a `var`, a catch parameter with a default, a
    `finally` that reaches the database or leaves early, or a transaction
    that asks a provider or makes a counted call stays havoc
    (`tests/unrecognized.rs`, and unit tests in `extract/ops.rs`).
  - `runTransaction` as a method of the project's `PrismaClient` subclass,
    with an after-commit queue and the async-local store in another module
    (#98, case `98-payment-client-subclass-tx`): the method is followed
    through `DataAccess::client_member`, the store's every reference in the
    project is checked, and the queued hooks run after the commit. A queue
    the extractor loses track of, a store another module enters, a method
    two subclasses declare, and hooks run before the commit stay havoc
    (`tests/unrecognized.rs`).
  - Case 99 gives `terminal-is-final`, `transition-is-guarded` and
    `no-stale-transition` violated at the catch's ON_HOLD write in the
    buggy twin; case 98 the same three at the after-commit hook's VOIDED
    write; every promise holds in both fixed twins, on everystate and TLC.
    Both scenarios reproduce the bug on Postgres and conform (M5).
- Two adapter shapes that kept a correctly guarded write of a real pair from
  being seen as guarded (#121, #122). Status: done, in review; no new IR
  shape, so no IR bump:
  - The ambient wrapper's store as a static field of a helper class, joined
    through a static helper and re-exported by a barrel file (#121, case
    `121-booking-static-tx-store`): `TxContext.storage` counts as a module
    constant once the class has no parent and no decorator, holds only that
    field, helpers returning its `getStore()` and an empty constructor, and
    every reference to the class in the project (followed through `export
    *` and `export { } from`) is `.storage.getStore()`, the wrapper's own
    `.storage.run` or a helper call. Another static method, a subclass, a
    write of the field, an async helper and a namespace import stay havoc
    (`tests/unrecognized.rs`).
  - `const { id, lines, ...rest } = order; update(id, { ...rest })` (#122,
    case `122-order-domain-save`): the rest of a known object is that object
    without the keys the pattern took, and the rest of anything else is an
    opaque object that surely lacks them. A `data` that lacks a relation
    field writes nothing through it; a relation left in the spread is still
    a nested write (`havoc`), and so is any `data` that lacks none
    (`tests/unrecognized.rs`). The rest is a copy of the top level, so it no
    longer makes its source escape: it is checked one level down like the
    other names of the pattern (`fixtures/escape`).
  - Case 121 gives `terminal-is-final`, `transition-is-guarded` and
    `no-stale-transition` violated at the status write in the buggy twin
    (the read is before `runTransaction`), case 122 the same three at the
    repository's save (no lock); every promise holds in both fixed twins, on
    everystate and TLC. Both scenarios reproduce the bug on Postgres and
    conform (M5).
  - Left out: a nested create of rows the extractor cannot see into
    (`lines: { create: lines }`) is still havoc (#127); a CommonJS
    `require()` of the store's module is not seen, as on main for a
    module-constant store.

Done when: every issue of the milestone is closed, the corpus stays at zero
false alarms, and everystate and TLC agree on every model.

#### Promises about a step and about history (#43)

Status: done (IR v10; [how](model.md#steps-and-history)). Case 35 gives its
verdicts on everystate and TLC, and its scenario's traces conform to their
own twin's models.

Two forms join `promise` in `anabasis.promises.ts`, typed by the
`anabasis.d.ts` that `anabasis init` writes:

```ts
step<Job>('starts-only-from-the-queue', (before, after) =>
  before.status === after.status || after.status !== JobStatus.RUNNING ||
  ((before.status === JobStatus.QUEUED || before.status === JobStatus.RETRY) &&
    !ever(before, (j) => j.status === JobStatus.CANCELLED)));
promise<Job>('cancelled-never-done', (j) =>
  j.status !== JobStatus.DONE || !ever(j, (past) => past.status === JobStatus.CANCELLED));
```

Acceptance:

- `step<Row>(name, (before, after) => ...)` is checked on every step
  that changes the committed row: `before` is the committed row before it,
  `after` the committed row after it (a transaction is one step, at its
  commit). Creating the row is not a step, and neither is a write that
  changes nothing the promise's model holds, so a step promise must hold
  when the row is the same before and after: the promises file refuses one
  that may not, at its line (found by the cross-review: `after.version >
  before.version` passed while a write of the status alone broke it). A
  violation is at the step's statement.
- `ever(row, (r) => e)` holds when `e` held on the committed row at some moment
  since it was created, the present included; in a step, up to `before`. An
  `ever` inside another is about the moments up to the one the outer looks
  at, so "never came back to Y" is
  `!(r.status === Y && ever(r, (p) => p.status !== Y && ever(p, (q) => q.status === Y)))`.
  `e` is the same subset as a promise (status, `Int` fields, literals, `&&`,
  `||`, `!`).
- The model gets one boolean per distinct `ever`, per row, committed like
  the status, and only in the model of a promise that uses it. A row nothing
  creates starts with any history that agrees with its row (its past is
  unknown), so a history promise cannot pass on a past the model made up.
- A field a kept write's filter tests (`where: { cancellations: 0 }`) joins
  the promise's model even when the promise does not name it, with the
  writes of that field, until the set closes (backward slicing, step 2 of
  [`plan.md`](plan.md#how-it-decides-what-matters)). Without it the fixed
  twin of case 35 is a false alarm.
- Anything else in a `step` or an `ever` (a call, a row from outside the
  `ever` callback inside it) is an error at its file:line.
- Corpus case `35-job-step-history`: the buggy twin breaks both promises
  (at `start` and at `finish`, after cancel, the worker's stop report and a
  retry that asks only for FAILED); the fixed twin, whose retry also asks
  for no cancel, passes both; the same verdicts and state counts on
  everystate and TLC; the scenario shows the path on Postgres, each twin's
  trace conforms to its own models, and the buggy trace leaves the fixed
  twin's model.
- Every rule above has a hand-written-IR test in `tests/model.rs`, seen
  failing with the rule mutated: `ever` remembers a status the row left, a
  filter that decides a kept write joins the slice, `ever` in a step stops
  before it, a create is not a step, the history is the committed rows, a
  row nothing creates may have any past, `ever` nests, code the extractor
  cannot follow may pass through any row.

#### `Decimal` fields (#38)

Status: in review (IR v9).

**The abstraction: scaled integers.** A `Decimal(p, s)` column holds an
integer number of `10^-s` units, and Postgres adds and subtracts such
values exactly, with no rounding. So the model keeps each tracked
`Decimal` field as that integer, with the same machinery as an `Int`: the
range `[check] values` counts units, and is widened to the literals of the
model. Prisma's `Decimal` with no `@db.Decimal` is `Decimal(65, 30)` on
Postgres. Sign only was rejected: it cannot follow `balance.lt(amount)`
followed by `{ decrement: amount }` (positive minus positive is any sign),
so the fixed twin of case 27 would be a false alarm. Both (sign as a
fallback when a literal does not fit the range) is left to refinement
(CEGAR): one abstraction until a case needs two. Integers in a common unit
add up across rows, which #40 needs for sums: a sum over rows of fields of
one scale is a sum of integers in the same unit.

Acceptance (all met on the pull request):

- Corpus case `27-wallet-decimal`: the balance is a `Decimal(19, 4)`,
  debits use `{ decrement: amount }` after a `balance.lt(amount)` test. The
  buggy twin tests and debits in two transactions, the fixed one in one
  transaction behind `FOR UPDATE`. `balance-never-negative` (`w =>
  w.balance.gte(0)`) is violated at the buggy decrement and holds on the
  fixed twin, on everystate and TLC, with the same number of states; its
  scenario shows the balance at `-10.5000` and `0.0000` on Postgres, its
  traces conform (M5) to their own twins, and the buggy trace is outside
  the fixed model.
- **IR v9.** A `Decimal` field a promise names is in `fields` with `"type":
  "decimal"` and its `scale`; a literal that is not an integer is `{"dec":
  "0.5"}`, exact; sums and differences are `{"plus": [a, b]}` and
  `{"minus": [a, b]}` ([ir.md](ir.md#what-changed-from-v8-and-why)).
- **Promises.** `.gt`, `.gte`, `.lt`, `.lte`, `.eq` and their long names
  on a `Decimal` field, against a number, a decimal string (`'0.01'`) or
  another field. Errors at file:line: a literal that is not a whole number
  of the field's units, `>=` on a `Decimal`, a method on a field that is
  not a `Decimal`, any other method, and a promise naming numbers of
  different scales (its model counts one unit).
- **Code.** `new Prisma.Decimal(x)` and `Prisma.Decimal(x)` are `x`; the
  same comparisons are a `cmp`, `.isZero()` is `= 0`; `.isNegative()` and
  `.isPositive()` stay opaque (Decimal.js calls `-0` negative, and the
  model has one zero); `.plus` / `.add`, `.minus` / `.sub` and `.negated()`
  are followed exactly; `data` and `where` on the field take a Decimal, a
  decimal string or a number.
- **Reported, never dropped.** `.mul`, `.div`, `.toDecimalPlaces` and any
  other method, `Number(d)`, `multiply`: `"?"` with an `uncovered` entry
  in a write, opaque in a test (`tests/unrecognized.rs`, the `Till`
  controller of `fixtures/unrecognized-values`). A literal of the code that
  is not a whole number of the model's unit is any value, named in a note.
- **The grid is a bound, and said.** An input with more decimal places
  than the column is rounded by Postgres when written, while a test in the
  code sees it unrounded; the model does not follow that. Every report of
  a decimal model says so, and `model.md` lists it with the passes that
  are not proofs.
- **Conform.** A trace writes a `Decimal` in fixed notation; conform reads
  it into units exactly, and a value finer than the unit leaves the
  verdict inconclusive, never rounded. It counts in the greatest common
  divisor of the values the trace shows when every literal fits it (case
  27's traces check in 0.35 s instead of 25 s).
- **Model tests** in `tests/model.rs`, each seen failing with its rule
  mutated: a decrement after a `.lt` test with and without `FOR UPDATE`;
  integer and decimal literals in one unit; a literal finer than the unit;
  `.plus` / `.minus` / `.negated()`; a `"?"` value; the unit note; conform
  reading decimals exactly and never rounding.

- **NaN and JavaScript comparisons** (from the cross-review). A Decimal may
  be NaN and Postgres stores it: in a decimal model every number may be
  NaN, Decimal.js comparisons with it are false, sums give it, and filters
  compare it as Postgres does. Seen on Postgres: without an `isFinite`
  test, the fixed twin's `withdraw(id, 'NaN')` left a NaN balance; both
  twins now refuse it, and the scenario shows it. `<` and `===` on a
  Decimal.js object are opaque.
- **Columns finer than a millionth** (Prisma's default `Decimal(65, 30)`)
  count millionths; `@db.Decimal` with no scale is an error in a promise.

Left out: `new Decimal(x)` from the `decimal.js` package (only Prisma's
re-export is read; a write using another one's value is `"?"` and
reported), and `+` / `-` on `Int` values, which the same IR forms could
carry.

#### Several rows, foreign keys and symmetry (#39, #23)

Status: done, in review (IR v8; how it works in
[`model.md`](model.md#several-rows)). Case 28 gives its verdicts on both
checkers, symmetry takes it from 1,060,410 to 20,592 states with 3 rows, and
every new rule has its test. What changed from the list below while doing
it: the row bound is one number for the model (`[check] rows`), not per
entity; a create needs no name for its row (a relation read through another
row is a function fixed for the behaviour); conform lists the model of a
promise over two rows as not checked; case 30's numbers wait for #40, whose
promises it needs.

Today a model holds one row per entity, which is enough for promises about
one row at a time. A promise that relates rows (two holds of one seat, the
jobs of a batch, a row and the row its foreign key names) needs several rows
in one model, and the rows cost states, so symmetry comes with it.

Done when:

- `[check] rows` in `anabasis.toml` (2 by default, `[entities.X] rows` per
  entity) bounds the rows of each entity in a model that needs more than one;
  a pass holds within it, as within the instance bound, and the report gives
  the row bound of every model.
- A promise with two parameters, `(a, b) => ...`, must hold for every two
  different rows of its entity, and may compare their ids and foreign keys
  (`a.seatId !== b.seatId`).
- The IR carries the foreign keys a promise or a statement relates rows by
  (a field, the entity it references), a model a tracked key references or a
  row lock names is an entity (with no status and no fields, a row is present
  or absent), a `create` names its new row, and a read whose whole filter the
  IR keeps (keys, status, tracked fields) is exact: it finds a matching row
  when one is committed (or its transaction wrote one) and nothing otherwise.
- Locks on a row of another entity are modeled (the fixed twin of case 28
  locks the show).
- Symmetry: the concurrent runs of a process and the rows of an entity are
  interchangeable, and the generator says so (`SYMMETRY`), with no event or
  constant naming one of them. everystate and TLC give the same verdicts and
  the same state counts with it.
- The report says where a model's state space grew: per model, the distinct
  states, the bounds (instances, rows, value range), whether symmetry was
  used, and the process whose runs account for most states.
- Case `28-booking-seats` gives the verdicts of its `expected.toml` (buggy:
  `one-active-hold-per-seat` violated at the create; fixed: holds), with a
  hand-written `expected-ir.json` per twin and its traces conforming (M5).
- `docs/model.md` records the states of case 28 and of case 30
  (`job-batch-complete`, #40) with 3 rows, with and without symmetry, on both
  checkers.
- Every new rule of the model (several rows, exact reads, keys, locks on
  another entity's row, symmetry) has a hand-written-IR test in
  `tests/model.rs`, seen failing with the rule mutated.

Designed for, not built here: promises over related rows (count, sum, for
all, exists, #40) are terms of the same `holds` grammar over the rows a key
relates, which the model already holds; unique constraints (#41) are a
statement that fails when it would duplicate a key tuple among the rows;
filters on a related row (#42) are filter terms that go through a key
(`seat.showId`).

#### #44, constant lookup tables

Status: done (case 36, `extract/lookup.rs`; how it reads in [`ir.md`](ir.md#constant-tables)).

A module-level `const` typed `Record<K, V>` (or an object literal with only
literal keys) whose values are statuses, enum members, numbers or arrays of
them is read like a `*_PREDECESSORS` table is today, whatever its name. Done
when all of these hold:

- An index by a literal or an enum member (`NEXT_STEPS[StepType.FETCH]`)
  folds to that key's value, as today for `SHIPMENT_PREDECESSORS[to]` with a
  literal `to`.
- An index by a value the model does not hold (an input, a field of a read
  the IR does not track: `OUTCOME_STATUS[outcome]`, `NEXT_STEPS[step.type]`)
  splits the run on the table's keys, one opaque branch per key, and folds
  the rest of the run with that key's value. A later test of the looked-up
  value (`status === StepStatus.DONE`) is then decided per branch; joining
  the values instead loses the tie and raises a false alarm (the model test
  `a_lookup_joined_over_its_values_loses_the_tie_and_false_alarms`).
- A TypeScript type is no promise at run time, so an index may miss the
  table: an input (`body.outcome`) adds a branch where the lookup is
  `undefined`, and Prisma leaves a field set to `undefined` alone, so that
  write sets no status. Only a key the database guarantees (a field typed by
  a schema enum the table covers, like `step.type`) or a literal the table
  has goes without that branch.
- `for ... of` over a looked-up array runs once per element of that key's
  value; `.length` of it is that value's length, an integer for promises.
- A table the extractor cannot trust (a spread, a value that runs code,
  changed in memory anywhere, directly or through an alias of one of its
  arrays) is not split on: an index into it is unknown, and the statement
  that uses it is `uncovered` with its file and line, as any value the
  extractor cannot evaluate.
- Corpus case `36-workflow-plan`: `finish` writes `OUTCOME_STATUS[outcome]`
  and creates `NEXT_STEPS[step.type]`. The buggy twin creates them on any
  outcome and breaks `no-dependents-before-done` (`status = DONE or
  dependentsCreated = 0`, the one-row part of the promise); the fixed twin
  creates them only on DONE and passes, with nothing uncovered, on
  everystate and TLC with the same state counts. The whole promise, "every
  step with a prerequisite has a DONE prerequisite", needs two rows and
  waits on #39 and #40; the scenario checks it on Postgres meanwhile.

#### Precision pack (#36)

Status: done (IR v7 for compare-and-set, rows found only after a write,
app-generated ids, mappers and enum discriminators; locks on a parent row
need no IR change, with case `48-payout-parent-lock`).

Each rule below turns correct code that anabasis reported as a false alarm
(or havoc, or an error) into a precise model, and none may drop a behaviour
the code has.

| Case | Pattern | Before #36, on the fixed twin |
|---|---|---|
| `20-order-cas-webhook` | a write filtered by `status: current.status`, the status a read saw | filter dropped: every promise but `no-dead-state` violated |
| `21-payment-provider-ref` | a webhook finds the row by `providerRef`, which only the request's last write sets | the lookup may hit before the write: PAID -> PROCESSING |
| `22-order-uuidv7` | `id: uuidv7()` in the create's `data`, then `FOR UPDATE` by id | the id stops being generated: the lock may run before the row exists |
| `23-order-mapper` | guards on `OrderMapper.toDomain(row)`, with the read in a variable or awaited inside the call | the read leaves the IR and the test is opaque; awaited inside the call, it becomes havoc |
| `24-ledger-entry-type` | a promise that reads `type` (an enum that is not the status) as a discriminator | the promises file is an error |

The parent-lock rule enters on `31-transfer-lock-parent`, which #40 writes;
its count across rows stays #40's, as does the count of FEE rows in case 24.

Done when:

- **Compare-and-set.** A write whose `where` sets the status to a read's
  status (`status: x.status`, also through `equals`) matches only while the
  row still has the status that read saw; it is guarded for
  `transition-is-guarded`, and for `no-stale-transition` it lands only on a
  status the run's tests allowed. A read that may have found no row, or a
  value that is not a read's status, keeps today's meaning (filter dropped).
- **Set before found.** A unique field with no `@default` that no create
  sets, and that no raw SQL or havoc may set, can name the tracked row only
  after a committed write set it; until then a statement naming the row by
  it misses. Any create, raw write or havoc that may set it removes the rule
  for that field.
- **App-generated ids.** A create whose `data` sets a unique field to a call
  of a random id generator imported from a known package (`uuid`'s `v4` and
  `v7`, `randomUUID` from `node:crypto` or `crypto`, `nanoid`, `ulid`,
  `@paralleldrive/cuid2`'s `createId`), written in the `data` itself, keeps
  the field in `generated`. Any other value (a variable, a time-based or
  name-based UUID, a local helper) takes it off, as today.
- **Mappers.** A plain function or static method with no database work
  (`toDomain(row)`) is followed, so a field it copies keeps the read's
  status and a guard on the mapped object is a guard on the read. A read
  awaited inside the call's arguments is a read, not unawaited work. A
  mapper that changes the field, or that the extractor cannot read, keeps
  the value unknown.
- **Parent locks.** `FOR UPDATE` on another model's row named through a
  field of a read of the tracked row (`doc.folderId`) is the same lock for
  every process that names it that way, and excludes them while held; a
  parent named any other way protects nothing, as today.
- **Enum discriminators.** A non-status enum field a promise names is
  tracked: creates set it, reads and conditions test it (`===`, `!==`,
  `includes`), a write's `where` may filter on it, and a write that sets it
  is a step. A promise may compare it with a value of its enum.
- Cases 20 to 24 give the verdicts of their `expected.toml` on everystate
  and TLC with the same state counts, each with a hand-written
  `expected-ir.json`; the extractor produces them; every fixed twin passes.
- Each rule has a hand-written-IR test in `tests/model.rs` (sketched in phase
  A, ignored until phase B) seen failing with the rule mutated, and an entry
  in `tests/unrecognized.rs` for its fallback (a mapper that writes the
  field, a generator the extractor does not know, a field a raw write sets).
- Every scenario's traces conform to their own twin's models.

#### Time and leases (#46)

Status: done (IR v6; how it works in
[`model.md`](model.md#leases)).

A worker takes a job by writing the time into `leasedAt`; it owns the job for
`LEASE_MS`, and a redelivery may take the job over only after that. The
worker that lost the job must not write it any more, which the code enforces
with a fencing token (`leaseToken`: the delivery attempt of the take that
holds the lease, in the `where` of every later write). Case `40-job-lease`:
the buggy twin takes a running job over without looking at the clock and
finishes without the token; the fixed twin takes over only when `now >=
leasedAt + LEASE_MS` and the delivery is newer than the lease, with the token
it read in the take's `where`, and finishes with `where: { leaseToken }`.

Acceptance, all met:

- `anabasis.promises.ts` declares a lease with
  `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)` (`ms` a literal or a
  constant declared in the project; `anabasis init` writes its declaration,
  so `tsc` checks the field). It gives two promises, reported and sliced like
  any user promise:
  - `job-lease/after-expiry`: a write of the clock into `leasedAt` on a row
    whose lease another run holds lands only when `now >= leasedAt + ms`.
    Taking a row nobody holds, and the holder renewing its own lease, are
    fine;
  - `job-lease/fenced`: a run whose lease another run took writes the row
    no more (the lease is lost when it is taken over, not when it expires:
    a worker past its lease that nobody replaced may still finish).
- The clock is abstract and only moves forward. `new Date()` and
  `Date.now()` are reads of it; a write of the clock into a time field stamps
  the row. A test of a stamp read from the row against the clock plus a
  constant the extractor can read (`Date.now() < j.leasedAt.getTime() +
  LEASE_MS`, in any of its spellings) is modeled; the model only keeps, per
  stamp, how many of the waits the code and the promise compare with have
  passed since it, a level that time may raise and never lower.
- Any other comparison of times (two stamps, a time from the request,
  equality, scaling, a clock read before a statement that runs before the
  comparison) is `"opaque"`, and a written instant other than the clock or
  `null` is any instant, each with a not-covered entry at its file and line:
  `tests/fixtures/unrecognized-times` holds one line per pattern, seen
  failing with the rules broken.
- Every required integer of the lease's entity is tracked, so the token a
  takeover is fenced on is in the model although the promise does not name it.
- On case 40 the buggy twin breaks `job-lease/after-expiry` at the takeover
  and `job-lease/fenced` at the finish, the fixed twin breaks nothing, with
  the same verdicts and state counts on everystate and TLC; the built-in
  promises hold on both.
- Every new rule has a hand-written-IR test in `tests/model.rs`, seen
  failing with the rule mutated: a takeover that never reads the clock, a
  fenced takeover after the wait (with the row's level tied to the stamp the
  same step read), a wait tested on the read but not fenced (two
  redeliveries), a finish without the token, and an opaque time test that
  guards nothing.
- Both scenarios of case 40 run on Postgres with the clock the code reads
  moved by hand (`vi.useFakeTimers({ toFake: ['Date'] })`): a redelivery
  inside the lease (buggy takes over, fixed refuses) and a worker coming
  back after its lease was taken over (buggy overwrites the result, fixed
  refuses); their traces conform to their own twin's models, and the buggy
  trace is outside the fixed IR.
- `conform` does not observe the time field's level (a trace has instants,
  not when time passed); the rest of a step's values are observed as before.

### Baseline of known findings (#47)

Status: done. The file format and the reports are specified in
[`formats.md`](formats.md#the-baseline-of-known-findings); this section
keeps the design and the acceptance tests.

A team adopting anabasis on a backend with findings it cannot fix at once
still wants CI to fail on the next one. `anabasis.baseline.toml`, next to
`anabasis.toml`, lists the findings the project accepts for now:

```toml
# Findings this project accepts for now: `anabasis check` exits 0 while no
# other finding appears. Rewrite with `anabasis check --update-baseline`.
baseline = 1

[[finding]]
promise = "terminal-is-final"
entity = "Order"
file = "src/orders/orders.service.ts"
function = "OrdersService.ship"
transition = "CANCELLED -> SHIPPED"
reason = "ship takes a lock in the next release"   # optional, kept on rewrite

[[finding]]
promise = "transition-is-guarded"
entity = "Order"
file = "src/orders/orders.service.ts"
function = "OrdersService.ship"

[[finding]]
promise = "no-dead-state"
entity = "Booking"
state = "AWAITING_PAYMENT"
dead = "dead-end"                                   # or "unreachable"

[[finding]]
promise = "promise/closed-wallet-is-empty"          # a user promise, named as in SARIF
entity = "Wallet"
file = "src/wallets/wallets.service.ts"
function = "WalletsService.close"
```

**How a finding is named.** One entry is one finding, with no line or
column, so that code moving above it leaves it known:

| Finding | Its name |
|---|---|
| a transition a write can make that breaks `terminal-is-final`, `no-stale-transition` or `follows-transition-table` | promise, entity, file, function, transition |
| a write that constrains no status (`transition-is-guarded`) | promise, entity, file, function |
| a dead status (`no-dead-state`) | promise, entity, status, `unreachable` or `dead-end` (not its line in the schema) |
| a step that breaks a user promise | `promise/<name>`, entity, file, function |

`function` is the chain of named functions that holds the write in the
source (`Class.method`, `Class.method/inner`; `(top level)` for none), not
the entry point: one write inlined into several entry points is one
finding. A finding at code the extractor cannot follow (a not-covered
entry at the same place) is named `opaque = true`, so an ordinary entry
never accepts it and the file shows what such an entry accepts.
The transition is part of the name, so accepting `CANCELLED -> SHIPPED` at a
write does not accept `DELIVERED -> SHIPPED` at the same write. Entries
count: two writes of the same name in one function need two entries, and
the ones past the count, in source order, are new.

**What `check` does with it.**

- Each finding is `known` (an entry matches it) or `new`. The verdicts do
  not change: a known violation is still `violated`.
- Exit code: 0 when no finding is new (and no error), 1 when one is, 2 on an
  error. Without the file, nothing changes.
- An entry no finding matches is *no longer found* (the bug was fixed, or
  the function renamed): listed in the report, and it does not fail the
  check, so fixing a bug never breaks CI.
- With `--changed`, entries about slices not checked are neither matched nor
  stale.
- A file of another version, an entry missing a field of its kind, or an
  unknown promise is an error (exit 2) naming the file, never an empty
  baseline.
- Not-covered entries are not findings and stay out of the baseline: they
  never failed the check.

**`check --update-baseline`** runs a full check and rewrites the file: one
entry per finding, sorted, keeping the `reason` of each entry that still
matches, dropping the ones no longer found. It exits 0 when it wrote the
file and refuses `--changed` (exit 2), since a partial check would drop the
entries of what it did not check.

**In the reports** (PR #53's formats; the JSON report goes from `check` 1 to
2, an added field):

- JSON: a top-level `baseline` with `file`, `known`, `new` (counts, one per
  transition or finding) and `stale` (the entries no longer found, as in the
  file); each transition of a write finding, and each other finding, has
  `baseline: "known" | "new"`; every write finding and user finding carries
  its `function`, baseline or not.
- Text: each offending transition or write says `known` or `new`, and a
  closing line counts known, new and no longer found, listing the last.
- SARIF: every result has `partialFingerprints["anabasisFinding/v1"]`, the
  name above without the transition (a write's result holds all its
  transitions), so code scanning keeps tracking an alert when its line
  moves. With a baseline, each result has `baselineState`: `unchanged` when
  all it holds is known, else `new`; a known result also has an `external`
  suppression ("accepted in anabasis.baseline.toml"). Stale entries go in the
  invocation's notifications. The JSON report in the run's properties
  carries the `baseline` section.

**Done when** (each a test in `tests/baseline.rs`, on copies of the buggy
twins of cases 02, 04 and 09; the corpus gets no new case and no baseline):

1. Without a baseline, `02/buggy` exits 1 and its report has no `baseline`.
2. After `--update-baseline`, the file holds the nine findings of
   `02/buggy`'s `expected.toml` with no line numbers, and `check` exits 0
   with every finding known, on everystate and on TLC alike.
3. Three lines inserted above both writes: still exit 0, all known.
4. The carrier webhook loses its status filter: exit 1, and only its
   findings are new (`transition-is-guarded`, and `terminal-is-final`
   `CANCELLED -> DELIVERED`).
5. One transition's entry removed: exactly that transition is new.
6. A second identical write in `ship`: exit 1, the extra finding new.
7. `cancel` renamed `abort`: its four entries are stale and its four
   findings new.
8. `ship` takes the fixed twin's lock: exit 0, `ship`'s entries stale (the
   text says "no longer found"); `--update-baseline` drops them and keeps
   the `reason` of the others.
9. `04/buggy`: the dead status is named `AWAITING_PAYMENT dead-end`, and a
   comment added above the enum leaves it known.
10. `09/buggy`: the user promise is named `promise/closed-wallet-is-empty`.
11. SARIF: known results are `unchanged` and suppressed, a new one is `new`
    and not suppressed, and fingerprints survive moving code.
12. `--update-baseline --changed` and a baseline of version 99 or with an
    entry missing its entity exit 2.

Each test is seen failing with its rule broken before it counts (matching
on the line, dropping the transition from the name, failing on stale
entries, ignoring the count). The edits these tests make were run on main's
binary first: they give exactly the findings the tests expect.
#### #42, write filters on a related row and fields read by `findMany`

Status: done (extractor, model, IR v10; [how](model.md#a-related-row)).

A write whose `where` filters on a related row (`queue: { status: ACTIVE }`)
reads that row; today the extractor drops the filter, which only matches more
rows, so the fixed twins of both cases raise a false alarm. Fields of rows a
`findMany` returns, tested after an aggregation in memory (`filter(...).length`,
`some`, `every`, `reduce`), are dropped the same way.

Acceptance:

- `33-job-queue-paused`: the claim counts its run on the queue, then claims
  the job with `updateMany`; the fixed twin adds `queue: { status: ACTIVE }`.
  The promise `paused-queue-runs-nothing` (on `Queue`, no relation in it) is
  violated on the buggy twin at the claim and holds on the fixed twin. The
  claim stays in the promise's slice although its job write names no field
  of the promise: its count decides whether the transaction rolls back.
- `34-job-claim-parent-filter`: the same claim, and a pause that reads every
  job of the queue with `findMany` and counts the running ones in memory. The
  promise `no-job-runs-in-a-paused-queue` is on `Job` and reads its queue
  through the to-one relation (`promise<Job & { queue: Queue }>`,
  `j.queue.status`); violated on the buggy twin at the claim, holds on the
  fixed twin.
- The related row is the one the `where` names by the foreign key
  (`queueId` next to `queue: {...}`); without that equality it is `"?"`, and a
  filter on a row that may not be the tracked one is opaque. Nothing is
  dropped in silence: a relation filter the extractor cannot read (`some`,
  `every`, `none`, a nested relation, a field outside the model) is havoc, or
  "not covered" with file and line.
- The filter on the related row is read at the statement's snapshot, not
  under the written row's lock: Postgres does not lock the row an `EXISTS`
  reads, and does not read it again when it waits for the written row. The
  model reads it as a step of its own before the write (more interleavings,
  never fewer), unless the transaction already holds that row's lock. Both
  cases take the queue's lock first for this reason; without it, the claim
  and the pause are a write skew a model must find.
- An aggregation in memory over a `findMany` is a test on every row it
  returned: on the tracked rows exactly, opaque for the rest.
- Each new rule has a hand-written-IR test in `tests/model.rs`, seen failing
  with the rule mutated (the relation filter dropped; the related row read
  under the written row's lock instead of before it; the aggregation made
  opaque on the tracked row). Both cases give the verdicts of their
  `expected.toml` on everystate and TLC, with the same number of states, and
  their traces conform (M5).

Depends on #28 (stack-neutral IR) and #39 (several rows per entity and
foreign keys).
#### Outbox causality and external calls (#45): acceptance

Status: done, in review (IR v11; how it works in
[`model.md`](model.md#outbox-causality-and-calls-as-events)). Both cases give
their verdicts on everystate and TLC with the same state counts, and every
new rule has its test, seen failing with the rule mutated. What changed from
the list below while doing it: the promise of case 37 is written in #40's
form, `rows<Shipment>((s) => s.orderId === o.id).count() <= 1`, on a model
of the order (a count of its committed shipments), and only `.count()` is
built here; a model with a count keeps the status, which decides when a
message is written or a call made; the outbox names the row by a foreign key
(`OutboxMessage.order`); a counted call's function body is still followed,
and the call is an event after it; the tests that go through the extractor
are in `tests/outbox.rs`; `conform` lists a promise that counts as not
checked against traces. A cross-review found four false passes, now closed
with tests seen failing on the code before the fix: a counted call the
extractor loses (a retry helper, `Promise.all`, a recursion) now loses the
count with a not-covered entry, and the promise may break there; a marker
model with a relation is not trusted (a cascade may remove a marker); two
counts of one child model each count through their own key; more messages
than the bound get a note that names it.

Cases `37-order-outbox-ship` and `38-job-paid-call`. The third case the issue
names, `payment-honest-provider`, is an assumption about a provider's answers
and belongs to #22.

- **Delivery from an outbox.** `anabasis.promises.ts` can say that a consumer
  is fed by an outbox (`delivers(Consumer.prototype.handle, outbox<Row>(m =>
  m.topic === 't'))`, the form #22 settles). A consumer linked that way runs
  only for a row of that model, matching the filter, that a committed
  transaction created; its message is that row's fields, by name; and it may
  run for the same row any number of times, concurrently included (at least
  once). A rolled-back transaction delivers nothing.
- **Free consumers stay free.** A consumer with no `delivers` line is modeled
  as today: any message, any number of times, in any order. On case 37's
  fixed twin, dropping the `delivers` line turns `order-ships-once` from
  holds to violated at the parcel's create (a test in `tests/check.rs`), and
  the scenario shows the same on Postgres: a message the outbox did not write
  ships the order again on both twins.
- **Idempotency markers.** An insert that skips a duplicate key
  (`createMany({ skipDuplicates: true })`, `INSERT ... ON CONFLICT DO
  NOTHING`) and the code's test of its count are in the model: a second
  insert of the same key waits for the first one's transaction, then inserts
  nothing if it committed. A marker keyed by a value the model cannot follow
  dedupes nothing.
- **External calls as events.** A promise can count calls to a method that
  leaves the process (`calls(Client.prototype.method, c => ...)`), filtered
  by the call's argument fields against the row's fields. Each call is a
  step; the method's body is not followed. A call made inside a transaction
  is not undone by its rollback. Case 38's `one-paid-call-per-attempt`
  breaks on the buggy twin at the call and holds on the fixed twin.
- **Verdicts.** Both cases give every verdict of their `expected.toml` at
  exactly its locations, on everystate and TLC with the same state counts;
  both fixed twins have zero false alarms; both scenarios pass on Postgres
  and end with `expectConformance`.
- **Not dropped silently.** A `delivers` naming something that is not an
  entry point, an outbox filter outside the promise subset, or `calls` on a
  function the extractor cannot find is an error at its file:line; a
  consumer whose message is not a plain first parameter stays free, with a
  not-covered entry; a message field that is not a field of the row is any
  value, as an input is; a marker the code also deletes or updates is not
  trusted, with a not-covered entry at each such write.
- Every new rule has a hand-written-IR test in `tests/model.rs`, seen
  failing with the rule mutated: delivery only after commit, the payload
  binding, redelivery, the marker, a free consumer unchanged, and calls
  counted per step and kept on rollback.

#### Promises over related rows (#40)

Status: done, in review (IR v12; how it works in
[`model.md`](model.md#related-rows)). Cases 29, 30 and 31 give their
verdicts on everystate and TLC, their fixed twins pass, their scenarios
reproduce the bugs on Postgres and their traces conform. What changed from
the plan below while doing it: the model does not hold the related rows in
the slots of #39 but a number per term on the promise's row, so no row bound
applies (and none is widened); `conform` lists these promises as not
checked; `every` and `some` are counts in the IR; the code's own counts and
sums enter the IR as `aggregate`, which a promise's model reads.

A promise reaches the rows of another model tied to its row with `rows`,
declared in `anabasis.d.ts` next to `promise`, so `tsc` checks every field:

```ts
promise<Payment>('at-most-one-reversal', (p) =>
  rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === EntryKind.REVERSAL).count() <= 1,
);
promise<Transfer>('payouts-within-amount', (t) =>
  rows<Payout>((o) => o.transferId === t.id).sum((o) => o.amount) <= t.amount,
);
promise<Batch>('completed-batch-has-only-done-jobs', (b) =>
  b.status !== BatchStatus.COMPLETED || rows<Job>((j) => j.batchId === b.id).every((j) => j.status === JobStatus.DONE),
);
promise<Batch>('failed-batch-has-a-failed-job', (b) =>
  b.status !== BatchStatus.FAILED || rows<Job>((j) => j.batchId === b.id).some((j) => j.status === JobStatus.FAILED),
);
```

The accepted subset:

- `rows<Model>(where)` appears only inside a promise's body, never inside
  another `rows`. Its filter is the link, `child.field === row.id` (one
  field of `Model` compared with the promise row's `id`), joined by `&&`
  to an optional test of `Model`'s enum fields against enum members
  (`===`, `!==`, `&&`, `||`, `!`).
- On it: `.count()` and `.sum((c) => c.field)` (an `Int` field; `Decimal`
  follows #38) compared with an integer literal or an `Int` field of the
  promise's row; `.every(test)` and `.some(test)`, where `test` is a test of
  enum fields as in the filter. Each one is a term of the existing grammar,
  joined with the rest by `&&`, `||` and `!`.
- Anything else is an error at its file:line: a filter without the link, or
  with two; terms of one promise over one model tied by two different
  foreign keys; `rows` in a step, in `ever`, or in a promise over two rows;
  a link to a field other than `id`; a test of a non-enum field;
  `sum` of a non-`Int` field; arithmetic on an aggregate; another method;
  a `Model` that is not in the schema.

Acceptance:

- Cases 29 (`ledger-double-post`, `count` and `sum` over a ledger),
  30 (`job-batch-complete`, `every` and `some` over jobs) and 31
  (`transfer-lock-parent`, `sum` under a lock on the parent) give the
  verdicts of their `expected.toml` on everystate and TLC, with the same
  state counts, and their fixed twins pass. Each has twins, hand-written
  `expected-ir.json` and a scenario on Postgres; their traces conform to
  their own twin's models (M5).
- Each form outside the subset above has a line in `tests/promises.rs`
  that expects its error at its file:line.
- The aggregate is evaluated on the committed child rows after every step,
  as the user promises of M4 are; a write, create or havoc of a child row
  is in the promise's slice, and a child whose link the model cannot pin
  (an input, an opaque value) may be tied to the tracked row.
- ~~The child row bound covers the promise~~: no row bound, the model
  counts rows; a count is bounded by the range of values, widened to the
  promise's literals as any value is.
- Each new model rule has a hand-written-IR test in `tests/model.rs`, seen
  failing with the rule mutated: the count over committed rows only, `sum`
  past the value range, `every` on no rows, `some` after a child is
  created, a child created after its parent's write, a child whose link
  may name the tracked row.

#### Unique constraints (#41)

Status: done (IR v14; [how](model.md#unique-keys)). Case 32 gives its
verdicts on everystate and TLC, and its scenario shows the double credit on
Postgres in the buggy twin only.

Corpus case `32-refund-unique`: the provider posts `refund.created` (a
`Refund` row, `providerRefundId @unique`) and `refund.succeeded` (a
`Credit` row, money back to the customer), each at least once and possibly
at the same time. Both twins check for a credit before inserting one. The
buggy twin has no unique key on `Credit`, so two deliveries at once both
pass the check and credit the refund twice; the fixed twin adds
`@@unique([refundId])` and inserts with `createMany({ skipDuplicates: true
})`. The promise `credits-within-refund` on `Refund`:
`rows<Credit>((c) => c.refundId === r.id).sum((c) => c.amount) <= r.amount`.

Done when:

- The schema parser reads every unique key of a model: `@id`, `@unique`,
  `@@id([...])` and `@@unique([...])`, composite ones included (with
  `fields:`, `name:` or `map:` too). `@@index` is not a key. A key of one
  field written `@@unique([f])` names a row as `@unique` does.
- ~~The IR lists each entity's unique keys, and a `create` names the value
  it gives each field of a key~~: `keys` is on the entities whose rows a
  promise counts or totals (the only place the model reads them, as
  `fields` lists only what promises name), without keys made only of
  generated ids; a `create` carries `on_conflict` (`"skip"` for
  `createMany({ skipDuplicates: true })`, left out for `"throw"`). A
  `createMany` whose `data` is written out row by row becomes one create
  per row; any other `data` stays `havoc` with an `uncovered` entry.
- The model follows Postgres where it can tell: a related row's key that
  is its foreign key alone is counted on the promise row, and a create
  whose key is taken fails (the run stops and its transaction rolls back)
  or, with `"skip"`, inserts nothing and goes on. Two creates with no key
  make two rows. ~~A composite key conflicts only when every field is
  equal~~ and ~~a create waits for another run's uncommitted row~~: any
  other key may let a row in whenever it runs, and a create sees only the
  committed rows and its own; both only add behaviours (a possible false
  alarm with keyed creates in concurrent transactions, never a false pass).
- Until #37's rule changes, a `try`/`catch` around a create stays `havoc`:
  #37 turns into a path only a catch that no database error can reach.
- Each rule has a hand-written-IR test in `tests/unique.rs`, seen failing
  with the rule mutated: no key, two rows; a key on the foreign key is
  taken; a skip goes on and a failure stops; a key the model does not
  count lets a second row in; a skip on such a key may insert nothing. The
  fixed twin of case 32, edited (no key, no skip, a wider key, rows the
  extractor cannot see into), gives the verdict the edit calls for.
- `32-refund-unique` gives its verdicts on everystate and TLC with the same
  state counts (buggy: `credits-within-refund` violated at the credit
  insert; fixed: holds), its scenario shows the double credit on Postgres
  in the buggy twin only, and a replayed `refund.created` fails on the
  unique key in both twins.
- ~~Conformance: a create that a trace shows failing on a unique key is the
  model's failing create~~: `conform` lists promises over related rows as
  not checked (#40), and on any other model a failing create is a run that
  stops there, today's rule. Both traces of case 32 conform.

### Check fits in CI: a budget per model and a performance job (#92)

Status: done in the PR that closes #92.

`anabasis check` has to fit a CI job, one to two minutes on a project of
production size, and never hang it.

- Each model has a budget of time and distinct states, `[check.budget]` in
  `anabasis.toml` (60 s and 5,000,000 states per model, 100 s for the whole
  check). A model over it is stopped and reported as too large, not
  covered (`too-large` on each of its promises), with its slice size and
  where its states grew; never as a pass. `check` exits with
  `[check.budget] exit` (3 by default, never 0) when that is the worst
  outcome. `tests/budget.rs` checks it on everystate and TLC for both
  limits, seen failing with the stop read as the end of the exploration and
  with the report ignoring it.
- The `performance` job in CI runs `check` on a generated project (32
  entities, 224 processes) with a limit of 120 s and the planted verdicts;
  its time is in [`model.md`](model.md#performance), before #91 and after.

### v1.x, check fits in CI

`anabasis check` should take one to two minutes on a production-sized
project, in a CI job.

**One run per model, models side by side (#91): done** ([how](model.md#running-the-checker)).
- One checker run finds every event: an action constraint prints each event
  the first time a step does it, with its trace, instead of a loop of runs
  that each stopped at the first new event. A user promise is probed first:
  one that holds ends after a run with no trace kept.
  Corpus: 441 checker runs to 145. The `performance` job: 97.0 s to
  29.2 to 35.5 s on the GitHub runner (median 54.8 s to 14.7 s over 5 interleaved
  runs on a 4-CPU sandbox, [details](model.md#performance)).
- Models are checked side by side, as many as there are cores and 2 GB of
  available memory each (`ANABASIS_JOBS` overrides it). TLC runs with a
  1.5 GB heap.
- Every verdict, place, transition and counterexample of the corpus is the
  same as before, on everystate and on TLC. State counts went down on 8
  projects: a run named by a model value outside the fingerprint could make
  symmetry count one state twice.
- `one_run_reports_what_the_rerun_loop_finds` runs the old loop and the
  single run on every corpus model and compares events and counterexamples;
  it fails when `Report` does not record what it printed.

### `check --entity` builds one entity, and havoc-only processes collapse (#101)

Status: done in the PR that closes #101.

On a real monorepo `check --entity X` ran out of memory (killed near 9.6 GB)
before any promise: it built every entity's slice and model first, and 427
processes the extractor could not follow at all were copied into every
model, each as its own runs (930 MB of TLA+ for one model).

- `check --entity X` builds only the slices and models of the entities it
  names; the others are listed as not selected without being compiled.
- The havoc-only processes of a model that have the same shape run as one,
  which raises each event at every place it stands for; the soundness
  argument is in [`model.md`](model.md#havoc-only-processes). A lease's
  model and `conform` collapse nothing. `tests/model.rs` shows the model
  does not grow with their number (seen failing without the collapse) and
  each is still reported at its place on everystate and TLC.
- Measured on the #92 synthetic project with havoc-only routes added: see
  [`model.md`](model.md#performance).

### `check --entity` fits in memory on a large IR (#106)

Status: done in the PR that closes #106.

After #101, `check --entity X` on a real project (826 processes, about 77,000
havoc statements) still passed 6 GB in about 7 s and wrote no model. The
memory was not the whole IR's model but the steps of each process: a havoc
under a test the extractor cannot read, then a throw under another, repeated,
gave every way past every test a step of its own, about 2^M steps for M such
tests (258,917 for one handler of 20 statements), in every compile of the
slice, the final one included.

- An opaque test that narrows nothing leaves no mark on a step, so the ways
  past it are one: the paths from each point of the code are computed once
  ([`model.md`](model.md#paths)). Same transitions, so the same states,
  verdicts and traces: every corpus report is identical before and after,
  on everystate and TLC.
- A havoc-only process may also end its run with a throw outside a
  transaction ([soundness](model.md#havoc-only-processes)), and havoc-only
  processes are merged as the model is built, so neither the slice's choice
  of processes nor the final model holds one process per such route.
- A decimal check walked the whole IR as one JSON value in every promise
  model: now one process at a time.
- The `performance` job also runs `check --entity Payment` on the synthetic
  project with 430 routes of 8 calls the extractor cannot follow, and fails
  over a fixed 512 MB peak ([numbers](model.md#performance)); it fails on
  main. `tests/model.rs` covers the steps and the throws (seen failing with
  each rule mutated).
- What still grows with the number of such processes is the IR itself and
  its copy in each slice; a collapsed process stands for each place in the
  module, so a checker step costs more with more places (#110).

### `extract` on catch-heavy code (#111)

Status: done in the PR that closes #111.

After #108, `extract` on a real backend (hundreds of service methods, `try`
blocks around database work, nested, with early returns) was killed past
9 GB at 290 s; before it, 4.1 s. Each place a catch may be taken went on to
what follows the `try`, and an early return (or a `try` around it) copied
that code into each place: the product of the throw points of every such
`try` in a row or nested.

- Such a `try` is written with the catch once, the runs with no exception in
  one branch and the body cut short in the other
  ([ir.md](ir.md#typescript-patterns)); a plain `try` keeps the #99
  form, so every corpus IR and verdict is unchanged on everystate and TLC.
  Unit tests compare the runs of both forms over every body of up to three
  statements, with and without a `try` inside (seen failing with each rule
  mutated).
- `.github/scripts/catch-project.py` generates the shape (320 methods,
  `try` nested 3 deep, 2 in a row, early returns, a transaction wrapper with
  after-commit hooks in a loop); the `performance` job runs `extract` on it
  under 20 s and 1.5 GB and checks one process per method and nothing
  collapsed but the #109 hooks. 9728cb3 fails it ([numbers](model.md#performance)).
- What remains: about twice what follows per such `try` in a row, about
  three times per level of nesting. `check` on that shape is `too-large`
  from four methods with a `try` on one entity, on 9728cb3 as after this
  fix: the precise catch paths of #108 multiply the model's states (#113).


### `extract` on try blocks nested across calls (#115)

Status: done in the PR that closes #115.

After #111, `extract` still did not finish on a large real backend: a
37-file subset aborted at a 3 GB limit in about a second (0.05 s before
#108). The shape: a queue consumer base class whose `consume` holds an
outer and an inner `try`, a transaction callback that returns early, an
abstract `process` a subclass overrides with a call into a long service
of `try` blocks that calls another, and catches that defer, retry and
dead-letter through more `try` blocks with `return` in their catches.
#111's form still copied what follows a `try` with a `return` into the runs
that take its catch and the ones that do not: twice per such `try` in a
row, multiplied through every callee inlined in a `try`.

Done when:
- A public generated fixture with that shape
  (`.github/scripts/consumer-project.py`) reproduces the blowup on 2007970
  and extracts in bounded time and memory after the fix, in the
  `performance` job next to #111's gate (which keeps passing).
- The extraction cost of catch paths grows at most linearly with the
  throw points of each `try`, those of inlined callees included
  (`extract::ops` tests: `try` blocks in a row, around a callee, nested;
  seen failing with copying restored).
- Corpus verdicts are unchanged and #98/#99 keep theirs (no corpus IR
  changed but the version).
- Timing numbers pass the benchmark checklist
  ([model.md](model.md#performance)).

Left open: the plain catch form (case 99) takes no catch before a test the
`try` starts with (#117, on main before this too); `check` on larger such
projects stays `too-large` (#113).

### Write summaries for work started after a commit (#125)

Status: done in the PR that closes #125.

On real code, with everything else fixed by hand, what still failed the
fixed side of a pair was work a hook queued after the commit starts with
`void svc.x()` (an outbox, a notification, a retry that starts the
delivery again from its own hook): any statement under a `void` was a
havoc of every entity, so every promise broke at the hook. Following the
work line by line pulls whole subsystems into the slice.

Done when:
- A corpus case with an after-commit hook that writes models no promise
  reads, with a retry that recurses through the hook, passes its fixed twin
  (`125-order-after-commit-notify`; violated at the hook before), and its
  buggy twin breaks at its planted bug.
- A summary of the promised field still breaks the promise, at the `void`
  (`tests/model.rs`, seen failing with every summary left out), and one of
  another tracked field leaves it alone (seen failing with every summary
  kept as a havoc).
- The extractor's summaries are those of `tests/summaries.rs`: a field, an
  untracked write, a create, another entity, recursion and two methods
  that start each other; a callback that reaches the database, a `void` in
  a transaction and a closure stay a havoc of every entity, and so do a
  receiver chosen at run time, a function whose `.bind` fixes a service
  that writes, a class with a static method that writes, and a local
  table of handlers picked by an argument (review round 1); after review
  round 2 the classes are closed whole: only plain data as arguments, and
  a summary whose method calls code it lost track of through its own
  values is anything. A summary of a lease's own row, or of an outbox, that
  names no field is still read. Each seen failing with its rule mutated.
- The soundness argument is in [model.md](model.md#write-summaries);
  verdicts and traces equal on everystate and TLC.

Left open: hooks that call code the extractor loses track of through
their own values (an HTTP answer parsed with `res.json()`, a library
logger) keep the old havoc of every entity (#131); when the summarized
work runs relative to later steps is still not followed (a havoc at the `void`, listed as not covered when it names a
tracked field); `.then()`/`.catch()` chains and unawaited calls without
`void` keep the havoc of every entity.

### Declared scope: check only some entry points, labelled in the report (#102)

Status: done in the PR that closes #102.

A hand-written spec checks a promise against the few entry points that
matter, under stated assumptions; anabasis checked every one, so an admin
endpoint that legitimately writes a status failed the promise forever.

- `[scope]` in `anabasis.toml`: entry points by class, method, route or
  trigger kind, `include` and `exclude`, applied before slicing
  ([how](model.md#declared-scope)). The IR does not change.
- Every verdict states the scope (in scope, out of scope), in the text,
  JSON (check report v7) and SARIF reports, and every entry point out of
  scope that the model would keep is listed with whether it writes the
  rows; none is dropped in silence.
- No scope, or an empty one, changes nothing: `tests/scope.rs` compares
  the slices of every corpus project and the CLI's report.
- `52-payment-admin-scope`: a back-office override sets any status. Without
  the scope both twins break `terminal-is-final` there; with the back office
  excluded the fixed twin passes, the buggy twin still fails on the
  webhook's late failure, and the report names
  `AdminPaymentsController.overrideStatus` as an excluded writer. Verdicts
  agree on everystate and TLC.
- Scopes that would make an in-scope entry point unable to run are errors
  (nothing in scope, an outbox consumer whose producer is left out); an
  entity an excluded entry point writes loses its `set_later` fields in the
  scoped check (sound, less precise: #107).

### Tables keyed by a mirror enum, and inputs narrowed per branch (#123)

Status: done in the PR that closes #123.

On a large real backend, a correctly guarded write went unrecognized: the
code mirrors the database enum in its own `enum`, keys a transition table
by it (`[ReservationState.CONFIRMED]: [...]`), types it
`Partial<Record<...>>`, reads it with `?? []`, and calls the guarded write
with the input from a `switch` arm. The table was "cannot read" and the
write's status was any status, so the fixed code failed.

Done when:
- `123-reservation-mirror-table` (that shape, in a hotel domain) gives the
  same verdicts as with a plain literal `Record` table: the buggy twin's own
  cancel guard breaks `terminal-is-final` (NO_SHOW -> CANCELLED) and
  `follows-transition-table`, and every promise holds on the fixed twin.
  Everystate and TLC agree; the scenario reproduces it on Postgres and the
  traces conform (M5).
- An input is a string only in the branch of a `case` or `===` on that
  string (the `else` of a `!==`), for the path as written, in that function
  and loop depth, until the first thing that may run code (a call, `new`,
  `await`, an assignment, the end of a statement). In a `default`, after
  the `switch`, under a loose `==`, through a copy with a default, an
  optional chain on a row found by it, after a callback, a method of the
  input, a spread, `new` or an unmodeled loop, on a property a getter
  defines, or once the code writes the property (through `this` too), it
  stays unknown (`tests/fixtures/narrowing`, each marker seen failing with
  its guard taken out). The second review round found false passes past
  the first statement, so the narrowing was cut back to it: past it is #126.

Left open: narrowing past the first statement of a branch (#126); an early
exit (`if (x !== A) throw ...;`) narrows nothing after it, and neither does
a `case` on a field of a read.

### A declared scope slices only what is in scope; building a model is inside its budget (#116)

Status: done in the PR that closes #116, except that reading the project still grows with it (below).

With a one-entry-point scope on a real project of 573 processes, `check
--entity X` reached 4.85 GB in 270 s without a report: it still built the
model of every process to fill the excluded list, and that build was
outside the budget.

- The excluded list is read off each process's own statements
  ([how](model.md#declared-scope)), never from a model of the processes out
  of scope; it may list more, never fewer. `tests/scope.rs` compares it with
  the processes the unscoped slice keeps on every corpus project, and four
  tests fail when one of its rules is dropped.
- Applying the scope copies only the processes in it.
- Building a model is inside its budget: past the deadline, or with an
  entry point that starts in more cases than a run has states, the model is
  too large ([how](model.md#the-budget)); `tests/budget.rs` shows both
  (2^40 cases, which never finished building before).
- Measured on the #92 synthetic project with one entry point in scope and
  0 to 860 routes the extractor cannot follow out of it (Boat, 8 CPUs, 5
  interleaved runs): the models, their states and their time are the same
  at every size. The whole command still grows, 0.08 to 0.47 s and 48 to
  160 MB (main: 0.08 to 2.22 s, 48 to 602 MB): that is reading the project,
  which builds the IR of every process, scope or not. `check`'s peak stays
  under `extract`'s own from 215 routes up. So the criterion holds for
  checking, not for the command end to end; a scope-aware extractor would
  be the next step.
- Every corpus report is the same as main's, on everystate and on TLC.

### The loader on a real monorepo: doc comments and `paths` aliases (#96, #97)

Status: done in the PR that closes #96 and #97.

On a real NestJS + Prisma monorepo anabasis stopped before extracting:

- The schema reader refused `/** ... */` comments, which Prisma accepts.
  They now read as blanks that keep every line and column, so a schema with
  them gives the same IR as without them (`tests/monorepo.rs`, on corpus
  case 97's schema, with comments on models, fields and enum values).
- No `paths` alias resolved, in any project: imports were resolved from a
  directory, which skips the search for the `tsconfig.json` that owns the
  importing file. They are now resolved from the file, so a package config
  that a solution-style root references, and that extends a base config
  holding `paths`, applies its aliases. Corpus case 97 is laid out as an Nx
  workspace (`apps/`, `libs/`, solution-style root, `tsconfig.base.json`);
  every alias resolves, and with one alias taken out of the base config
  the library's writes are listed as not covered again, each at its line.
- Every `tsconfig.json` is loaded once before resolution, each after the
  configs it references: oxc_resolver otherwise caches a package config
  loaded as the root's reference without its own `references`, and which
  config owns a file depended on which import was resolved first.
- A tsconfig that does not load (a preset not installed or not exported)
  costs its aliases, never the relative imports of its files.
- A file no tsconfig claims gets no aliases, as in `tsc`: its imports of an
  alias do not resolve and what they reach is not covered.

### Writes and calls that reach only what they touch (#120, #124)

Status: done in the PR that closes #120 and #124.

On large real code a correctly guarded write was not recognized as guarded,
for two reasons that had nothing to do with it:

- A single write that names no property anywhere in the project (a computed
  key, a destructuring swap, `Object.assign(this, ...)`), or `this` handed to
  any call, made every property of every read untrusted and every method of
  the client's subclass a callee chosen at run time. Now such a write puts in
  doubt only the object it can reach: `this` in a class is an instance of
  that class where nothing can make it anything else (a constructor, a
  field initializer or a static block of a class that extends nothing), so
  only fields of the classes in its line are in doubt; a
  local bound once to an object made right there (`{}`, `[]`, `[...items]`,
  `new Map()`, `Array.from`) is no read and no input. A parameter, a member,
  an import, a `Proxy`, `new Object(x)`, `this` outside a class or a writer
  taken as a value still puts every property in doubt, and so does `this`
  written or handed out in any other method, in a decorator, or under a
  parent class (review round 2 found methods moving between objects in too
  many ways to follow: the class collapsed to what #120 found, precision
  back in #130);
  `Reflect.set` also writes into its receiver
  ([ir.md](ir.md), the table of what is not trusted).
- Handing a field of the input to code the extractor cannot follow
  (`logger.log({ id: event.id })`) made the whole input changeable, so every
  row name derived from it became `"?"` and a compare-and-set anchored
  nothing. Now only what lies below the value handed out is changed:
  `event.id` keeps its name, `event.id.x` does not; handing out `event`
  still changes every field. A handed-out field of an input still names a
  row (the key must be a scalar) but is no longer a number. A field of a read that is an object (a
  `Decimal`, a `Date`) is unknown once handed out, and a method the
  extractor does not follow called on a read or an input hands it out as
  `this`.
- `120-booking-unrelated-writes`: the fixed twin locks its row before the
  read, in a transaction a method of the `PrismaClient` subclass opens,
  with the four writes above in unrelated files. Before, every promise but
  no-dead-state was a false alarm there and every statement of both
  transactions was not covered; now it passes, and the buggy twin (no lock
  before the deposit webhook's read) still fails.
- `124-payment-logged-cas`: the webhook logs two fields of the event before
  a compare-and-set. Before, terminal-is-final and follows-transition-table
  were false alarms on the fixed twin; now it passes, and the buggy twin
  (a write by id alone) still fails.
- `tests/aliases.rs` puts back writes and calls that can reach the read (a
  parameter target, a swap of a parameter, a reassigned or proxied object,
  `Object.assign` on the client's subclass or on a subclass of it, the whole
  input logged): each distrusts it again, and each test fails with its rule
  broken. Case 99's `onFailure` now names its row (`message.orderId`): the
  order id handed to the carrier is a string.

### A declarative data-access table (#135)

Status: done in the PR that closes #135. What each Prisma call reads,
writes, locks or opens is one data file,
`crates/anabasis/src/adapter/prisma/table.toml`, read at start by a generic
adapter (`adapter/table/`) that names no library; the format is in
[the data-access table](data-access-table.md).

- The Prisma `DataAccess` implementation reads only the table: no Prisma
  method, argument, operator or result key is left in the adapter or the
  interpreter (the schema reader and the trace reader of `conform` are not
  calls and stay Prisma's).
- Every corpus IR, verdict and trace is unchanged on everystate and TLC:
  the IR of every project with a schema and the JSON report of every corpus
  project, built at the base and at the head, are byte for byte the same.
- `a_library_is_its_table_and_needs_no_code` runs one backend written
  against a made-up library from its table alone and gets the IR of the
  same backend in Prisma, op for op.
- Limit: the format describes a library shaped like Prisma (one options
  object per model call, `method(callback, options?)` transactions). Query
  builders and positional arguments (TypeORM, Drizzle, Kysely) need format
  2 (v2.1).

### Havoc subsumption in the model builder (#137)

Status: done in the PR that closes #137.

On large real code a model did not finish because each havoc step of a run
branched over every value of the status (68 to 91% of the steps, 400 to
1,050 next states per state); the checker was not the bottleneck.

- In a model of one row with no lease, counts or related row, where no
  havoc is in a transaction or a loop and nothing after a havoc in its step
  hears a provider or ends a transaction, the havocs of the row run as one
  step of the model, enabled whenever the row lock is free and no atomic
  step runs, that writes any status and tracked values and raises the havoc
  events at every havoc of the row; runs go past their havocs, and a
  process left with only reads leaves the model. Any other model keeps a
  step per havoc. The
  condition and the soundness argument are in
  [`model.md`](model.md#havoc-subsumption).
- `tests/model.rs`: a process that reads, goes through M havocs and writes
  has the same number of states for M = 2 and 6 (207 and 1,071 with a step
  per havoc: seen failing), and each havoc is still reported where it is,
  with a trace that ends there, on everystate and TLC; the same process in
  a transaction, and a havoc in a loop (seen failing when subsumed: a stale
  write lost), keep a step per havoc. Every corpus report is identical
  before and after.
- Time on the CI performance project: see
  [`model.md`](model.md#performance).

### The model checker in the repository (#134)

Status: done in the PR that closes #134.

anabasis depended on everystate as a binary installed through npm: a young
project that could stop being maintained, a Node dependency and a JSON
round trip per run. Its Rust source, from tag v0.4.6, is now the crate
`crates/everystate` (MIT, copyright Matt Carey; `NOTICE`, README), and
`check` and `conform` call it as a library.

- What `check` hands the checker: the generated module, its budget module and
  configuration, read from the model's directory through a host of its own,
  and a deadline. What it gets back: the status (complete, the budget
  invariant, the event invariant, cancelled at the deadline), the distinct
  states, and what the model printed (the events and their traces), which
  `check` reads as it read the binary's output.
- Every corpus report (verdict, places, transitions, counterexamples,
  states; 86 twins, on everystate and on TLC) is identical to the one the
  everystate 0.4.4 binary gave, and everystate agrees with TLC on all of
  them, with no everystate on PATH.
- `check` and `conform` need neither everystate nor Node; the npm package
  and the release ship no everystate, and the release publishes the crate
  with anabasis (`anabasis-everystate`).
- The time of the `performance` job, before and after:
  [model.md](model.md#performance).
- Limit: everystate leaks what it parses on purpose (its binary exited after
  one check), so `anabasis watch`, which checks again in the same process,
  grows by about 0.45 MB per model run (#141). A one-shot `check` is not
  affected.

### Prefix UNION before a set operator (#140)

Status: done in the PR that closes #140.

Hand-written specs write `UNION {...} \ S` inside recursive operators; the
checker rejected it ("Precedence conflict"), where SANY and TLC read it as
`(UNION {...}) \ S`. Prefix `UNION`, `SUBSET` and `DOMAIN` now take SANY's
precedence (a local change to `crates/everystate`, in its `UPSTREAM.md`).

- A spec for each (`UNION {...} \ S`, `SUBSET A \cap SUBSET B`,
  `DOMAIN f ... S` with `...` defined as `\cup`), with and without the
  parentheses, gives the same verdict and distinct states on everystate and
  on TLC; each fails to parse with the old precedence. `DOMAIN f \ S` and
  `DOMAIN f \cup S` were accepted before and still are.
- Every corpus report and IR is identical to the one before.

### Entry points without a framework adapter (#136)

Status: done in the PR that closes #136.

The framework adapter decided what an entry point is, so a backend
without NestJS had none and nothing was checked.

- `[entry_points] mode = "generic"` in `anabasis.toml`: every exported
  function, and every public method of an exported concrete class, whose
  reachable code touches the database is an entry point, with the IR
  trigger `exported` (IR v17). It may run at any time, any number of times
  at once. That over-approximates and never hides a bug; the declared
  scope (#102) narrows it ([how](ir.md#generic-entry-points)).
- NestJS stays a precision layer: in generic mode a method it recognizes
  keeps its route, topic or schedule, and its dependency injection still
  resolves what an instance holds (`tests/generic.rs` checks case 02 in
  both modes). The default mode is still `framework`, so no NestJS verdict
  changes.
- The check report (v8) lists every entry point with `found_by`
  (`framework` or `generic`); the text report counts them, and in generic
  mode lists each one.
- `136-order-express-expiry`: a plain Express app (routes, a worker on
  `setInterval`, services and a repository wired by hand). The worker
  cancels the orders it listed by id alone; with the services in scope the
  buggy twin breaks `terminal-is-final`, `transition-is-guarded` and
  `no-stale-transition` there, and the fixed twin (a compare-and-set on
  PENDING) passes. Without the scope the repository's `setStatus`, an entry
  point of its own in generic mode, breaks the fixed twin too.
- Left open: code that reaches the database only from something not
  exported (a route handler written inline, an instance of a non-exported
  class handed out by a factory, a timer at the top of a file, an exported
  class expression) is no entry point. Its writes are listed in `not
  covered` when no entry point reaches them; when one does, what that code
  adds by calling them differently is not in the model. Reading Express
  routes and timers as triggers is the v2.0 framework adapter's job.

## v2, adapters beyond NestJS, Prisma and Postgres

In the order of the goal above. Each adapter needs corpus cases (planted
bugs, fixed twins, scenarios on the real stack) before it counts as
supported.

- **v2.0, frameworks:** Express, Fastify, Hono. Done when the existing
  corpus bugs, ported to each framework, give the same verdicts.
- **v2.1, SQL data access:** TypeORM, Drizzle, Kysely, and raw SQL through
  `pg`. Done when the same holds for each library on Postgres.
- **v2.2, other SQL databases:** MySQL first (a different default isolation
  and different locks). Done when the corpus scenarios run on MySQL and the
  model agrees with them, conformance (M5) included.
- **v2.x, document and key-value stores (research):** MongoDB
  (single-document atomicity, conditional updates, transactions), DynamoDB
  (conditional writes). Starts with a written note on how each one's
  semantics map to the model, before any code: [the
  note](research/document-stores.md) (build both, DynamoDB first).

## Later

Each needs a corpus case and its own plan before work starts.

- Refinement against a spec of intent: a person writes a small spec; the
  checker proves every behaviour of the extracted model is allowed by it.
- Liveness promises that credit repairs ("a PENDING payment is eventually
  settled or failed" by a reconciler): need certain repairs first, exact
  reads and writes in one-row models and declared retries (#86)
  ([why](model.md#promises-about-what-happens-later)).

## Open questions for the maintainer

- Release target for v1.0 and how much time per week goes into the project.
- Is first contact with real code (v0.6) before or after distribution
  (v1.0)? This draft puts it first, because a release with many false alarms
  costs more trust than a late release.
- ~~Should everystate be bundled, or stay a separate install with a pinned
  version?~~ Bundled, as source: #134.
