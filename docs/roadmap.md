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

Done when: every issue of the milestone is closed, the corpus stays at zero
false alarms, and everystate and TLC agree on every model.

#### Precision pack (#36)

Status: done for compare-and-set, rows found only after a write,
app-generated ids, mappers and enum discriminators (IR v6). Locks on a
parent row wait for case `31-transfer-lock-parent` (#40).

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
- Liveness promises ("a PENDING payment is eventually settled or failed").

## Open questions for the maintainer

- Release target for v1.0 and how much time per week goes into the project.
- Is first contact with real code (v0.6) before or after distribution
  (v1.0)? This draft puts it first, because a release with many false alarms
  costs more trust than a late release.
- Should everystate be bundled, or stay a separate install with a pinned
  version?
