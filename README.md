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

The model checker is written in Rust and lives in this repository
([`crates/everystate`](crates/everystate)). Release 1.0 ships the first
three lines of the [roadmap](docs/roadmap.md) plus refinement checking
against hand-written `.tla` specs:

1. **TLA+ runtime** (`anabasis tla`): run hand-written specs (`.tla` + `.cfg`)
   on the built-in checker instead of TLC on the JVM, with TLC parity
   ([`docs/tla-parity.md`](docs/tla-parity.md)).
2. **Bug hunter** (`anabasis check`): built-in concurrency promises, user
   promises (`anabasis.promises.ts`), and refinement against hand-written
   `.tla` specs (`[[refinements]]`, [`docs/refinement.md`](docs/refinement.md))
   checked on real code in pull requests.
3. **Stryker for TLA+** (`anabasis mutate`): mutate real TypeScript code
   and check that built-in promises, user promises, and hand-written `.tla`
   refinements notice ([`docs/stryker.md`](docs/stryker.md)).
4. **Spec creator** (post-1.0, long term): extract models precise enough to
   replace hand-written specs.

It is framework- and ORM-agnostic in direction, with no per-framework
adapters planned; today it reads NestJS + Prisma + Postgres.

## The contract

> **The generated model contains every behaviour the code can have.** It may
> contain more, never fewer.

- The model passes: the code keeps that promise, within the declared bounds
  and under the soundness assumptions below.
- The model fails: a real bug, or an effect of the simplification. The report
  shows the trace for a person to check.
- Nothing the extractor does not understand is dropped silently. It becomes
  "anything can happen here" in the model, or it is listed as **not covered**,
  with file and line.

Every design decision that conflicts with this contract loses.

### Soundness assumptions (H1–H3)

The zero-false-pass guarantee applies to **honest developers writing idiomatic
TypeScript**, under three explicit assumptions (documented in detail in
[`docs/model.md`](docs/model.md#assumptions-behind-the-contract)):

- **H1 (Single data-access client):** only the configured data-access adapter
  (Prisma) writes to tracked database tables. Importing a secondary database
  driver (`pg`, `knex`, `typeorm`, `kysely`, `drizzle-orm`, `pg-boss`, etc.) in
  any loaded file is flagged as **not covered** and rejected in `[trust]`.
- **H2 (Idiomatic TypeScript, no adversarial metaprogramming):** project code
  does not smuggle database writes into third-party library objects through
  reflection, dynamic-key aliasing, prototype pollution, or runtime shadowing
  (such as `Object.keys`/`Object.values` aliasing into a `Map`, `Proxy` traps
  on external clients, `accessor` shadowing a method, or mutating library
  prototypes). Out-of-model examples are documented in
  `crates/anabasis/tests/fixtures/out-of-model-trust`.
- **H3 (Honest external types under `[trust]`):** when `anabasis.toml` lists an
  external package under `[trust].packages` (for example `ioredis` or
  `@nestjs/microservices`), an injected dependency whose declared type comes
  from that package and whose DI token is not bound to a project class or a
  database-reaching provider is assumed not to write to tracked tables. Any
  visible contradiction in the DI graph fails with a configuration error;
  callbacks passed to trusted clients that reach the database still produce
  havoc + **not covered**; and every relied-on assumption is disclosed in the
  IR, check report, and SARIF log.

## Quickstart

From nothing to a first verdict in about ten minutes, most of it compiling.
You need Rust 1.98 or later ([rustup](https://rustup.rs)), Node 24 and git.
The steps run on [`examples/quickstart`](examples/quickstart), a small
invoicing backend with one bug planted in it; to run them on your own
project, use its path instead (the directory with `prisma/schema.prisma`).
CI follows this section, command by command, and fails when its output
stops matching what is shown here.

<!-- quickstart:begin -->

**1. Install** anabasis, with the model checker built in. Prebuilt binaries
and packages are under [Install](#install); to build from source and run on
the repository's sample:

<!-- quickstart: skip CI runs on its own checkout of the repository -->
```sh
git clone https://github.com/IsraelAraujo70/anabasis
cd anabasis
```

<!-- quickstart: run -->
```sh
cargo install --path crates/anabasis --locked
```

**2. Initialize the project.** `init` writes a starter `anabasis.toml`
listing each model's statuses (all commented out), `anabasis.d.ts` and a
starter `anabasis.promises.ts` (add both to your `tsconfig` `include`; the
sample already has them), and `anabasis.trace.ts`, which you can ignore until
you want [trace conformance](#usage). It never touches your code.

<!-- quickstart: run -->
```sh
anabasis init examples/quickstart
```

**3. Say which statuses are final.** The schema cannot tell anabasis that
a paid or voided invoice must stay that way; `anabasis.toml` does.
Uncomment the statuses that are final in the `anabasis.toml` that `init`
wrote:

<!-- quickstart: patch examples/quickstart -->
```diff
--- a/anabasis.toml
+++ b/anabasis.toml
@@ -1,4 +1,4 @@
 # Which statuses are final: once there, a row never leaves them.
 # Uncomment and keep the terminal ones.
-# [entities.Invoice]
-# terminal = ["DRAFT", "ISSUED", "PAID", "VOID"]
+[entities.Invoice]
+terminal = ["PAID", "VOID"]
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
Invoice (4 processes, 2 concurrent runs each; 5 states, 1 everystate run, 0.1 s)
  states: 1 row(s), 2 runs each, symmetry on; local states per run, largest first: InvoicesController.create (1), InvoicesController.issue (1), InvoicesController.pay (1)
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

Entry points: 4, found by the framework adapter

Calls: 4 to one function, 0 to one of several chosen at run time, 0 not followed (havoc)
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
Invoice (4 processes, 2 concurrent runs each; 5 states, 1 everystate run, 0.1 s)
  states: 1 row(s), 2 runs each, symmetry on; local states per run, largest first: InvoicesController.create (1), InvoicesController.issue (1), InvoicesController.pay (1)
  terminal-is-final         holds
  transition-is-guarded     holds
  no-stale-transition       holds
  no-dead-state             holds
  follows-transition-table  n/a (no transition table is declared)

Entry points: 4, found by the framework adapter

Calls: 4 to one function, 0 to one of several chosen at run time, 0 not followed (havoc)
```

<!-- quickstart:end -->

The **Calls** line says how the calls anabasis went through were resolved:
to one function, to one of several the code picks at run time (each followed
as an alternative), or not followed at all.
On your own project the report may end with a **Not covered** list: code
anabasis does not understand, with file and line, modelled as "anything may
happen" or left out, and said so, never dropped.
Next: write promises of your own about counters and balances, run `check
--changed origin/main` in CI, or `watch` while you edit ([Usage](#usage)).
A false alarm or a pattern anabasis should understand is worth an
[issue](https://github.com/IsraelAraujo70/anabasis/issues/new/choose).

## Status

`anabasis check` reads a NestJS + Prisma + Postgres backend (or generic
exported entry points via `[entry_points] mode = "generic"`) and checks five
built-in promises on every status enum
([definitions](corpus/README.md#the-promises)), user promises about
counters, balances and statuses in `anabasis.promises.ts`, and hand-written
`.tla` refinements declared under `[[refinements]]`
([`docs/refinement.md`](docs/refinement.md)). Each answer comes from a TLA+
model of only the code that can affect the promise
([how, and why it keeps the contract](docs/model.md)), run on the built-in
checker ([`crates/everystate`](crates/everystate), no separate install);
TLC agrees with it on every corpus model. `watch` and `check --changed`
check again only what changed, `conform` checks recorded test runs against
the model, `--format sarif` puts violations in GitHub code scanning, and
`anabasis mutate` scores promises and hand-written `.tla` refinements
against concurrency mutations ([`docs/stryker.md`](docs/stryker.md)).

Release `1.0.0`
([GitHub Releases](https://github.com/IsraelAraujo70/anabasis/releases))
ships the built-in checker, `anabasis tla` (a drop-in for TLC in CI,
[how](#replacing-tlc-in-ci)), `anabasis check` with `[[refinements]]`, and
`anabasis mutate`. On four public backends
([the field report](docs/field-report.md)) the checks did not finish within
their budget at first; the work since then
([roadmap](docs/roadmap.md#shipped)) addressed real-code extraction patterns
and state-space scale. Post-1.0 work focuses on Spec creator precision and
scale ([`docs/roadmap.md`](docs/roadmap.md)); the scope, stack, risks and
decisions are in [`docs/plan.md`](docs/plan.md).

## Install

Releases from 0.7.2 on are on npm and crates.io; from 1.0.0 on, the model
checker is built into the binary with no separate install.

```sh
npm install -D anabasis                 # the binary for your platform
cargo install anabasis --locked         # or from source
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
anabasis init path/to/project                       # anabasis.d.ts, anabasis.trace.ts, and starter anabasis.promises.ts and anabasis.toml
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
anabasis tla Spec.tla -config Spec.cfg             # a hand-written TLA+ spec, as TLC runs it
anabasis mutate path/to/project                     # plant small concurrency bugs; report the ones no promise or refinement notices
```

The project directory holds `prisma/schema.prisma` and `anabasis.toml`
(terminal statuses, transaction wrappers and ambient clients, `[check] instances`, `[check]
values`, the budget of each model in `[check.budget]`, the entry points a check is about in `[scope]`; see any corpus project), and optionally `anabasis.promises.ts`:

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
`tsconfig`, so a renamed field fails `tsc`. `check` exits 0 when every promise holds and 1 when one is violated,
and 3 (`[check.budget] exit`) when a model went over its budget of time or
states: it is reported as too large, not covered, never as a pass
([model.md](docs/model.md#the-budget));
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
The model checker, everystate, is built into anabasis: nothing else to
install, no Node. `--checker tlc` needs Java and `ANABASIS_TLC_JAR` pointing
at `tla2tools.jar`.

```text
$ anabasis check corpus/cases/09-wallet-close-deposit/buggy
closed-wallet-is-empty on Wallet (anabasis.promises.ts:6:1; 2 concurrent runs each, values -2..2; 22 states, 1 everystate run, 0.2 s)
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
Order (5 processes, 2 concurrent runs each; 57 states, 1 everystate run, 0.2 s)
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

## Replacing TLC in CI

`anabasis tla` runs a hand-written TLA+ spec on the checker built into
anabasis, with TLC's command line, output and exit statuses. No Java needed:

```sh
anabasis tla Spec.tla -config Spec.cfg            # as java -jar tla2tools.jar -config Spec.cfg Spec.tla
anabasis tla Spec.tla -config Spec.cfg -deadlock  # do not check for deadlock
anabasis tla Spec.tla -workers auto               # one thread per core; same result
```

It prints what TLC prints: the verdict, `N states generated, M distinct
states found`, and on a violation the counterexample as `State 1: ...`.
The exit status is TLC 1.7.4's: 0 success, 10 a false assumption,
11 deadlock, 12 a safety violation, 13 a liveness violation, 150 a spec
that does not parse, 151 a configuration that names what the spec does not
define, 255 a configuration that cannot be read or parsed. A job that
checks TLC's status needs no change. Other errors (an expression TLC cannot
evaluate, say) exit non-zero, but not always with the status TLC uses.

On the [pinned public specs](docs/tla-parity.md) (133 of 149 models, the
other 16 refused) and on every model the corpus generates it gives the same
verdict, the same number of distinct states and the same counterexample
length as TLC. It answers as TLC 1.7.4, and for what TLC 1.7.4 does not run
(the library modules below, `ALIAS`, `POSTCONDITION`, `TLCGet("config")`) as
TLC 1.8.0 with the TLA+ CommunityModules and the TLAPS library on its
classpath.

It runs specs that extend the TLAPS library (`TLAPS`, `NaturalsInduction`,
`WellFoundedInduction`, `FiniteSetTheorems`, `SequenceTheorems`; proof bodies
are parsed and scope-checked as by SANY, and not evaluated during model
checking, as by TLC) and these 15 CommunityModules modules, which it embeds:
`Functions`, `Folds`, `FiniteSetsExt`, `SequencesExt`, `UndirectedGraphs`,
`Bitwise`, `BagsExt`, `Relation`, `FunctionTheorems`, `Graphs`,
`Combinatorics`, `DyadicRationals`, `VectorClocks`, `SVG`, `IOUtils`. Their
pure operators written in plain TLA+ all run; of the ones the checker replaces
with native code, the 48 compared with TLC run (`Range`, `FoldSet`, `SetToSeq`,
`Reverse`, `SimplePath`, `choose`, `Not`, `atoi`, `&`, `^^`, ...) while
divergent native overrides, Java-only overrides (`factorial`,
`NodesOfDirectedMultiGraph`), and external-effect operators (`IOEnv`,
`IOExec`, `Serialize`, ...) are refused by name
([the list](docs/tla-parity.md#the-library-modules)). An `ALIAS` runs when
it is a record written in the spec, `POSTCONDITION` / `POSTCONDITIONS` run
as on TLC 1.8.0, `TLCGet("config")` runs on `.mode`, `.deadlock` and
`.worker` (with an explicit `-workers N`), `TLCGet("level")` runs on
version-invariant plain-spec positions and across TLC 1.8.0 specs, and TLC
registers run when read-only from `ASSUME` or mutated in invariants,
constraints, action constraints or postconditions with one worker.

What it cannot promise TLC's answer for, it refuses by name with status 255
before checking, never with a verdict (0 [known differences](docs/tla-parity.md#known-differences)):

- a TLC option other than the ones above (and those without effect:
  `-cleanup`, `-nowarning`, `-noTE`, `-noTEBin`, `-noGenerateSpecTE`,
  `-metadir`);
- what TLC 1.7.4 does not run and the checker does: `TLCExt`, `Reals`,
  decimals and integers past 2^31 - 1, Unicode operators, a module written
  after the first one's `====`, a file that is not UTF-8, the configuration
  keywords `_PERIODIC`, `_POSSIBLE` and `_RL_REWARD`;
- what TLC answers differently from the checker, or differently from one
  version to the next: `TLCGet("level")` in positions where TLC 1.7.4 and
  TLC 1.8.0 disagree on plain specs (invariants, constraints, views,
  properties, or primed) or under `-workers N`, `TLCGet("config")` outside
  `.mode`/`.deadlock`/`.worker` (or `.worker` under `-workers auto`), a
  `VIEW` together with a `PROPERTY` (TLC's liveness lasso length under
  `VIEW` is non-deterministic even with one worker), a theorem named in the
  configuration, an `ALIAS` that is not a record written in the spec,
  cross-class `EXTENDS` symbol conflicts (e.g. a `THEOREM` vs a definition,
  where TLC 1.7.4 and 1.8.0 disagree), and shadowed `EXTENDS` declarations
  referenced inside the shadowed module;
- what changes TLC's answer from run to run, or the counterexample it can
  rebuild: `RandomElement`, `JavaTime`, `Randomization`, `TLCGet("distinct")`
  outside invariants/postconditions (or in invariants under `-workers N`),
  and mutated TLC registers in `Init`/`Next`/`VIEW`/`PROPERTY`/`ALIAS`, in
  `SYMMETRY`/`CONSTANT` substitutions, or under `-workers N` (`N > 1` or
  `auto`);
- a library operator that diverges from TLC (`IsInjective`, `FoldBag`,
  `kSubset`, `LongestCommonPrefix`, `CausalOrder`, `SVGElemToString`, ...),
  has a TLC Java override the checker does not implement (`factorial`,
  `NodesOfDirectedMultiGraph`), or performs external I/O (`IOEnv`, `IOExec`,
  `Serialize`, ...); the CommunityModules modules it does not embed (`CSV`,
  `Json`, `Statistics`, `CBOR`, `GraphViz`); a file next to the spec named
  like a standard module, a TLC built-in Java module (`AnySet`,
  `TransitiveClosure`, `_TLCTrace`, `_JsonTrace`), or an embedded module with
  native code; a spec named like one; a module written inside another; and any
  module that is neither standard, embedded, nor a `.tla` file next to the
  spec.

```text
$ anabasis tla Spec.tla -config Spec.cfg
Error: unsupported: the operator FoldBag of the module BagsExt (Spec.tla:9): the checker replaces it with code not compared with TLC
anabasis tla stops here instead of giving a verdict that could differ from TLC's.
```

A GitHub Actions job that ran TLC:

```yaml
- uses: actions/setup-java@v4
  with: { distribution: temurin, java-version: 21 }
- run: curl -sSfL -o tla2tools.jar https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
- run: java -jar tla2tools.jar -workers auto -config specs/Spec.cfg specs/Spec.tla
```

becomes:

```yaml
name: TLA+
on: [pull_request, push]
jobs:
  tla:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: actions/setup-node@v7
        with: { node-version: 24 }
      - run: npm install -g anabasis@1.0.0
      - run: anabasis tla specs/Spec.tla -config specs/Spec.cfg -workers auto
```

## Layout

```text
crates/anabasis   the CLI, extractor (`extract`), checker (`check`), TLA+ runner (`tla`), conformance (`conform`) and mutation testing (`mutate`)
crates/everystate vendored TLA+ model checker (`anabasis-everystate`) compiled into `anabasis`
crates/corpus     loads the corpus and checks that its expectations point at real code
npm/              the npm package: a launcher, one package per platform binary
action.yml        the GitHub Action
corpus/           the acceptance corpus (TypeScript, pnpm workspace)
examples/         the sample backend the quickstart runs on
docs/plan.md      scope, stack, milestones, risks, decisions
docs/roadmap.md   the four product lines, what is in flight, and what shipped
docs/field-report.md  anabasis on four public backends, every finding triaged (docs/field-test/ reruns it)
docs/ir.md        the intermediate representation
docs/formats.md   the output formats, their versions, and the SARIF mapping
CHANGELOG.md      what changed, milestone by milestone
docs/model.md     the TLA+ model built from it, and why it keeps the contract
docs/refinement.md  checking extracted models against hand-written `.tla` specs (`[[refinements]]`)
docs/tla-parity.md  `anabasis tla` parity evidence and refusal contract against TLC
docs/stryker.md   mutation testing of promises and refinements (`anabasis mutate`)
```

## Development

```sh
cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo build && cd corpus && docker compose up -d --wait && pnpm install && pnpm test
```

With `ANABASIS_TLC_JAR` set, `cargo test` also runs every model on TLC and
checks that both checkers agree; with `ANABASIS_TLC_LIBRARY` set (the
classpath of TLC 1.8.0 with the CommunityModules jar and the TLAPS library)
it also compares what `anabasis tla` runs of those. CI requires both;
`.github/scripts/tla-parity-refs.sh` downloads them by checksum.

Contributing, the test rules and how a new pattern enters: [`CONTRIBUTING.md`](CONTRIBUTING.md).

## License

MIT. anabasis includes the source of
[everystate](https://github.com/mattzcarey/everystate), the TLA+ model
checker it runs, by Matt Carey, under the MIT license (copyright (c) 2026
Matt Carey), from tag v0.4.6: it is in [`crates/everystate`](crates/everystate),
with the changes made to it in
[`UPSTREAM.md`](crates/everystate/UPSTREAM.md). [`NOTICE`](NOTICE) carries its
license.
