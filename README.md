<img src="assets/icon.svg" width="64" height="64" alt="">

# anabasis

Formal verification is rare in product backends for two reasons: writing the
model (TLA+) is expensive, and the model goes stale as soon as the code
changes. anabasis derives the model from the code instead.

It reads a NestJS + Prisma backend, takes **promises** (what must always be
true, such as "a terminal status is never overwritten"), extracts only the part
of the code that can affect each promise, generates a TLA+ model and runs a
model checker on it. The answer is either "the promise holds" or "it breaks
like this", with the sequence of steps pointing at TypeScript files and lines.
TLA+ is an intermediate format; nobody has to read it.

## The contract

> **The generated model contains every behaviour the code can have.** It may
> contain more, never fewer.

- The model passes: the code keeps that promise, within the declared bounds.
- The model fails: a real bug, or an effect of the simplification. The report
  shows the trace for a person to check.
- Nothing the extractor does not understand is dropped silently. It becomes
  "anything can happen here" in the model, or it is listed as **not covered**,
  with file and line.

Every design decision that conflicts with this contract loses.

## Quickstart

From nothing to a first verdict in about ten minutes, most of it compiling.
You need Rust 1.98 or later ([rustup](https://rustup.rs)), Node 24 and git.
The steps run on [`examples/quickstart`](examples/quickstart), a small
invoicing backend with one bug planted in it; to run them on your own
project, use its path instead (the directory with `prisma/schema.prisma`).
CI follows this section, command by command, and fails when its output
stops matching what is shown here.

<!-- quickstart:begin -->

**1. Install** anabasis and the model checker it runs. Until the first
release is tagged and the [Install](#install) commands work, anabasis
builds from source:

<!-- quickstart: skip CI runs on its own checkout of the repository -->
```sh
git clone https://github.com/IsraelAraujo70/anabasis
cd anabasis
```

<!-- quickstart: run -->
```sh
cargo install --path crates/anabasis --locked
npm install -g everystate@0.4.4
```

If `npm install -g` fails with `EACCES` (Node from a system package), install
Node with a version manager such as nvm, or point npm at a directory you own
(`npm config set prefix ~/.local`, with `~/.local/bin` on your `PATH`).
`ANABASIS_EVERYSTATE` can also name the everystate binary directly.

**2. Initialize the project.** `init` writes `anabasis.d.ts` and a starter
`anabasis.promises.ts` (add both to your `tsconfig` `include`; the sample
already has them), and `anabasis.trace.ts`, which you can ignore until you
want [trace conformance](#usage). It never touches your code.

<!-- quickstart: run -->
```sh
anabasis init examples/quickstart
```

**3. Say which statuses are final.** The schema cannot tell anabasis that
a paid or voided invoice must stay that way; `anabasis.toml` does. On your
project, name each model with a `status` enum and its terminal statuses.

<!-- quickstart: run -->
```sh
cat > examples/quickstart/anabasis.toml <<'EOF'
[entities.Invoice]
terminal = ["PAID", "VOID"]
EOF
```

**4. Check.** anabasis extracts every entry point that touches the invoice
status, builds a model of them running concurrently, and checks the five
[built-in promises](corpus/README.md#the-promises) on it. It exits 1,
because one is broken:

<!-- quickstart: run exit=1 -->
```sh
anabasis check examples/quickstart
```

<!-- quickstart: output -->
```text
Invoice (4 processes, 2 concurrent runs each; 5 states, 6 everystate runs, 0.2 s)
  states: 1 row(s), 2 runs each, symmetry on; local states per run, largest first: InvoicesController.issue (16), InvoicesController.pay (16), InvoicesController.void (16)
  terminal-is-final         violated
    src/invoices/invoices.service.ts:27:24  VOID -> PAID
      how VOID -> PAID happens:
         1. InvoicesController.create #1: creates the Invoice row as DRAFT
            at src/invoices/invoices.service.ts:10:12
         2. InvoicesController.void #1: writes DRAFT -> VOID (committed)
            at src/invoices/invoices.service.ts:39:26
         3. InvoicesController.pay #1: writes VOID -> PAID (committed)
            at src/invoices/invoices.service.ts:27:24
  transition-is-guarded     holds
  no-stale-transition       holds
  no-dead-state             holds
  follows-transition-table  n/a (no transition table is declared)
```

**5. Read the counterexample.** Each step is a request, with the line that
ran. `pay` only refuses a draft, so a payment for an invoice that was voided
marks it paid. Allow only an issued invoice:

<!-- quickstart: patch examples/quickstart -->
```diff
--- a/src/invoices/invoices.service.ts
+++ b/src/invoices/invoices.service.ts
@@ -27,3 +27,3 @@
     const paid = await this.prisma.invoice.updateMany({
-      where: { id, status: { not: InvoiceStatus.DRAFT } },
+      where: { id, status: InvoiceStatus.ISSUED },
       data: { status: InvoiceStatus.PAID },
```

**6. Check again.** Every promise holds, and the command exits 0:

<!-- quickstart: run -->
```sh
anabasis check examples/quickstart
```

<!-- quickstart: output -->
```text
Invoice (4 processes, 2 concurrent runs each; 5 states, 5 everystate runs, 0.1 s)
  states: 1 row(s), 2 runs each, symmetry on; local states per run, largest first: InvoicesController.issue (16), InvoicesController.pay (16), InvoicesController.void (16)
  terminal-is-final         holds
  transition-is-guarded     holds
  no-stale-transition       holds
  no-dead-state             holds
  follows-transition-table  n/a (no transition table is declared)
```

<!-- quickstart:end -->

On your own project the report may end with a **Not covered** list: code
anabasis does not understand, with file and line, modelled as "anything may
happen" or left out, and said so, never dropped.
Next: write promises of your own about counters and balances, run `check
--changed origin/main` in CI, or `watch` while you edit ([Usage](#usage)).
A false alarm or a pattern anabasis should understand is worth an
[issue](https://github.com/IsraelAraujo70/anabasis/issues/new/choose).

## Status

v1 targets NestJS + Prisma + Postgres. It checks five built-in promises on every
status enum ([definitions](corpus/README.md#the-promises)), and the promises
you write about counters, balances and statuses in `anabasis.promises.ts`. The scope, stack,
milestones, risks and decisions are in [`docs/plan.md`](docs/plan.md).

- **M0, corpus**: done. Seven mini backends with planted bugs, their fixed
  twins, expected verdicts, and scenarios that reproduce every bug on a real
  Postgres. See [`corpus/`](corpus/README.md).
- **M1, extraction**: done. `anabasis extract` turns a project into the
  [IR](docs/ir.md): every entry point, with services and helpers inlined, down
  to the status reads, writes and locks, plus what it could not follow. Each
  corpus project has its IR written by hand, and the tests check the extractor
  against all fourteen.
- **M2, TLA+ and checking**: done. `anabasis check` builds a TLA+ model per
  entity ([how, and why it keeps the contract](docs/model.md)), runs
  everystate on it and reports each promise, with a counterexample per
  violation in file:line steps. On the corpus it finds every planted bug where
  `expected.toml` says, passes every fixed twin, and TLC agrees with it on
  every model.
- **M3, background**: done. `anabasis watch` checks again on every save,
  and `anabasis check --changed` in CI, only the entities whose part of the
  IR changed ([how](docs/model.md#checking-again-only-what-changed)). Each
  corpus entity takes under half a second.
- **M4, user promises and slicing**: done. Promises live in one typed
  TypeScript file the project's `tsc` checks; each is checked on a model of
  its own slice, with numbers as exact integers in a declared range, and the
  report gives the slice's size. `cut(fn)` trades precision for size
  ([how](docs/model.md#user-promises)).
- **M5, trace conformance**: done. `anabasis init` also writes
  `anabasis.trace.ts`, which records what an integration test makes the
  database do; `anabasis conform` checks, with `everystate conform`, that
  every recorded run is a behaviour of the extracted models, and when one is
  not, names the step, the statement's file:line and what the model allowed
  there ([how, and what it cannot see](docs/model.md#trace-conformance)).
  Every corpus scenario's trace conforms to its own twin's models in CI.
- **v1.0, stable formats and SARIF**: done. Every JSON document carries its
  format's version, with a written rule for when it goes up
  ([`docs/formats.md`](docs/formats.md)) and a [`CHANGELOG.md`](CHANGELOG.md);
  `check --format sarif` puts each violation on its TypeScript line in
  GitHub code scanning, counterexample included.
- **v1.0, distribution**: in review. Prebuilt binaries per platform on
  GitHub Releases, `cargo install anabasis`, an npm package that brings the
  binary and a pinned everystate, and a GitHub Action
  ([what ends it](docs/roadmap.md#distribution-and-the-action-15-16-17)).
  Nothing is published yet.
- **v0.6, first contact with real code**: in review. On four public NestJS +
  Prisma backends ([the field report](docs/field-report.md)) extraction
  takes under 0.1 s, but no entity's check finishes in 120 s: 93% of the
  processes in the slices are code the extractor does not follow (havoc).
  A diagnostic without those processes finds real bugs at 39 writes (mostly
  check-then-act races); 27.8% of the writes it flags are false alarms, one
  of them made by the abstraction, the rest code doing on purpose (or
  harmlessly) what a built-in promise forbids. What to fix first is in the
  report's issues.

What comes after is in [`docs/roadmap.md`](docs/roadmap.md).

## Install

Not published yet: these work once the first release is tagged.

```sh
npm install -D anabasis                 # the binary for your platform, and everystate pinned
cargo install anabasis --locked         # or from source; then npm install -g everystate@0.4.4
```

Or take an archive from [GitHub Releases](https://github.com/IsraelAraujo70/anabasis/releases)
and check it against `SHA256SUMS`. In CI, the Action runs `check --changed`
on pull requests and the full `check` on everything else:

```yaml
on: [pull_request, push]
jobs:
  anabasis:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 0   # --changed needs the base commit
      - uses: IsraelAraujo70/anabasis@v1.0.0
        with:
          project: path/to/project
```

## Usage

```sh
anabasis init path/to/project                       # anabasis.d.ts, anabasis.trace.ts and a starter anabasis.promises.ts
anabasis check path/to/project                      # every promise, with counterexamples
anabasis check path/to/project --format json        # the same, every counterexample included
anabasis check path/to/project --format sarif       # SARIF 2.1.0, for GitHub code scanning
anabasis check path/to/project --out models/        # keep the generated .tla and .cfg
anabasis check path/to/project --checker tlc        # TLC instead of everystate
anabasis check path/to/project --changed origin/main # only entities this branch changed
anabasis check path/to/project --changed HEAD        # only entities uncommitted edits changed
anabasis check path/to/project --entity Order       # only this entity (repeat for more)
anabasis check path/to/project --update-baseline     # accept today's findings: CI fails only on new ones
anabasis watch path/to/project                      # check, then again on every save
anabasis conform path/to/project trace.jsonl        # every run a test recorded is a behaviour of the models
anabasis extract path/to/project                    # the IR, as JSON
anabasis extract path/to/project --format mermaid   # a state diagram per entity, as Markdown
```

The project directory holds `prisma/schema.prisma` and `anabasis.toml`
(terminal statuses, transaction wrappers and ambient clients, `[check] instances`, `[check]
values`; see any corpus project), and optionally `anabasis.promises.ts`:

```ts
import type { Wallet } from './src/generated/prisma/client.js';
import { WalletStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

promise<Wallet>('balance-never-negative', (w) => w.balance >= 0);
promise<Wallet>('closed-wallet-is-empty', (w) => w.status !== WalletStatus.CLOSED || w.balance === 0);
```

A promise compares the row's status and `Int` fields with each other or with
literals, joined by `&&`, `||` and `!`; anything else is an error at its line.
It may also ask about the row's past with `ever`, and `step` states what must
hold for every step that changes a row, on the row before and after it
([how](docs/model.md#steps-and-history)):

```ts
step<Job>('starts-only-from-the-queue', (before, after) =>
  before.status === after.status || after.status !== JobStatus.RUNNING ||
  ((before.status === JobStatus.QUEUED || before.status === JobStatus.RETRY) &&
    !ever(before, (j) => j.status === JobStatus.CANCELLED)));
promise<Job>('cancelled-never-done', (j) =>
  j.status !== JobStatus.DONE || !ever(j, (past) => past.status === JobStatus.CANCELLED));
```

`lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)` declares a lease on a
`DateTime` field: a run that writes the clock there takes the row over only
once the lease another run holds ran out (`job-lease/after-expiry`), and a
run whose lease was taken over writes the row no more (`job-lease/fenced`),
checked on an abstract clock ([how](docs/model.md#leases)).

`eventually<Payment>('failed-payment-gets-refunded', (p) => ...)` takes the
same expressions as a `promise` and asks less: a row may break it, but does
not stay broken. A run may die halfway (at most one per behaviour), runs in
progress keep going and crons keep firing, so a reconciliation cron can
repair what a crash left; the report shows the behaviour that never repairs
it ([how](docs/model.md#promises-about-what-happens-later)).


A provider, a queue or a webhook has no code to read, so by default what it
says can be anything, any number of times. The same file can declare one,
what the code hears from it, and what it can be trusted to say
([how it is modeled](docs/model.md#providers-and-declared-assumptions)):

```ts
const gateway = provider<Payment, 'PAID' | 'FAILED'>('gateway', ['PAID', 'FAILED']);
answers(gateway, GatewayClient.prototype.charge, (paymentId) => ({ id: paymentId }));
callback(gateway, GatewayWebhookController.prototype.handle, (e) => ({ row: { id: e.paymentId }, outcome: e.status }));
assume(gateway, 'honest'); // it says only what it did: FAILED only for a card it never charges
promise<Payment>('no-credit-back-for-a-charged-card', (p) => gateway(p) !== 'PAID' || p.creditReturned === 0);
```
Include the file and `anabasis.d.ts` (from `anabasis init`) in your
`tsconfig`, so a renamed field fails `tsc`. `check` exits 0 when every promise holds and 1 when one is violated;
with `--changed` that is about the entities it checked (the branch's changes
against where it left `origin/main`, uncommitted ones included), so CI needs
that commit in its clone (`fetch-depth: 0`). On `main` itself, after a merge,
`--changed origin/main` compares a commit with itself and checks nothing: run
the full `check` there.
A project adopting anabasis with findings it cannot fix at once accepts them
with `--update-baseline`, which writes `anabasis.baseline.toml`: from then
on `check` exits 1 only on a finding the file does not list, and the report
marks each finding known or new. Entries name a finding without its line
(promise, entity, file, function, transition), so moving code keeps it
known ([format](docs/formats.md#the-baseline-of-known-findings)).
It needs [everystate](https://github.com/mattzcarey/everystate)
(`npm install -g everystate@0.4.4`, or `ANABASIS_EVERYSTATE`); `--checker tlc`
needs Java and `ANABASIS_TLC_JAR` pointing at `tla2tools.jar`.

```text
$ anabasis check corpus/cases/09-wallet-close-deposit/buggy
closed-wallet-is-empty on Wallet (anabasis.promises.ts:6:1; 2 concurrent runs each, values -2..2; 22 states, 3 everystate runs, 0.2 s)
  slice: 4 processes, 5 statements (WalletsController.close 2, WalletsController.deposit 1, ...); 0 processes left out
  violated
    src/wallets/wallets.service.ts:51:14
      how it happens:
         1. WalletsController.open #1: creates the Wallet row: status ACTIVE, balance 0
         2. WalletsController.close #1: reads the Wallet row: status ACTIVE, balance 0
         3. WalletsController.deposit #1: changes the row from status ACTIVE, balance 0 to status ACTIVE, balance 1 (committed)
         4. WalletsController.close #1: changes the row from status ACTIVE, balance 1 to status CLOSED, balance 1, commits
```

```text
$ anabasis check corpus/cases/02-order-ship-cancel/buggy
Order (5 processes, 2 concurrent runs each; 57 states, 11 everystate runs, 0.2 s)
  terminal-is-final         violated
    src/orders/orders.service.ts:21:14  CANCELLED -> SHIPPED, DELIVERED -> SHIPPED
      how CANCELLED -> SHIPPED happens:
         1. OrdersController.create #1: creates the Order row as PENDING
         ...
         5. OrdersController.cancel #1: writes PAID -> CANCELLED, commits
         6. OrdersController.ship #1: writes CANCELLED -> SHIPPED, commits
```

A test records a trace with the file `anabasis init` writes, by handing the
app a traced client and marking each call it makes as one run:

```ts
import { traceClient, traceRun } from '../anabasis.trace.js';

const prisma = traceClient(new PrismaClient({ adapter }), { file: 'trace.jsonl' });
// ... give `prisma` to the Nest module under test, then:
await traceRun(() => payments.refund(id));
```

```text
$ anabasis conform corpus/cases/01-payment-late-failure/fixed buggy-run.jsonl
5 queries in 5 runs; 0 ignored (they change nothing a model tracks), 0 left out as failures the model does not show
Payment row 1a28d23d-... (5 steps; 2 concurrent runs): does not conform
  step 5 (trace line 5): ProviderWebhookController.handle #1 at src/payments/provider-webhook.controller.ts:35:15
  the code: write at src/payments/provider-webhook.controller.ts:35:15, hit, status FAILED
  the model allows there:
    write at src/payments/provider-webhook.controller.ts:22:15, miss, status none
    write at src/payments/provider-webhook.controller.ts:28:15, miss, status none
    write at src/payments/provider-webhook.controller.ts:35:15, miss, status none
```

That is the buggy twin's run (a late `payment.failed` overwrites a refund)
read against the fixed twin's model, where that write cannot match a
refunded payment. `conform` exits 0 when every run conforms, 1 when one does
not or a query is outside the IR, 2 on an error.

## Layout

```text
crates/anabasis   the CLI, the extractor (`extract`), the model checking (`check`) and trace conformance (`conform`)
crates/corpus     loads the corpus and checks that its expectations point at real code
npm/              the npm package: a launcher, one package per platform binary
action.yml        the GitHub Action
corpus/           the acceptance corpus (TypeScript, pnpm workspace)
examples/         the sample backend the quickstart runs on
docs/plan.md      scope, stack, milestones, risks, decisions
docs/roadmap.md   the phases after M4, in order, with what ends each one
docs/field-report.md  anabasis on four public backends, every finding triaged (docs/field-test/ reruns it)
docs/ir.md        the intermediate representation
docs/formats.md   the output formats, their versions, and the SARIF mapping
CHANGELOG.md      what changed, milestone by milestone
docs/model.md     the TLA+ model built from it, and why it keeps the contract
```

## Development

```sh
cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo build && cd corpus && docker compose up -d --wait && pnpm install && pnpm test
```

`cargo test` needs everystate. With `ANABASIS_TLC_JAR` set it also runs every
model on TLC and checks that both agree; CI requires it.

Contributing, the test rules and how a new pattern enters: [`CONTRIBUTING.md`](CONTRIBUTING.md).

## License

MIT
