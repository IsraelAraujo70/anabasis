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
  corpus verdict. Cheap now, expensive after other adapters exist.
- Contributor path: `CONTRIBUTING.md` ("a new pattern enters with a corpus
  case"), issue templates for "unsupported pattern" and "false alarm",
  labels, and a few `good first issue` items.

Done when: a person outside the project installs it, adds the Action and
gets a verdict on their repository without help, and the release is tagged
`v1.0.0`.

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
  `optionalDependencies` entry per platform (`anabasis-linux-x64`, ...,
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
- `Decimal` and fixed-point fields in promises (#38).
- Bounded models with several rows per entity and foreign keys, with
  symmetry (#39, with #23).
- Promises over related rows: count, sum, for all, exists (#40).
- Unique constraints (#41); write filters on a related row and fields read
  by `findMany` (#42).
- Promises about a step and about history (#43); constant lookup tables
  beyond transition tables (#44).
- Outbox causality and external calls as events (#45, with #22); time and
  leases (#46).
- A baseline of known findings, so CI fails only on new ones (#47).
- Promises about what a run restores at its end, and about what happens
  eventually (#26).

#### Quiescence and liveness promises (#26)

Status: phase A (criteria, corpus case, model tests sketched); waits on
#28 (neutral IR), #39 (several rows) and the `exists` form of #40.

A promise like "a FAILED payment has a refund" is broken for a moment by
every correct run (between its two writes, inside a transaction or not), so
`promise` cannot state it. Two new forms in `anabasis.promises.ts`:

- `quiescent<Row>(name, row => expr)`: holds in every state where no run is
  in progress. A safety property: an invariant `Quiescent => P`, checked by
  the same event loop as every other promise, on everystate and TLC.
- `eventually<Row>(name, row => when, row => then)`: every row for which
  `when` holds later satisfies `then` (`[](when => <>then)` per row), under
  weak fairness on every run already in progress. A TLA+ `PROPERTY`; both
  checkers support it (decision in `plan.md`).

Both need one rule the model lacks today: **a run may die between any two
statements** (a crash, a lost connection, a statement failing for a reason
the code does not show). Its transaction rolls back, its locks go, its
instance is idle again, and what it committed before stays. Today the
model leaves this out because a stopped run is already a behaviour; with
these forms it is not (a run stopped forever is never quiescent, and an
unfair one never makes progress), so dying becomes a step.

Corpus case `41-payment-failed-refunded`: when the provider declines,
`decline` writes FAILED and creates a `Refund`. Buggy: two autocommit
statements; fixed: one transaction. The scenario kills the run right after
the FAILED write on Postgres, then redelivers the event: the buggy twin
stays FAILED with no refund for good, the fixed twin rolled back and then
refunds.

Done when:

- `quiescent` and `eventually` are accepted in `anabasis.promises.ts` with
  the expression subset of `promise` plus `exists` (#40); anything else is an
  error at its file:line. `anabasis init` writes their declarations.
- Case 41 gives `failed-payment-is-refunded` (quiescent) and
  `failed-payment-gets-refunded` (eventually) violated on the buggy twin at
  the refund's `create`, with a trace that ends in the run dying, and both
  hold on the fixed twin; the same verdicts and number of states on
  everystate and TLC; the built-in promises keep their verdicts.
- Every other corpus case keeps its verdicts and state counts: the death
  step exists only in models of these two forms.
- Hand-written-IR tests in `tests/model.rs`, each seen failing with its rule
  mutated: without the death step the buggy model passes `quiescent`; a run
  in a transaction that dies leaves nothing behind (the fixed model passes);
  `Quiescent` counts a run waiting on a lock as in progress; with the death
  step taken out, the buggy shape (two autocommit writes) passes
  `eventually` only because of fairness, and fails without it (the run
  stalls between them); fairness does not force a new run to start (a
  `when` that only a run nobody started would fix stays violated).
- The report of an `eventually` violation shows the lasso: the steps up to
  the state that repeats forever, and which runs are idle there.
- `docs/model.md` says what each form means, the death step, the fairness
  assumed, and the limits: a `for_each` may run forever in the model, so
  `eventually` over a loop can be a false alarm; symmetry (#23) is turned
  off for `eventually` models, since TLC warns it can hide liveness
  violations.
- `anabasis conform` accepts a run that died: a transaction rolled back by
  an error the code does not throw and no query failed (the scenario's
  forced crash) is the death step, and every scenario trace of case 41
  conforms to its own twin.

Done when: every issue of the milestone is closed, the corpus stays at zero
false alarms, and everystate and TLC agree on every model.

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
- Fairness for runs that have not started ("the reconciliation cron fires
  again", "the provider redelivers"), so `eventually` can speak of recovery
  by a later run; with #45's declared assumptions.

## Open questions for the maintainer

- Release target for v1.0 and how much time per week goes into the project.
- Is first contact with real code (v0.6) before or after distribution
  (v1.0)? This draft puts it first, because a release with many false alarms
  costs more trust than a late release.
- Should everystate be bundled, or stay a separate install with a pinned
  version?
