# The model

`anabasis check` turns the [IR](ir.md) into one TLA+ module per entity (for
the five built-in promises) and one per user promise, runs a model checker on
each and reports every promise. This document says what that
module contains and why each rule keeps the contract:

> The generated model contains every behaviour the code can have. It may
> contain more, never fewer.

## Assumptions behind the contract

The soundness contract targets **honest developers writing idiomatic
TypeScript**, explicitly scoped by three named hypotheses:

- **H1 — Single data-access client.** Only the configured data-access client
  (today: Prisma) writes to tracked database tables. Any loaded file importing
  a secondary database driver (`pg`, `knex`, `typeorm`, `kysely`, `drizzle-orm`,
  `pg-boss`, `sequelize`, `mikro-orm`, etc.) is surfaced in `uncovered` (and
  calls through its imported bindings emit havoc); listing any secondary driver
  in `[trust].packages` is rejected as a configuration error.
- **H2 — Honest developer, idiomatic TypeScript.** Project code does not
  install database-writing behaviour onto third-party library objects through
  reflection, dynamic property walks, prototype mutation, or runtime shadowing
  (e.g. `Object.keys`/`Object.values` aliasing into a `Map`, `Proxy` traps on
  library objects, `accessor` shadowing a declared method, `extends Error`
  metaprogramming, or prototype pollution). These constructs are explicitly out
  of model and documented in the sibling fixture
  `crates/anabasis/tests/fixtures/out-of-model-trust`.
- **H3 — Honest declared types for `[trust]` packages.** When `anabasis.toml`
  declares `[trust] packages = [...]`, an injected dependency whose declared
  TypeScript type comes from a listed package and whose DI token is not bound
  by the DI graph to any project class or database-reaching provider is trusted
  not to write to tracked tables (`Value::Unknown`). Visible contradictions
  (the token is bound to a project class, `useClass`, `useExisting` of a
  project class, or a database-reaching `useValue`/`useFactory`) fail loudly
  with a configuration error (exit 2). Callbacks registered on a trusted client
  that touch the database (e.g. `cache.on('message', () => db.write())`) still
  trigger havoc + `uncovered` through the standard argument capability rule.
  Every trusted injection relied on during extraction is recorded in
  `assumptions` across the IR, text/JSON report, and SARIF log.

The code is in `crates/anabasis/src/check`: `model/` (IR to model: the
model's types in `mod.rs`, then `compile.rs`, `proc.rs`, `specialize.rs`,
`graph.rs`, `finish.rs` and `reduce.rs` in the order a process goes through them),
`tla.rs` (model to TLA+), `run.rs` (the checker loop), `guarded.rs`
(`transition-is-guarded`), `report.rs`. `cargo test` checks the rules below
one by one (`tests/model.rs`), the corpus against `expected.toml`
(`tests/check.rs`), and that TLC and everystate agree on all of it.

## One row, many runs

The module holds one row of the entity, the tracked row. All five promises
speak of one record at a time, so a behaviour that breaks one is a behaviour
of some row, and the tracked row can be that row.

Every process in the IR that has a statement on the entity runs as N
concurrent instances (`[check] instances` in `anabasis.toml`, 2 by default).
An instance is idle or somewhere in a run; when a run ends it is idle again
and may start another. So every process runs any number of times, at any
moment, with at most N runs at once. That bound is the only one: within it,
the checker explores every interleaving.

## Which statements touch the tracked row

A process names rows by values (`{ "id": "event.orderId" }`). Each run picks,
for every row it names, whether that row is the tracked one. anabasis does not
keep that choice in the state: it compiles one variant of the process per
answer, before the checker runs.

- In a variant where a row is not the tracked one, the statements on it leave
  the model (they do nothing to the tracked row), and a test on what a read of
  it returned is opaque (both branches).
- Two names that the IR cannot show equal are separate choices. Both may be
  the tracked row: then they are the same row.
- `"?"` (a value the extractor could not name) is chosen afresh at each
  statement.
- `order.id`, where `order` is an earlier read of the entity, is that read's
  row. If the read may have found nothing, the statement may hit the tracked
  row or not.
- A name rooted at a loop element, or at a bind made inside a loop, is chosen
  again in every iteration.
- Key locks whose key names a row of another entity, and keys the
  extractor could not read, protect nothing: left out. Leaving out a lock only
  adds interleavings.

**Generated ids.** A unique field the IR lists in `generated` (an
`@default(uuid())` id no create sets) has no value before the create that
makes the row. So a statement that names the tracked row by such a field runs
only once some create of it has run, committed or not (the variable `born`,
which never goes back to false). The check is made at the statement itself,
because the run may learn the id in the middle (from another table, or from
its own create). Without this rule a `FOR UPDATE` could run before the row
exists, lock nothing, and let the transaction race after the row appears,
which cannot happen with a generated id (corpus case 02). For a field the
client chooses, or an `autoincrement()` id anyone can guess, it can, and the
model allows it. An id the code makes with a random generator in the
create's own `data` (`id: uuidv7()`, case 22) is generated too; one it keeps
in a variable first is not, since the run may lock or read by it before the
create.

**Fields only a write gives a value.** A field the IR lists in `set_later`
(an optional unique field no create sets) has no value in a new row, so a
statement can find the tracked row by it only after a write gave it one
(the variable `given`, the set of such fields some write set; a create
empties it). Only a hit waits: before that write the statement may still
run and miss, which is what it does in the code. Without this rule a
webhook that finds a payment by the provider's reference could settle it
before the request that records the reference, and the request's late write
would land on the settled payment, which cannot happen (corpus case 21).
The write counts when it lands, before its transaction commits, which only
lets others find the row sooner. The extractor lists a field only when
every lookup by it goes through a unique `where`, which refuses a `null` or
missing value (corpus case 21 shows Prisma refusing both on Postgres); a
`findFirst` or `updateMany` by an input that is `null` finds exactly the
rows with no value. When code the extractor cannot follow
touches the entity, it may give the field a value at any time, and no field
waits.

## Steps

The unit of interleaving is the database statement (see "What the corpus
changed" in `ir.md`). Each TLA+ action is one statement of one instance, with
everything that follows it up to the next statement folded in: tests, a
`throw`, the end of a transaction, the next loop iteration, the end of the run.
None of those touch shared state, except the commit or rollback at the end of
a transaction, and folding that into the last statement adds no behaviour and
loses none: between the last statement and `COMMIT`, the transaction holds
every lock it took and its writes are invisible, so whatever another run did
in that gap it could have done just before the last statement. One exception:
a transaction that creates the row may hand the new id out before it commits,
and a statement using that id can run only after the create; so such a
transaction stops once more before its commit, and lets others run there even
when it is `serializable`.

A run that reaches its end without running a statement on the entity did
nothing to it and is not a step.

### Paths

A step is a path through the code between two statements: the tests it
passes (each with the value it takes), a throw, a transaction end, a loop
iteration. A havoc may also do nothing, so a path may go past it to a later
statement. On code the extractor cannot follow, the tests are opaque
(`if` on a call result, a flag, an environment variable) and come one after
the other between havocs: with every way past each test a path of its own,
a process with M such tests had about 2^M steps, and one handler of a real
project took 258,917 steps for 20 statements (#106: `check --entity` passed
6 GB before writing a model).

An opaque test that narrows nothing (`PCond::Opaque`, no `known` to narrow)
leaves no mark on a step: its guard is `TRUE`, it sets no variable, waits for
no lease level and is not shown in a trace. Two paths that differ only in
the way they went past such tests are the same step, with the same guard
and the same effect. So those tests are left out of the paths, and the paths
from each point of the code are computed once, for every way to reach that
point (`ProcCompiler::walk`), keeping each path once in the order the full
enumeration would have met it first. The model's transitions are the same
set as before, and the first step that reaches a state is the same one, so
the states, verdicts, places and traces are the same: on the corpus every
report is identical on everystate and TLC, before and after. A process
with M such tests now has a number of steps of the order of the square of
its statements.

## The database

These are the generic semantics the IR's statements, isolation levels and
locks have. A database adapter maps its own onto them, and must map each
feature to one that allows at least every behaviour it has
([ir.md](ir.md#adapters)); for Postgres they are its own.

- **Visibility.** A write inside a transaction is visible only to that
  transaction until it commits; everyone else reads the last committed status
  (READ COMMITTED). The module keeps `status` (what the row-lock holder sees)
  and `committed`.
- **Row locks.** A write inside a transaction, and a row lock (`SELECT ...
  FOR UPDATE`, or an `update` that changes nothing tracked) inside one, take
  the row's lock until the transaction ends. A write or row lock by someone
  else waits for it. Outside a transaction, a row lock waits for the lock
  (when the model has transactions) and holds nothing after its statement. A
  row lock on a row that does not exist yet locks nothing.
- **A write that may not match.** A write whose filter matches the committed
  status waits for the lock; one that does not match does not wait, and does
  nothing.
- **Compare-and-set.** A write whose filter asks for the status an earlier
  read of the run saw (`same_as`) matches only when the row, as the writer
  finds it, still has that status. When that read did not see the tracked
  row (it read another row, or found none), the filter says nothing about it
  and the write may land on any status. Such a write is guarded, and it is
  never stale: it lands on the status the read saw, which the tests on that
  read allowed (corpus case 20).
- **Key locks** (Postgres' advisory locks) exclude only holders of the same
  key (`ir.md`), and are held only inside a transaction, until it ends;
  outside one, a key lock waits (when the model has transactions) and holds
  nothing after its statement. Taking a key you hold succeeds.
- **Transactions.** A `throw` inside one rolls it back: its writes are undone
  and its locks released. `serializable` is one atomic step from its first
  statement to its end: meanwhile no other instance moves (on one row, a
  serializable transaction that commits is equivalent to running alone; one
  that aborts is a failure, below). Code before its first statement is not
  part of it. Any
  other level, `repeatable_read`, `snapshot` and `unknown` included, is
  treated as `read_committed`, which allows more interleavings.
- **Failures.** A statement may also fail for reasons the code does not show
  (a deadlock, a timeout, a lost connection). That rolls back the transaction
  and ends the run, which leaves the row as if the run had stopped before the
  transaction. A stopped run is already a behaviour of the model, so failures
  add nothing, except that they free the instance for another run; within the
  instance bound, that is the same as having one run fewer.

## What the IR cannot say

- **Filters it dropped.** The IR keeps only what a `where` says about the
  status. A filter on anything else may make a statement miss a row whose
  status matches, so every read, `read_many` and write may also find nothing.
  A missed `update` or `findUniqueOrThrow` throws; a missed `updateMany` or
  `findUnique` goes on.
- **Creates.** The row starts absent. A create of it either makes the tracked
  row (when it is absent) or makes another row, which does nothing here. When
  nothing in the code creates the entity, rows come from elsewhere, and the
  row starts in any status (the report says so).
- **Code the extractor cannot follow** (`havoc`) may set any status, create or
  delete the row, any number of times, or do nothing; inside a transaction it
  may do it through the transaction or through another connection. Its
  transitions break `terminal-is-final`, `no-stale-transition` and
  `follows-transition-table` wherever a status allows it, and it is never
  guarded: the report shows those violations at its location, with the reason
  in "not covered".

## Havoc-only processes

A process the extractor cannot follow at all is only havocs: on a large
project, dozens or hundreds of them (#61, #101). Each would run as its own N
instances, multiplying the state space exponentially and growing the module
quadratically (930 MB with 427 of them). Instead the processes of a model
that are havoc-only and of the same equivalence class run as one
representative (`Collapse` in `crates/anabasis/src/check/model/compile.rs`).
A lease's model collapses nothing (a havoc may take the lease for the run it
is in, so the run's identity matters), and neither does `conform` (a trace
names every process) or a refinement whose mapping reads locks or uncommitted
state (`refine.rs`).

### Equivalence classes (`HavocShape`)

Two havoc-only processes collapse only when they fall into the same
`HavocShape` tier (checked in order; any process outside all three tiers
stays separate):

1. **Stateless outside-transaction havoc-only (`HavocShape::Stateless`,
   `canonicalize_havoc_only`, #93/#101/#61).**
   - `proc.actions` is non-empty and `proc.fields` contains at most unused
     `FieldKind::Known`.
   - Every statement is a `Havoc`, `CountHavoc`, or `MsgHavoc` outside a
     transaction (`!in_tx && !atomic && !needs_born && needs_set.is_none()`).
   - Every action's micro-ops consist only of `Micro::Run`, `Micro::Throw`,
     and no-op `Micro::IterStart { resets: [], choose: [], element: None }`
     (such as an outside-transaction `for_each { havoc }`, which emits no
     TLA+ code).
   - Every action from any PC has a matching `idle -> idle` action with the
     same statement and stripped micro-ops.
   - *Equivalence key:* the sorted set of distinct `(StmtKind, parent)`
     `HavocKey`s (`Row`, `Count { counter }`, `Msg`) executed by live actions.
   - *Canonical representative:* one stateless `idle -> idle` action per
     distinct `HavocKey` (with `in_loop = false`, allowing `subsume` when the
     rest of the model qualifies), collecting every matching `Place` into
     `Stmt::places`.

2. **Single-row lock-free single-transaction havoc-only
   (`HavocShape::CanonicalInTx { atomic, can_commit, can_rollback }`,
   `canonicalize_in_tx_havoc_only`, #61).**
   Active only on single-row models with no parent row and no lease
   (`rows == 1 && parent.is_none() && lease.is_none()`).
   - `proc.actions` is non-empty and `proc.fields` contains at most unused
     `FieldKind::Known`.
   - Every statement has `in_tx && !parent && !needs_born && needs_set.is_none()`
     and is either `StmtKind::Havoc` (all sharing one `atomic` flag, i.e. all
     `read_committed` or all `serializable`) or `StmtKind::Commit { serializable }`
     with `!stmt.atomic && serializable == atomic`.
   - Every `Commit` action ends at `idle` (`to == None`) with `[Run(Hit), TxEnd(atomic, commit=true)]`
     (or `[Pause, Run(Hit), TxEnd]` from `idle` when `atomic`), modulo no-op
     `IterStart`.
   - Every `Havoc` action's stripped micro-ops are one of:
     - stay inside the transaction (`Run(Changed)` to a havoc-only PC),
     - advance to a commit-only PC (`Run(Changed)`, plus `Pause` when `atomic`),
     - roll back and throw to `idle` (`Run(Changed), TxEnd(atomic, commit=false), Throw`).
   - Every live `Havoc` statement is reachable from `idle`, can stay in the
     transaction, and shares the same `(can_commit, can_rollback)` pair (with
     at least one of the two true, and `can_commit` matching the presence of
     commit-only PCs).
   - *Equivalence key:* `(atomic, can_commit, can_rollback)` — so lock-free
     single-transaction havoc-only processes with 1, 2, or more `Havoc`
     statements under the same isolation and commit/rollback capability share
     one class.
   - *Canonical representative:* a minimal 1-havoc (+ optional 1-commit)
     process collecting every `Havoc` `Place` on the canonical `Havoc` and
     every `Commit` `Place` on the canonical `Commit`.

3. **Single-row stateful exact-CFG havoc-only (`HavocShape::StatefulExact`,
   `canonicalize_stateful_havoc_only`, #61).**
   Active only on single-row models with no parent row and no lease
   (`rows == 1 && parent.is_none() && lease.is_none()`).
   - `proc.actions` is non-empty, `proc.fields` contains at most unused
     `FieldKind::Known`, and at least one live action executes `StmtKind::Havoc`.
   - Every statement has `in_tx && !parent` and is one of:
     - `Havoc` (`!needs_born && needs_set.is_none()`),
     - `Commit { serializable }` (`!atomic && !needs_born && needs_set.is_none()`),
     - `LockRow { slot: None, throws }` (preserving `in_tx`, `atomic`,
       `needs_born`, `needs_set`, and `throws`),
     - `LockKey { key, slot: None }` (preserving `in_tx`, `atomic`,
       `needs_born`, `needs_set`, and exact `key` index).
   - Every action's micro-ops consist only of `Micro::Run` (with
     `Hit`/`Miss`/`Locked`/`Changed`, never `Other`), `Micro::TxEnd`,
     `Micro::Pause`, `Micro::Throw`, and no-op `Micro::IterStart`.
   - The process satisfies at least one of two single-holder invariants:
     - **Common scalar mutex (`has_common_mutex`):** a single scalar lock
       (`rowLock` or one constant/single-row advisory lock `adv.k`) is
       acquired (`Outcome::Locked`, with no subsequent `TxEnd`) on every
       `idle -> non-idle` action, never released by `TxEnd` on any
       `non-idle -> non-idle` action, and every `idle -> idle` action either
       acquires that mutex or is a pure non-havoc stutter (`LockRow(Miss)` or
       `Commit(Hit)`).
     - **Single-row single-transaction invariance (`is_single_row_single_tx`):**
       every statement is `Havoc`, `Commit`, or throwing
       `LockRow { slot: None, throws: true }` (no advisory locks); every
       `Commit` ends at `idle`; no `TxEnd` ends at a non-idle PC; and via
       forward reachability (`unlocked_pcs`, PCs reachable from `idle`
       without acquiring `rowLock`), every action from an unlocked PC is
       either `Commit -> idle`, `LockRow(Locked)` acquiring `rowLock`,
       `LockRow(Miss) -> idle`, or a `Havoc` statement that is also reachable
       from `idle` and (when stepping to a non-commit PC) has a matching exit
       to rollback or a commit-only PC (with `Pause` if `atomic`).
   - *Equivalence key:* `StatefulSig { stmts, actions }`, obtained by
     deterministic BFS numbering of reachable PCs and statements starting
     from `idle` (`None`), preserving exact statement kinds, lock keys,
     `atomic`, `needs_born`, `needs_set`, outcomes, and CFG edges.
   - *Canonical representative:* the BFS-canonicalized process, collecting
     every matching `Havoc` and `Commit` `Place` across the class into
     `Stmt::places`.

**Conservative exclusions.** A process never collapses with another if it
contains any precise `Read`/`ReadMany`/`Write`/`Create`/`Claim`/`Child`/
`Message`/`Event` statement; has a different isolation level (`read_committed`
vs `serializable`), different commit/rollback capability, different lock key
or lock acquisition order, or different `needs_born`/`needs_set` guard; uses
non-throwing `LockRow { throws: false }` without a common mutex (where a
missed lock can continue to a non-idle PC without holding `rowLock`); uses a
row-parameterized `LockKey` (whose specialization adds an unlocked
`id != tracked` branch alongside the locked `id == tracked` branch, violating
`has_common_mutex`); runs `Havoc` before acquiring a `LockKey` (violating
`has_common_mutex` and `is_single_row_single_tx`); or lives in a multi-row
(`rows > 1`), parent-row, or lease model (where distinct runs can hold
independent locks on distinct rows or distinct leases).

### The one process and its places

The first process of each `HavocShape` stays (preserving deterministic order).
`Collapse` runs directly on unmerged `ProcCompiler::finish` output (one
`Micro::Run` per action, every `in_tx -> idle` action ending in `TxEnd`) before
`reduce_proc`.
Each of its event-emitting statements (`Havoc`, `Commit`, `CountHavoc`,
`MsgHavoc`) carries the places of the matching statement in every process of
that shape (`Stmt::places`), and its events are raised under a compact token
(`*<pid>.<stmt>`) in the TLA+ module so checker step cost and module size
stay constant in the number of collapsed processes (#110). `Report` prints
each token event the first time a step does it, and Rust
(`run::expand_places`) expands each token back to every distinct place it
stands for, keeping the first trace per `(kind, at, from, to)` event. So a
violation of any separate process is still reported at each of their places.
Its trace is the collapsed process's, with the last step shown as the process
whose place the event is at; the report has a note listing the processes that
ran as another one. On `[[refinements]]` (which stop at the first
counterexample trace), a stateful collapsed havoc-only violation reports a
single `RefinementFinding` attributed to the representative's `at`, matching
unreduced refinement behavior.

### Soundness proof (including `instances = 1, 2` and `symmetry = true, false`)

Write $M$ for the unreduced model with equivalence-class processes
$P_1, \dots, P_m$ ($m \ge 2$, each with $N \ge 1$ instances) alongside
arbitrary other processes $Q$, and $M'$ for the reduced model where only
canonical representative $P_1'$ (with $N$ instances) runs alongside $Q$.
We show $M$ and $M'$ reach the exact same shared states and raise the exact
same set of `(kind, at, from, to)` violation events for every $N \ge 1$
(`instances = 1` and `instances = 2`) and both `symmetry = false` and
`symmetry = true`.

- **Tier 1 (`Stateless`).** A step of any $P_i$ reads and writes only shared
  variables and its own `pc`/`known`; outside a transaction and with no lease
  it never reads `me` (`atomic \in {NONE, me}` is `atomic = NONE`), and
  no-op `IterStart` emits no TLA+ code. Every step of $P_i$ at statement $j$
  is simulated in $M'$ by an idle run of $P_1'$ taking its canonical
  `idle -> idle` action for `HavocKey(j)` (which leaves all $N$ runs of
  $P_1'$ idle, so it is always available even for $N = 1$), producing the
  identical shared-state update and raising the identical event at every
  merged place of that key. Conversely, any step of $P_1'$ is simulated in
  $M$ by an idle run of the target $P_i$ (whose `HavocKey(j)` statement has
  an `idle -> idle` step by rule 4).

- **Tier 2b with common scalar mutex (`has_common_mutex`).** Because every
  `idle -> non-idle` transition in $P_1, \dots, P_m$ acquires the *same*
  scalar mutex $\mu \in \{\text{rowLock}, \text{adv}[k]\}$ and no
  `non-idle -> non-idle` transition releases it, every non-idle run across
  the entire class $P_1, \dots, P_m$ holds $\mu = \text{me}$. Since $\mu$ is
  scalar, **at most one run across all of $P_1, \dots, P_m$ can be non-idle
  at any reachable state of $M$**, regardless of $m$ and $N$. Mapping that
  unique active run (when present) to one run $r^*$ of $P_1'$ yields an exact
  1-to-1 strong bisimulation between $M$ and $M'$ for every $N \ge 1$
  (including $N = 1$, where $M$ had $m$ total runs of the class and $M'$ has
  $1$, yet $M$ still never had two non-idle runs at once). Any `idle -> idle`
  step either acquires $\mu$ (only possible when $\mu = \text{NONE}$, so
  $r^*$ is idle) or is a pure stutter (`LockRow(Miss)` / `Commit(Hit)`) that
  changes no shared state and raises no event (`Breaks(row, row)` is `FALSE`
  for both `Always` and `Step` promises).

- **Tier 2a (`CanonicalInTx`) and Tier 2b (`is_single_row_single_tx`).**
  On a single-row model with no parent row, no lease, and no advisory locks,
  the only per-run ownership variables any $P_i$ can hold are the scalars
  `rowLock` and `atomic`. Every `Havoc` action in `tla.rs` is guarded by
  `IF inner THEN Free(rowLock, me) ELSE rowLock = NONE` and
  `atomic \in {NONE, me}`. Therefore:
  1. **At most one run $h$ across $P_1, \dots, P_m$ holds `rowLock = h` or
     `atomic = h` at any reachable state of $M$.** Two distinct runs
     $h_1 \neq h_2$ cannot hold `rowLock = h_1` (after `Pause` clears
     `atomic`) and `atomic = h_2` simultaneously because every `atomic := me`
     step either guards `Free(rowLock, me)` / `rowLock = NONE` (`Havoc`,
     `LockRow(Locked)`) or releases `atomic` via `TxEnd` in the same step
     (`LockRow(Miss)` with `throws = true`), while every `rowLock := me` step
     guards `atomic \in {NONE, me}`.
  2. While $h$ holds `rowLock = h` (or `atomic = h`), no other run
     $r \neq h$ in $P_1, \dots, P_m$ can execute `Havoc` (both `inner = TRUE`
     and `inner = FALSE` are disabled when `rowLock = h`) or
     `LockRow(Locked)`! The only actions any unlocked non-idle run $r$ can
     take are pure no-ops (`LockRow(Miss) -> idle`, or `Commit -> idle` when
     `rowLock != r`, which leaves `committed`/`cvals`/`status`/`vals`/locks
     unchanged and raises `PromEv(row, row) = {}`).
  3. Whenever any run $r$ of $P_i$ executes `Havoc(inner = FALSE)` (through
     another connection, requiring `rowLock = NONE`), it mutates the
     committed row immediately while leaving `rowLock = NONE`. If $r$ stays
     unlocked (e.g. `atomic = NONE`, or after `Pause` clears `atomic`), $r$
     holds no lock and no uncommitted write. In $M'$, we simulate any
     lock-holding run $h$ using one run $r^*$ of $P_1'$ (available even for
     $N = 1$!). Whenever a run $r$ performs `Havoc(inner = FALSE)` without
     holding `rowLock`/`atomic`, $r^*$ (currently idle, since `rowLock` and
     `atomic` are not held by the class) executes the same `Havoc(inner = FALSE)`
     and immediately takes its guaranteed exit (`Rollback -> idle`, or
     `Commit -> idle` from a commit-only PC, which is a pure no-op since
     `rowLock = NONE`), returning $r^*$ to `idle` in the exact same shared
     state with the exact same events! If $r$ later executes another `Havoc`
     from its unlocked PC (only possible once `rowLock = NONE` again),
     `from_idle` guarantees $P_1'$ can take that same `Havoc` directly from
     `idle`. For `CanonicalInTx`, every `Havoc` in a process shares the same
     `(atomic, can_commit, can_rollback)` capabilities, so the 1-havoc
     (+ optional 1-commit) representative simulates arbitrary sequences of
     1, 2, or more `Havoc`s inside the transaction.
  4. Conversely, every trace of $M'$ is simulated directly by one run of the
     target $P_i$ in $M$: for `StatefulExact`, $P_i$ has the identical
     canonical CFG; for `CanonicalInTx`, any run of $P_i$ starts at its
     matching `Havoc` from `idle`, loops at that `Havoc` (`can_stay`) for
     any subsequent in-transaction havocs, and takes its matching `Commit`
     (`can_commit`) or `Rollback` (`can_rollback`) to `idle`.

- **Symmetry (`symmetry = true` and `symmetry = false`).** Symmetry permutes
  instances *within* each process (`Sym` is the product of per-process
  `Permutations(Runs_p)`), and every shared variable is permutation-invariant
  modulo run-ID renaming (`RunNo` and `View` keep non-fingerprint trace
  variables outside `Fingerprint`). Because the simulation above holds for
  every concrete trace (without symmetry) and preserves the exact set of
  reachable shared states and emitted events, quotienting by per-process
  instance symmetry preserves the exact same reachable shared states and
  events in both $M$ and $M'$.

The processes are merged as the model is built (`compile_collapsed`), so a
model never holds a process per collapsed havoc-only one; the slice
(`check::slices`) asks the same model which processes it keeps, those it runs
as another one included. The state counts change (fewer runs), and so does
the line of the report that says where the states grew; the verdicts, places
and transitions do not. `tests/model.rs` and `compile::havoc_equivalence_tests`
verify both reduced-vs-unreduced equivalence and `everystate == TLC` parity
across `instances = 1, 2` and `symmetry = false, true`, and confirm that
non-equivalent shapes never collapse.

## Havoc subsumption

The collapse above helps only processes that are nothing but havocs. On
large real code havocs sit inside processes that also read and write the
row, and they are 68 to 91% of a model's steps (#137). Each such step
branches over every status and every tracked value, and each run that goes
through M havocs has M more places to be: a real model made 400 to 1,050
next states per state (about 5 in a hand-written one) and did not finish in
20 minutes. So in a model where it is sound, the havocs of the row run as
one step of the model instead of a step of each run that reaches them
(`model::subsume`, `HavocStep`, the action `Havoc` in `tla.rs`):

- no run takes a step at a havoc: it goes past it, as it already could
  when the code there did nothing ("Paths");
- one step, enabled whenever no run holds the row lock or is in an atomic
  step, leaves the row in any status, or absent, with any tracked values,
  committed at once (and `born`, `hist` as a havoc step left them),
  and raises the events a havoc step raised at `*havoc`, a token the report
  reads as every havoc of the row that some run took a step at;
- a process left with no step but reads changes nothing and leaves the
  model; its havocs stay among the step's places (the report notes them).

In a trace, the step is shown as the havoc whose place the event is at
when it is the last step, else as the first havoc of the model: any of them
could take it.

**When** (`model::subsumable`, checked on the built model; any other model
keeps a step per havoc, `tests/model.rs` checks a havoc in a transaction
and one in a loop).
Each havoc must make one choice, the row's new status and values, and meet
nothing a run holds:

- one row, no related row (a havoc there picks a row);
- no lease (a havoc may take it for the run it is in) and no counts or
  outbox (a havoc of a count is reported at once and not followed);
- no havoc in a transaction (it may write through the run's connection,
  which holds the row lock). A havoc outside one meets only the row lock,
  which it waits to be free, and another run's atomic step, in which it
  does not run: the havoc step has the same two guards, and writes the
  committed row too, as such a havoc did. Neither reads or writes key
  locks or locks by id;
- no havoc in a loop: the walk past it may come back to the loop's head,
  which a walk does not enter twice ("an iteration that comes back to the
  head without running a statement did nothing"), so the iteration the
  havoc was in, and what its tests narrow or hear, would be lost;
- what follows a havoc in its step reads nothing shared: no provider's word
  (an honest answer depends on what the provider did by then) and no
  transaction end after it. Tests, throws and inputs read only the run's
  own record.

**Every behaviour of the code is still in the model.** Write M for the
model with a step per havoc and M' for this one. A havoc step of M, at
havoc X, reads only shared variables (its guards: the row lock is free, no
atomic step runs) and the run's place, and writes the row and its
committed copy, `born`, `hist`, the run's place and its `known`. Take a behaviour of M
and a run in it that stops before X (a step S1 that runs statement P and
the path m1 to X) and later takes a havoc step S2 there (X, then the path
m2 to the next stop B). M has the step S' from P along m1, past X, along
m2 to B: the walk past a havoc and the steps after it are the same paths
(outside a loop; inside one, the walk past X stops at the loop's head,
which is why the condition leaves loops out).
In M', the run takes S' when M took S1, and the havoc step with the same
choice when M took S2. S' changes what S1 changed and raises the same
events (those of P, and a user promise's, on the same change). m2, taken
earlier, reads only the run's own record, which nothing changes between S1
and S2 but S2's havoc, and that changes only `known`; inputs chosen in m2
come from the same sets. The havoc step is enabled whenever S2 was and
makes the same change, with the same events at X (and at every other
havoc). `known` is never widened to every status in M', so it is a subset
of M's at every later write: every stale write M reports, M' reports. A
step of M that stays at X (a havoc may run again) is one havoc step of M'.
So every state of the row M reaches, M' reaches, with every event, at the
same place, with the same from and to. A process M' drops has only reads
left, none in an atomic step: a read changes no shared variable, raises
no event and takes no lock (a commit or rollback of a transaction that
only read changes nothing either).

**What it adds** (where M' may report what M does not; the contract allows
more behaviours, never fewer). The havoc step may run at a moment no run is
at a havoc, even before any could reach one (before a create, or before a
test that guards the havoc holds), and its events
are raised at every havoc, also one whose run could not be there then, or
ever (code past a test that never holds). And a run that read the row and
then went through a havoc still acts on what it read, where M forgot it:
M already reports such a write as stale through the path that goes past
the havoc whenever another run can change the row in between, which
another run of the havoc's own process does. A havoc no run can reach
still makes every status reachable and left, so `no-dead-state` may hold
where M found a dead state. On the corpus nothing changes: every report of
the 86 twins is identical before and after (timings aside).

**What it saves.** The states of a run no longer count the havocs it goes
through, and each state has one step that branches over the row's values
instead of one per run at a havoc. `tests/model.rs` builds a process that
reads the row, goes through M havocs under tests the model cannot read and
writes it: with a step per havoc it had 207 states with M = 2 and 1,071
with M = 6; now the same number for both.

## Local CFG reductions, stateless processes, and single active run under havoc

Entry points that wrap database work in `try/catch` (#113) multiply states in
four ways: dead post-outcome branches on `if (!row) return` reads, unobserved
existence-only reads and duplicated catch PCs, `known` staying live into catch
blocks whose write filter is already covered, and the Cartesian product
(with a `2^M` symmetry group) across `M` entry points on the same entity.
`model::reduce` and `tla.rs` apply six sound reductions during `check`
(leaving `conform` untouched except for the exact dead-branch pruning):

1. **Empty `known` narrowings and statically unsatisfiable post-outcome
   branches** (`graph.rs::narrows`, `reduce::prune_impossible_steps`).
   When a branch's `narrows` produces an empty status set for `field` and
   `kleene(cond, {field: s}) == Some(!value)` for every `s \in States` (all
   other fields unknown), `can_be(cond, value)` is `FALSE` whenever `l.field
   \in States`, so `IF l.field \in {"other", "none"} THEN l.known ELSE
   l.known \cap {}` is identically `l.known` and the narrowing is omitted.
   Likewise, when a step's `Micro::Run` assigns a known domain to `field`
   (`filter` on non-rewritten `Read`/`ReadMany` `Hit`, `to`/`filter` on
   non-bulk/non-rewritten `Write` `Hit`, `NO_ROW` on non-bulk/non-rewritten
   `Miss`, `PRESENT` on `Claim` `Hit`) and a subsequent `Micro::Branch` in the
   same step evaluates via `kleene` to `Some(!value)` for every value in that
   domain, the action's TLA+ guard is identically `FALSE` and the step is
   dropped.
   *Soundness:* both remove zero reachable transitions (exact equivalence).
2. **Exact `known` resets** (`reduce::tighten_known_resets`).
   On built-in status models, a backward pass computes `needed_known[u]`, the
   union of `filter` statuses of every `Write` reachable from PC `u` before
   `known` is overwritten by a `Write` hit or `Havoc`. A forward pass computes
   a lower bound on `l.known` at entry to each PC and at the end of each
   action `a: from -> Some(v)`. When `needed_known[v] \subseteq known_after`,
   every status `v1 \in filter` that any future write can match before `known`
   is overwritten already belongs to `known_after`, so for any subsequent
   narrowing `N`, `v1 \in (known_after \cap N) \iff v1 \in (States \cap N)`.
   Resetting `known` to `States` on `a` (and dropping the `known` field from
   the process when no remaining `Write` hit can ever see `known # States`)
   preserves every `no-stale-transition` event identically. When a try write
   sets a status that does not cover the catch write's filter (for example
   `DONE` before a catch filtering on `ACTIVE`, or an unguarded catch as in
   corpus case 99), `needed_known[v]` is not a subset of `known_after`, so
   `known` stays live and the stale transition is reported.
3. **Unobserved non-narrowing read bypass** (`reduce::bypass_unobserved_reads`).
   An outside-transaction, non-atomic, non-throwing, non-exact, full-status
   `StmtKind::Read` on the tracked row (`nums` and `matches` empty, `field`
   dead at `to`, no `known` narrowing, no `Choose`/`Hear`/`IterStart`/`TxEnd`/
   `Pause`, and branches whose leaves are only `Opaque`/`Status`/`Matched`
   testing at most `field` without rejecting any value in the read's
   post-outcome domain) changes no shared variable,
   raises no event, takes no lock, and writes no live field. Bypassing it
   (promoting its target's actions to `idle` when `from = None`, or folding
   its continuations into incoming edges when `from = Some(u)`) preserves
   every behaviour of `M`: any trace of `M` that executes the read is
   simulated in `M'` by skipping that silent step. To avoid false alarms:
   - bypassing a `Miss` edge into a non-idle target requires either
     `!read.needs_born` or every statement reachable from the target also
     carrying `needs_born` (since `needs_born` guards `Miss` as well as `Hit`),
   - bypassing a `Hit` edge requires either a bypassable `Miss` to the same
     target (requiring `!needs_born || required_slot.is_none()` on multi-row
     models) or every statement reachable from the target being either a pure
     `idle -> idle` stutter (with no `PCond::Elapsed`) or on the tracked row,
     requiring existence (`Write`/`Read`/`LockRow` without `Outcome::Other`
     or absent-only `Outcome::Miss` into a non-idle continuation), and
     dominating the read's `needs_born` and `needs_set` guards; then whenever
     `M'` hits a reachable statement, `M` could run the read immediately before
     it.
   - **Dominated lock-free `in_tx` idle read bypass and read/lock-only process
     elimination (#93).** For a lock-free `StmtKind::Read` from `idle` inside a
     transaction (`stmt.in_tx`), with dead `field`, no `nums`, no `known`
     narrowing, no `Choose`/`Hear`/`IterStart`/`TxEnd`/`Pause`, and (on
     `decimal` models) empty `matches` and no `PCond::Cmp` on `field` (so
     Decimal.js and Postgres `NaN` semantics are never conflated), the read may
     still carry status/integer filter constraints (`Read.matches` or
     post-read `PCond::Status`/`PCond::Cmp` on `field`) and pure pre-read input
     guards (`pre`). Bypassing it is sound whenever every non-stutter target
     statement dominates those status, integer (`cmp_implied_by`), `slot`,
     `needs_born`, and `needs_set` constraints, with pure input guards
     prepended verbatim to each promoted action. Guarded `idle` read bypass is
     restricted to `stmt.in_tx` reads (keeping outside-transaction guarded
     reads unbypassed while folding read-then-guarded-write transactions into
     single-step transactions). In addition, any non-lease process with no
     `atomic` statements whose remaining statements are all `Read`,
     `ReadMany`, or `LockRow` (no `Write`, `Create`, `Havoc`, `Claim`, `Call`,
     `Msg`, or `Count` effects) modifies no shared state and raises no event;
     `drop_read_only_proc` clears its actions (keeping the `Proc` shell for
     `kept(model)`), and `compile.rs` computes `marks_or_msgs`, `has_tx`,
     `has_atomic`, `has_born`, and `set_later` from statements referenced by
     live actions (`live_stmts`, while `starts_absent` still scans all
     statements).
4. **Bisimilar PC merging, idle-subsumed PC collapse, and single-step
   transaction folding** (`reduce::merge_bisimilar_pcs`,
   `reduce::collapse_idle_subsumed`, `reduce::all_txs_single_step`).
   - Partition refinement merges non-idle PCs within a process that have
     identical outgoing `(stmt, micro, target_class, resets)` sets (strong
     bisimulation: identical events, locations, and traces).
   - When the model has no lease (`!has_lease`), a non-idle PC `n` that no
     incoming action enters with an open transaction and whose outgoing
     actions all exist verbatim from `idle` is *idle-subsumed*: any incoming
     edge resetting every local field to its idle default redirects to `idle`.
     Every behaviour of `M` is preserved because a run at `n` holds no lock,
     transaction, lease, or non-default local field and `idle` offers every
     action `n` offered. Pure `idle -> idle` `Outcome::Miss` stutters (which
     modify no shared variable and raise no event) are dropped.
   - When every transaction in the model finishes in one step (`!leaves_tx_open`,
     no `Commit`/`Pause`/pending child/message/claim/delta, and no
     `Write`/`Create`/`Havoc` hit rolling back in the same step), `rowLock =
     NONE` and `committed = status` hold at every state boundary, so
     transaction state variables are omitted while `stmt.in_tx` and
     `Micro::TxEnd` remain for trace formatting.
5. **Stateless processes** (`Proc::is_stateless`, `tla.rs`).
   When a model has no lease and every action of a process starts and ends
   `idle` without leaving a transaction open (or it has no actions left after
   reduction), its process variable is
   invariantly `[i \in Runs_i |-> Idle_i]` and no shared lock/ownership ever
   names `<<pid, k>>`. Its guard, shared updates, and events are independent
   of `k`. Omitting `p{pid}` from `VARIABLES`/`Fingerprint`, omitting
   `Runs{pid}` from `Sym`, and emitting parameterless actions (`me == <<pid,
   1>>`) in the process's original `Next` position is an exact 1-to-1
   isomorphism of the reachable state graph.
6. **Single active run under subsumed havoc** (`Model::single_active_run`,
   `Model::single_active`, `compile.rs`, `tla.rs`, `report.rs`).
   When a model has a subsumed `Havoc` step (`havoc.is_some()`, which already
   requires one row, no lease, no parent row, and no counters/outbox/marks),
   no providers (`providers.is_empty()`), no rewritten writes
   (`!has_rewritten`), and empty `set_later`, every shared-state change that
   another process or another concurrent run could make while `rowLock = NONE
   /\ atomic = NONE` is already subsumed by `Havoc`, and `Havoc` reaches every
   `(status, nums, born)` tuple in `Values` and every `ReachEv`/`Exit` (or
   unlocked `Always`/`Step`) event on its own. For any trace of the full model
   `M` raising an event in step `e_n` of run `(P_i, k)`, keeping only that
   single run's steps `a_1..a_r = e_n` and replacing every interleaving of
   other runs between steps where `(P_i, k)` holds neither `rowLock` nor
   `atomic` by `Havoc` steps produces a valid trace of `M'` raising the exact
   same event at the exact same place with the exact same `(from, to)`.
   Conversely, every trace of `M'` is a trace of `M` where all other runs stay
   idle. Encoding this in one TLA+ module with a single `active` variable (`0`
   when all stateful processes are idle, `pid` while `p{pid}` is active;
   `Havoc` leaves `active` unchanged and runs freely whenever `rowLock = NONE
   /\ atomic = NONE`) reduces the state space from `O(\prod L_i)` to
   `O(\sum L_i)` and eliminates `SYMMETRY Sym` with exact event parity on both
   `everystate` and TLC. Since #93 this applies to both built-in status models
   and user promises whenever `model.follow == model.values`
   (`Model::single_active()`): during CEGAR refinement, widening `follow`
   beyond `values` automatically disables `single_active()` so values in
   `Followed \ Values` that `Havoc` does not pick from are still explored under
   full multi-run concurrency.
7. **Row-locked transaction prefix merging** (`reduce::merge_row_locked_steps`,
   #93).
   When a model has one row, no parent row, no lease, no counters, no
   providers, and no rewritten operations (`can_merge_locked`), a non-atomic
   transaction prefix starting at `idle` that acquires `rowLock = me` via a
   non-mutating `LockRow` (`Outcome::Hit`, no `Write`/`Create`/`Havoc`, no
   `TxEnd`/`Pause`, no `known` narrowing, no `PCond::Elapsed`) freezes every
   shared variable (`status`, `nums`, `rowLock`) that any other process could
   change until the transaction ends; lock-free reads or misses by other runs
   modify no shared state and raise no events. Therefore, when every incoming
   edge to an intermediate PC `u` is such a row-locking prefix and the
   product of prefix and continuation actions stays within `MAX_PRODUCT = 16`,
   each prefix is fused with each mergeable continuation (`Read`, `ReadMany`,
   `Write`, `LockRow`, non-`Pause`) into a single multi-`Micro::Run` action
   (preserving read-before-write local-field dependencies and `known` resets,
   executing each `Micro::Run` sequentially in `tla.rs`, and attributing the
   step in `report.rs` to the final `Micro::Run`). Any transaction whose
   remaining steps now finish in one action is then folded by
   `all_txs_single_step`, eliminating `rowLock` and `committed` completely.
   *Soundness:* every interleaving of other processes between the lock prefix
   and the merged continuation can only take stutter steps (unlocked reads or
   misses), so moving them before the prefix or after the continuation yields
   the exact same reachable events, verdicts, and traces on `everystate` and
   TLC.

`tests/catch_reduction.rs` and `tests/state_space_reduction.rs` test every
reduction and its soundness guards on hand-written IR and generated projects
across `everystate` and TLC, with each reduction backed by a compiling mutation
proof.

## Write summaries

`void this.notifications.orderChanged(id)` in a hook queued to run after a
commit starts work nobody waits for (#125). Following that work statement by
statement pulls whole subsystems into the slice, and a havoc of every
entity breaks every promise of the project. So the IR gives it a write
summary ([ir.md](ir.md#what-changed-from-v15-and-why)): one `havoc` per
entity the work may change, with `fields` when it only updates rows that
exist, naming the tracked fields it may set (none, when it writes nothing
the IR holds).

**In the model** (`resolve_summaries`). Before the model of an entity or a
promise is built, each summary becomes a plain `havoc` of its entity when
one of its fields is one the model may read, and is left out otherwise.
The fields a model may read: of the promise's own entity, its relations,
`set_later` and time fields, and the status for the built-in promises; for
a user promise, the fields it names and those a filter of a write it
depends on brings in (`promise_fields`), and the status when it counts or
rewrites related rows; every field for a lease. Of any other entity, every
field the IR lists. A summary of a lease's own row, or of an outbox a
consumer is fed by, is always read, even one that names no field: a fenced
lease asks every write of its row (the extractor keeps such a write even
when it sets nothing tracked), and a write of a text field the IR does not
track may make an outbox row match a consumer's filter. A summary of an
entity not in the slice's IR is a havoc, as before. `transition-is-guarded`, which reads the IR, takes only
a summary that names the status (or has no `fields`) as a status write.

**Why it keeps every behaviour.** Two parts, the summary and its use.

- *The summary covers what the work can do.* It is computed once per method,
  by running the method with every argument an unknown value, on a stack of
  its own, outside every transaction. The extractor follows an unknown
  value as it follows a process input, as any value: a test on it is
  opaque (both ways), a write built from it writes any value or is a
  havoc. A call's real arguments are some of those values, so each
  statement the call can run has an operation in that run, and the
  summary is the union of what those operations change: a `write` its
  status (when it sets one), the tracked fields in its `set` (the
  extractor puts every tracked field a write changes there) and its
  `sets`; a `create`, a `delete` or anything the extractor does not follow
  is a havoc of the whole entity; a `claim` or a counted `call` is a havoc
  of every entity, as the `void` was before. Reads, provider asks and
  throws change nothing, and a lock left out only adds interleavings. The
  rule is used only where that holds. An argument may still choose the
  code that runs (a handler picked from a table, a class or callback
  picked by a test on it), which the extractor, with the argument any
  value, loses track of: so a call or `new` the extractor does not follow
  in the run, whose callee comes from the method's own values (a
  parameter, a local, `this`, a computed key, the result of a call)
  rather than a global or a module's binding, makes the summary anything,
  as the `void` was before (the ambient wrapper's own body, whose shape
  is checked, is not such a call). The summary stands for a call only for
  a class method (it reads no
  caller's locals, so its own stack runs the same body), unbound, on an
  instance whose dependencies come from the constructor's types (the same
  at every call), with arguments that are plain data (strings, numbers,
  booleans, values of inputs and reads, and objects and arrays of them:
  no function, instance or class, which a run with unknown arguments
  would not call), and outside
  every transaction (an ambient client would send the work into the
  caller's open transaction). A method that starts another with `void`
  takes that one's summary; methods that start each other need one pass,
  because with unknown arguments a method started again runs the same
  body, so its writes are already the summary's; a method computed while
  another was still open lacks that one's writes and is not kept.
- *Leaving out a summary the model does not read loses nothing.* What it
  stands for changes, on rows that exist, only fields the model holds no
  variable for: no status, number, relation, `set_later` field or time
  field it tracks, of any entity it holds; no row is created or deleted, so
  `born`, counts and messages do not move; no lock is taken. A step of the
  code that does only that leaves every variable of the model as it was:
  in the model it is a stutter, and the rest of the behaviour is one of
  the model without it. A summary the model does read is a havoc of the
  entity, which covers any change of it.

The timing is what it was: a summary the model reads is a havoc at the
`void`, and when the work runs relative to the steps after it is not
followed, which the report lists as not covered. A summary that names no
tracked field adds no `uncovered` entry: nothing the model reads is left
out. `tests/model.rs` checks both directions on hand-written IR (a summary
of the status breaks `terminal-is-final` where it is, one of an untracked
field holds; one of one tracked field leaves a promise on another field
alone), and `tests/summaries.rs` what the extractor makes of each shape;
each was seen failing with the rule mutated. Corpus case
`125-order-after-commit-notify` is the shape from real code: hooks that
start the customer's message with `void`, a retry that starts the delivery
again from its own hook, writes of models no promise reads. Its fixed twin
was violated before at the hook and holds now.

## Loops

A `for_each` runs its body any number of times. When it walks a `read_many` of
the entity, the tracked row is its element in at most one iteration (a list
holds a row once), and only if the `read_many` found it, with the status it
had then. Iterations that run no statement on the entity are left out: an
iteration that comes back to the loop without one did nothing. Leaving a loop
is not coming back to it: an enclosing loop may start a new iteration (after
committing a transaction, say) and enter the inner loop again.

## The promises

A *transition* is a write that changes the status of an existing row. The
model decides when a write lands (`docs/ir.md`, "Operations") and checks the
promises at that step, on the status the writer sees.

- **`terminal-is-final`**: no transition leaves a terminal status.
- **`no-stale-transition`**: every run keeps `known`, the statuses the
  conditions it tested allow for the tracked row. Taking a branch narrows it
  (for each read of the tracked row in the condition: the statuses that read
  could have had for the branch to be taken, with opaque parts free; a read
  that found no row narrows nothing); so does
  a `findFirstOrThrow` with a status filter, and the filter of the
  `read_many` a loop element came from. A transition is stale when the status
  it overwrites is not in `known`. A run's own write sets `known` to what it
  wrote: from then on it is right to assume that status, and wrong if someone
  changed it.
- **`follows-transition-table`**: every transition is in every
  `*_PREDECESSORS` table of the entity.
- **`no-dead-state`**: every status is reached by some step, and every
  non-terminal status has a transition out. Unlike the others, this asks
  whether something *can* happen, so a model with more behaviours than the
  code can say "holds" when the code has a dead state (case 04 has a known
  one). A violation is always real for the model; a pass is not a proof.
- **`transition-is-guarded`** is decided on the IR, write by write: the
  write's `where` constrains the status, or the write runs in a transaction
  that took a lock on its row (or a lock with a constant key) before a read
  of that row whose status the code tested on the way.

## User promises

A promise from `anabasis.promises.ts` says what must hold for every row of an
entity at every moment (`p.stock >= 0`, `w.status !== 'CLOSED' ||
w.balance === 0`). Each one is checked on a model of its own, built by the
rules above with these changes.

- **The slice.** The model keeps a process only when it has a statement that
  writes a field the promise names, creates the row or runs code the
  extractor cannot follow (`havoc`). A process that only reads, or writes
  other fields, changes nothing the promise is about; leaving it out drops
  its locks, which only adds interleavings. Inside a kept process, a write
  that touches no field the promise names is left out too. When the promise
  does not name the status, the status is left out: the row is present or
  absent, and filters on the status are dropped (they only match more rows).
  The report gives the slice: its processes, its statements, which processes
  it grew through, and how many it left out.
- **Enum fields.** An enum field the promise names (a ledger line's `type`)
  is held as the position of its value in the enum, an integer like the
  others: creates set it, a test or a filter compares it with a value, and
  the report prints the value's name. The range always covers every
  position. Code the extractor cannot follow may set it to any integer in
  the range, a position of no value included, which only adds behaviours.
- **Values.** Each field the promise names is an exact integer, in a range
  declared in `anabasis.toml` (`[check] values = [-2, 2]` by default), with a
  committed copy as for the status. An input (`qty`, `body.amount`) takes any
  value in the range when its run starts and keeps it for the run; one
  rooted at an element of a list the model does not hold takes a new value
  every iteration. A value of the IR that is `"?"` is any value in the range.
  A comparison (`cmp`) is evaluated on these values; one on a field of a read
  that found no row is false, one on a read of a row that may not be the
  tracked one is opaque.
- **Decimals.** A promise over a `Decimal` field (`w.balance.gte(0)`)
  counts in units of the column: a `Decimal(19, 4)` value is an integer
  number of `0.0001`, which Postgres adds and subtracts exactly, so every
  rule above applies unchanged, the range included (it counts units). Every
  literal is converted to units: `0.5` is 5000. Sums and differences
  (`.plus`, `.minus`) are computed exactly. A promise names fields of
  one scale (an `Int` counts as 0), so its model has one unit; a literal of
  the promise that is not a whole number of it is an error at its
  file:line, and one in the code (`0.00001`) cannot be held: a test on it
  goes both ways, a value made from it is any value, and a note names it.
  Values are whole units: an input with more places than the column is
  rounded by Postgres when written, while a test in the code sees it
  unrounded, and the model does not follow that. The finest unit is
  `0.000001`: a column that keeps more places (Prisma's default
  `Decimal(65, 30)`) is counted in millionths, so real amounts stay within
  TLC's 32-bit integers, and finer values are the same bound. A `numeric`
  with no scale (`@db.Decimal` with no arguments) keeps every place, and a
  promise naming one is an error. A model holds at most 10^9 units (TLC
  computes with 32-bit integers): a literal past that in the code is any
  value, named in a note; in a promise it is an error; in a trace the
  statement cannot be told. Every report of such a model says so.
- **NaN.** A Decimal may be NaN (`new Prisma.Decimal('NaN')`), and
  Postgres stores it. In a decimal model every number may be NaN: every
  Decimal.js comparison with it is false (`.eq` included, so `.isFinite()`
  is `x = x`), a sum with it is NaN, and a write's filter compares it as
  Postgres does (NaN equals NaN and is greater than every number). Without
  this, case 27's fixed twin would pass while `withdraw(id, 'NaN')` leaves
  a NaN balance; its twins test `isFinite` for that reason. `<` and `===`
  on a Decimal.js object compare its text or its reference, never its
  number, so such a test is opaque. In a project that tracks no decimal
  field, the models have no NaN, so every Decimal.js test is opaque; in
  one that does, every promise's model has NaN, an `Int` promise's
  included. Infinity is not in the model: Postgres refuses to store it in
  a column with a scale, so it only reaches tests and sums that write
  nothing (`amt.minus(amt)` is NaN, not 0), which the model does not
  follow. Sign only was not enough: after `balance.lt(amount)` and
  `{ decrement: amount }`, positive minus positive can have any sign, so
  the fixed twin of case 27 would be a false alarm.
- **Writes.** A write's `match` is tested on the row as the writer finds it
  (once it may take the row's lock: Postgres tests the filter again on the
  row it then finds), and its `add`, `sub` and `set` apply to that row. A
  write that does not match may also find nothing, as before.
- **When the promise is checked.** On the committed row, after every step: a
  write inside a transaction counts when the transaction commits, so a
  transaction that writes, tests and rolls back is not a violation. A step
  that takes the committed row from keeping the promise to breaking it is a
  violation at the step's statement (for a commit folded into the last
  statement, that statement). A promise holds on an absent row. A row nothing
  creates starts with any status and values that keep it.
- **The range.** The declared range is widened to every integer literal of
  the model and its promise, and one past it (a test `qty < 5` needs 5, a
  promise `units > 2` needs 3), as long as it stays at most 32 wide (or the
  declared width plus 4, when that is more); a literal it cannot cover with
  a value on each side is named in a note. A step whose new value leaves the
  range is reported once as a note, and its state is not explored further,
  after the promise has been checked on the exact value: on the committed
  row, and, when the value is uncommitted, on the row as the transaction
  leaves it (the run cannot be followed to its commit, which may keep it). A pass is a
  pass within the range, as it is within the instance bound. When no row in
  the range keeps the promise, the model has no state: that is an error, not
  a pass. A violation that only such an uncommitted value raised is refined
  (below); the refined verdict replaces it only when the refined model
  stops nowhere.
- **Code the extractor cannot follow** sets any status and any values.
- **Filters that decide what the promise sees.** An `Int` field the promise
  does not name joins its model when the filter (`match`) of a write that
  changes something the promise sees tests it (the status, when the promise
  names it, or a field the model tracks), with the writes of that field,
  until the set closes. Left out, the filter would only match more rows,
  and the model would show changes the code cannot make: in case 35 the
  fixed retry asks `cancellations: 0`, and without the field a cancelled job
  could be retried. A test in an `if` on such a field still stays opaque.
  Such a field is often a counter (an optimistic-lock `version`) and may
  leave the range, where the model stops following a run: then the
  promise is checked again without the fields only filters brought in, as
  if those filters were not there, and the report says so. Only `Int`
  fields join this way: an enum field no promise names that a write's
  filter tests (`where: { kind: DEBIT }`) stays out, and its filter only
  matches more rows (a possible false alarm, never a missed violation).

### Steps and history

A `step` promise (`step<Job>(name, (before, after) => ...)`) is checked
on every step that changes what its model holds of the committed row:
`before` is the committed row before the step, `after` the committed row
after it, so a transaction is one step, at its commit. Creating the row is
not a step, nor is a step after which the row does not exist. A step that
breaks it is a violation at the step's statement.

A step that changes only fields the model does not hold (another field, or
one nothing tracks) is not in the model: its writes are left out of the
slice, or out of the IR. So a step promise must hold whenever `before` and
`after` are the same row, and the promises file refuses one that may not
(`after.version > before.version`, `before.status !== DONE`), at its line.
The test reads each comparison and each `ever` as an independent truth
value, so it may refuse a promise that does hold (`x > 0 || x <= 0`), never
accept one that does not.

`ever(row, (r) => e)` holds when `e` held on the committed row at some moment since
the row was created, up to the moment the enclosing expression is about: now
in a `promise`, `before` in a `step`. An `ever` inside another is about the
moments up to the one the outer looks at. The model adds one boolean per
`ever` of the promise, per row, in `hist`, and only in that promise's model:

- after every step, `hist` is updated with the committed row the step leaves,
  inner `ever`s first, so an outer one reads them at the same moment;
- a row the code creates starts with every `ever` false; a row nothing
  creates (or, in `conform`, one the test made) starts with any history that
  agrees with it, since its past is unknown;
- code the extractor cannot follow names no row, so it can run again from
  any state: whatever rows it could pass through in one step, it passes
  through in several, each one a moment of the history. No rule of its own
  is needed (one was tried, and no model told it apart);
- a row that stops existing keeps its history if it is made again. Today
  only code the extractor cannot follow removes a row, and that code can
  run from any state, the first one included, where the history is empty:
  whatever it would do to a fresh row it does there, so the verdicts are
  the same (the place a finding is reported may differ). When a `delete`
  operation enters the IR, the history must start again at the create
  that follows it;
- a write and its rollback, or two writes in one transaction, are not
  moments: only committed rows are, as for every user promise. A status a
  transaction writes and overwrites before it commits was never stored.

`known` and the built-in events (`reach`, `exit`, stale and terminal
transitions) are not in these models; their events are `promise` and
`bound`.

## Several rows

A promise with two parameters (`(a, b) => a.seatId !== b.seatId || ...`)
must hold for every two different rows of its entity, so one tracked row
cannot show it broken. Its model holds `[check] rows` rows of the entity
(2 by default, at most 4), built by the rules above with these changes.
Every other model keeps one row.

- **Rows are slots.** The row variables (`status`, `committed`, `rowLock`,
  the record of tracked fields, `born`) are functions over the slots
  `row1..rowN`, model values. A run still decides, for each row it names,
  whether that row is one of the model's (the variants of a process); when
  it is, which slot it is is a field of the run's local record, chosen when
  the run starts (an iteration, for a name new in each one). A name chosen
  afresh at a statement picks its slot there. Two names of one run may pick
  the same slot: then they are the same row. A create makes any absent slot,
  or another row; a row that is none of the slots is any row of the
  unbounded rest.
- **Relations are ids.** The relations a promise compares and the ones an
  exact read filters on are tracked fields of each row, valued in `Ids`, N
  model values (`id1..idN`): N rows of each other entity. An input used as
  an id takes any of them when its run starts.
- **A relation read through another entity's row.** `seat.showId`, where
  `seat` is a read of a Seat by id, is the same id every time the same seat
  is read, as long as nothing writes `Seat.showId` (no write sets it, no
  code the extractor cannot follow touches Seat): a function from seat ids
  to show ids, any function, fixed for the behaviour (`rf`). When something
  may write it, each read gives any id.
- **Exact reads.** A read of no unique field whose whole filter is in the
  IR (`exact`: the status and the relations or numbers it compares, every
  one of them kept) finds nothing only when no row of the model matches it
  as the reader sees them (committed, or its own transaction's). When its
  row is not one of the model's, it found a row of the unbounded rest
  (`found`: matched, with a status and values nobody knows) or nothing. A
  read that is not exact may still miss, as before. A read with `skip`,
  `cursor` or `take` is not exact (it may skip the one row that matches),
  and neither is one inside a transaction at `repeatable_read`, `snapshot`
  or an unknown level: its snapshot, taken at the transaction's first
  statement, misses a row another transaction committed later, even
  behind a lock.
- **Locks on another entity's row.** A row lock on another entity's row by
  its id (`FOR UPDATE` on the show, by `seat.showId`) is a lock on that id
  (`vlk`), held until the transaction ends. When the id comes from a
  required relation, the row exists (the foreign key says so) and the lock
  is always taken; otherwise (an optional relation may be null, an input
  may name no row) it may find no row and lock nothing. Outside a
  transaction it holds nothing, and the model does not make it wait or
  throw there either, which only adds interleavings. With one row, such a
  lock is still left out.
- **What changes a relation.** A write that sets the foreign key, or the
  relation field (`seat: { connect: { id } }`, whose id it sets;
  `disconnect` or anything else there sets an unknown id), the `update`
  part of an `upsert`, a raw `UPDATE` of the table (any id), and, from the
  side without the key, `connect` or `disconnect` (`seats: { connect }`,
  which changes the other rows: code the extractor cannot follow there).
- **Providers.** A provider acts once per row; the model of several rows
  keeps no provider state, so what a declared provider says there is any
  value, as if nothing were declared, and a promise over two rows may not
  read one.
- **Keys.** An advisory key naming one row of the entity is a key per slot;
  one naming more rows is left out (only removes exclusion).
- **Writes of no one row** (`updateMany`, raw `UPDATE`) change every slot of
  some non-empty set, each of which matches, in one step.
- **The promise** is `\A x, y \in Slots : x # y => Holds2(...)` on the
  committed rows, checked after every step as before.

A pass holds within the row bound, as it does within the instance bound and
the range of values: N rows of the promise's entity related among
themselves, and N rows of each other entity.

### Symmetry

The runs of a process are interchangeable: a model starts every run idle,
and no action names one. So are the slots and the ids of a model of several
rows. `[check] symmetry` (on by default) declares them so (`SYMMETRY`, the
permutations of each process's runs, of the slots and of the ids, all at
once), and the checker keeps one state per permutation (the variables
outside the fingerprint hold text, so they never split one:
[Running the checker](#running-the-checker)). No event and no
constant names a run, a slot or an id, so every event a permuted state has,
the original has too. everystate and TLC give the same verdicts and the same
state counts with it (`tests/model.rs`, and the corpus suite runs with it).
`conform` turns it off: a trace names its runs.

Case `28-booking-seats` (the fixed twin, where the whole state space is
explored), 2 concurrent runs of each process, everystate:

| Rows | Without symmetry | With symmetry | Factor |
|---|---|---|---|
| 2 | 4,548 states | 689 states | 6.6 |
| 3 | 1,060,410 states (114 s) | 20,352 states (11.6 s) | 52.1 |

Case `30-job-batch-complete` (#40) does not land on this model: its
promises count related rows, and their models hold one Batch row and
numbers for its jobs ([Related rows](#related-rows)), so no row bound
applies. Symmetry still applies to the runs; its fixed twin, everystate:

| Promise | Without symmetry | With symmetry | Factor |
|---|---|---|---|
| `completed-batch-has-only-done-jobs` | 364 states | 157 states | 2.3 |
| `failed-batch-has-a-failed-job` | 276 states | 127 states | 2.2 |

### Where the states grew

Every model's report gives its row bound, the concurrent runs of each
process, whether symmetry was on, and for each process the local states one
of its runs can be in (its statement nodes times the values of each field of
its local record), largest first: the factor each run of that process
multiplies the states by. It is read from the model, not from the run, so it
costs nothing and is the same on both checkers.

## Related rows

A promise over one row may filter, total and test the rows of another
model tied to it (`rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind
=== EntryKind.REVERSAL).count() <= 1`, `.sum((e) => e.amount)`; `every` and
`some` are counts compared with 0). A promise whose only such terms are
plain counts (no filter) is checked with the counts of #45 ([Outbox
causality and calls as events](#outbox-causality-and-calls-as-events)); one
with a filter, a sum, `every` or `some` is checked as below, all its terms
included, and may not also count calls. Its model does not hold the related
rows: it holds one row of the promise's entity, as every model of one row
does, and per term a number on that row, how many related rows pass the
term's filter or the total of its field over them. The IR is rewritten into
these terms before the model is built (`check/related.rs`):

- **A create of a related row** adds 1 (or the value of the term's field)
  to each number whose filter its status and enum fields pass, on the row
  its foreign key names. A foreign key the IR cannot name may be any row's.
  When the IR cannot tell whether the new row passes a filter, the number
  may grow or not. A new row of the promise's entity starts with every
  number at 0: a foreign key names a row that exists.
- **A write of a related row** that moves it into a filter adds 1; one that
  moves it out takes 1, and only when some row is counted there (the
  database finds the row it moves; a number never counts fewer rows than
  exist), and like any write in the model it may also find no row and
  change nothing, which leaves what it matched opaque.
  The row it acts on is the one its filter's foreign key names, or
  any row. A write the IR cannot tell the effect of (a bulk write, one that
  changes a foreign key, a total whose old value it does not know) makes the
  number any value; one that sets the foreign key acts on any row, not the
  one its filter names. A write that changes no number leaves the model,
  and so does a test of what it matched.
- **A `count` or `aggregate({ _sum })`** whose filter counts exactly the
  rows of one term (its foreign key, then the status and enum filters
  only) reads that term's number from the row its foreign key names. It
  finds nothing only when that row is not there. Any other count, one in a
  transaction whose snapshot may be older than the statement
  (`repeatable_read`, `snapshot`, unknown), or one the extractor could not
  read whole, is a number nobody knows: the tests on it are opaque.
- **Other statements on related rows** stay as statements on an entity the
  model does not hold: a read's values and a count no term stands for are
  any value, chosen again in each iteration of the loop the read is in.
  Locks on related rows are left out. Code the extractor cannot follow on
  them may set any value, a havoc of the promise's row.
- **One key per model.** The terms of one promise over rows of one model
  tie them by one foreign key (`transfer.fromId` and `transfer.toId` in one
  promise is an error at its line): the numbers live on the row that key
  names.

Two things differ from a write of the promise's row, and both come from
the database locking the related row and not the promise's row:

- **No lock.** A rewritten write neither waits for nor takes the promise
  row's lock, so another run may write the row (shut a box) between a
  related row's create and its commit. (Postgres takes a key-share lock on
  the parent for a child's insert; it blocks only `FOR UPDATE` on the
  parent. Leaving it out only removes waiting.)
- **Pending changes.** In a transaction, what a run adds to a number is the
  run's own until it commits (a local field of the run), added to the row
  at the commit and forgotten at a rollback; a count in the same transaction
  sees it, others do not. Two transactions may hold pending changes of the
  same number at once, so such a transaction commits in a step of its own,
  after its last statement: folding the commit into that statement, as the
  model does when the row's lock keeps others out, would hide two runs that
  both count before either commits. A take inside a transaction would need
  the related row's lock to stay correct while pending: it is code the
  extractor cannot follow, a havoc of the promise's row.

The status of the promise's row stays in such a model even when the promise
does not name it: which related rows the code creates often depends on it
(a reversal only for the delivery that moved the payment out of PENDING).
The numbers are integers in the range, as other fields are, widened to the
promise's literals, and a number past it stops the run as a value does.

`conform` lists these promises as not checked: a trace shows related rows
one by one, and pairing them up into the numbers is work of its own.

A pass holds within the instance bound and the range of values, as for any
promise. No row bound applies: the model counts related rows, it does not
hold them, and a count is only bounded by the range.

### Unique keys

A unique key of the related rows (#41) is in the model when it is their
foreign key alone (`@@unique([refundId])` or `refundId String @unique` on
Credit): then a promise row has at most one of them. The model counts all
of them on the promise row, a number like the terms' (every create adds 1,
moves and havocs follow the rules above), and a create of one:

- **finds its key taken** when that count is not 0: a `create` (or a
  `createMany` without `skipDuplicates`) fails there, its run stops and its
  transaction rolls back; a `createMany` with `skipDuplicates` inserts
  nothing and goes on. Either way it adds to no number.
- **sees the committed rows only**: not another run's uncommitted row
  (Postgres makes the create wait, then fail or skip once the other
  commits), and not its own pending ones (Postgres fails a second create of
  the key in the same transaction). Leaving both out only adds behaviours
  (both may land), so keyed creates in one transaction, or in concurrent
  ones, may be a false alarm, never a false pass.

Any other key, a composite one with the foreign key and more fields
included, does not tell the model when it is taken: a create of a row with
such a key may land whenever it runs. A failing create needs nothing more,
since a run that stops at a statement is a run the model already has. A
skip needs nothing more today either: the write standing for a related
create may find no row and add nothing, as every write may, which is the
skipped run (`tests/unique.rs` fails if that stops being so).

Outside related rows, `skipDuplicates` needs nothing in a model of one
row: a create there may already insert nothing and go on (its miss has no
condition), which is the skipped run. An `upsert` is a create that skips
on its own key: the row its `where` finds is updated instead. #45's plain
counts of related rows do not read keys: a create that may skip counts in
all of its counters or in none, and one that fails is a run that stops.

## A related row

A write may filter on a row it relates to by a foreign key (`queue: {
status: ACTIVE }`), and a promise may read one (`j.queue.status`, from
`promise<Job & { queue: Queue }>`). Both read a second row, and Postgres
reads it in a way of its own: an `UPDATE ... WHERE EXISTS (...)` evaluates
the related row at the statement's snapshot, does not lock it, and does not
read it again when it waits for the written row. So the model reads it in a
step of its own, before the write, and only a transaction that already
holds the related row's lock sees it unchanged until it writes.

- **A write of another entity filtering on the tracked row** (case 33: the
  claim of a job asks its queue to be ACTIVE; the promise is on Queue). The
  write itself is not in the model (its row is not the entity's), but a
  read of the tracked row stands at its place, and whether the write
  matched is "the row it saw passed the filter, and then maybe" (its own
  row decides the rest). When the related row a write names is not the
  tracked one, its filter is opaque, as before.
- **The related row in the model** (case 34: the promise is on Job and reads
  its queue's status). The model holds, next to the tracked row, its own
  related row, `par`: a row of the related entity with a status, a
  committed copy, a lock and an existence, and no numbers. The row
  variables become functions over `Rows`, the slots and `par`; symmetry
  permutes the slots only. A statement on the related entity hits `par`
  when the row it names is `par`: a choice per name and run, as for the
  tracked row (a name rooted in a loop, or `"?"`, is chosen at the
  statement). Creates of the related entity make `par` when it is absent;
  code the extractor cannot follow sets it to any status, or none.
- **A filter on `par` in a write of the tracked row**, through the foreign
  key that names `par` (a filter through another relation to the same
  entity is another row's, and left out): a read of `par` before the write,
  and the write matches only if what it saw passes. When
  the foreign key in the same `where` names a row that is not `par`, the
  tracked row (whose related row is `par`) cannot match.
- **The foreign key**: the tracked row is created only while `par` exists
  for the creating transaction (Postgres waits for a related row another
  transaction is creating). The relation is required, and nothing deletes
  rows, so `par` exists as long as the tracked row does.
- **A key that changes**: a write that may set the tracked row's foreign
  key (`data: { queueId }`, `queue: { connect }`, raw SQL), or code the
  extractor cannot follow on the entity, gives `par` any status, or none,
  at that step: the row now relates to another row.
- **A row lock that throws** (`update` of a row it only locks) ends the run
  when it finds no row.
- **Lists of the related row's children**: a `read_many` of the entity
  filtered on `par`'s foreign key alone (`exact`, and a snapshot no older
  than the statement) lists the tracked row exactly when it matches; one
  whose key names another row does not list it; anything else may miss it.
  A test `some` row of the list has a status (`rows.some(...)`,
  `rows.filter(...).length > 0`, `!rows.every(...)`) holds when the tracked
  row is listed with one of them, and is opaque otherwise: the rows the
  model does not hold decide.
- **The promise** reads `par`'s committed status next to the tracked row's:
  `\A x \in Slots : Holds1(hst[x], hv[x], hst[par])`.

A write that changes nothing tracked still takes the lock of the row it
names when nothing else in its `where` can keep it from matching and its
`data` surely sets a column (Prisma sends no `UPDATE` for `{}` or for
values that are all `undefined`): the extractor writes it as a row lock
(case 34's claim stamps the queue first, so that a pause waits for it).
The lock lasts only inside a transaction; outside one, Postgres releases
it when the statement ends, so the claim of case 34 without its
transaction is the write skew again (#162). Without a held lock the claim
and the pause are a write skew (each reads the other's row before the
other commits), and the model finds it (`tests/related.rs`,
`tests/v08_soundness_fixes.rs`).

## Providers and declared assumptions

A payment gateway, a carrier or a queue has no code to read. With nothing
declared, the model treats what it says as it treats any input: a webhook
may carry any payload, any number of times, at any moment, and an answer
to a call is opaque. `anabasis.promises.ts` can declare more (#22):

```ts
const gateway = provider<Payment, 'PAID' | 'FAILED'>('gateway', ['PAID', 'FAILED']);
answers(gateway, GatewayClient.prototype.charge, (paymentId) => ({ id: paymentId }));
callback(gateway, GatewayWebhookController.prototype.handle, (e) => ({ row: { id: e.paymentId }, outcome: e.status }));
assume(gateway, 'honest');
promise<Payment>('no-credit-back-for-a-charged-card', (p) => gateway(p) !== 'PAID' || p.creditReturned === 0);
```

- **What the provider did** (its phantom state) is a variable of the model,
  `did`, one field per provider: nothing yet, then one of its outcomes. The
  provider is an action of its own: once, at any moment, it takes the field
  from nothing to any outcome, and never changes it again. A promise may
  read it, and a user promise is checked after that step too: a provider
  that charges a card whose credit already went back breaks the promise at
  its declaration. A provider is in a model only when the promise reads it
  or a step of the model hears from it honestly about the tracked row;
  otherwise what it says is any value, which needs no state.
- **A callback** (`callback`) is a process whose outcome input is what the
  provider says when the run starts. For the tracked row of an honest
  provider, the run starts only once the provider acted, and the input is
  what it did. It may still run any number of times, late and in any order:
  "may arrive twice" and "out of order" need no declaration.
- **An answer** (`answers`, the `ask` operation) is what the provider says
  when the call returns. For the tracked row of an honest provider it is
  what the provider did, or nothing, or a value that is no outcome (`null`
  on a timeout), at any time: honesty forbids a false outcome, not a value
  that says nothing; a timeout may follow a
  charge, so nothing says nothing about what the provider did, and the
  provider may act between the answer and the next statement. The answer
  is chosen in the step it is folded into; the provider's action touches
  only `did`, which no statement reads, so moving it before that step adds
  no behaviour and loses none.
- **Everything else is any value**: a provider without `assume(p,
  'honest')`, a word about a row that may not be the tracked one (the
  callback names another row, or a row the extractor could not name), and
  a value no link declares. Any value is one of the outcomes, nothing, or
  something else. A test against a string the provider does not declare
  (`=== 'DECLINED'` when it declares PAID and FAILED) is opaque: the model
  cannot tell one undeclared value from another. Each declaration can only take behaviours away, so each
  is an assumption the user states; leaving it out keeps the contract.
- **What the extractor cannot read** of a link (a callback whose row or
  outcome is not a plain parameter, a callback on a method that is no
  entry point) is listed as not covered and stays adversarial. A test of
  what a provider said is a condition only through a link; any other test
  on a string stays opaque.

Corpus case 39 shows the difference: its fixed twin waits for the webhook
when a charge gets no answer and keeps the promise under the honest
gateway; without `assume(gateway, 'honest')` a forged FAILED for a charged
card breaks it, at the same write (`tests/model.rs`).

## Outbox causality and calls as events

A promise may count rows of another model tied to its row by a foreign
key, `rows<Shipment>((s) => s.orderId === o.id).count() <= 1`, or calls to a
function that leaves the process, `calls(GeocoderClient.prototype.geocode,
(c) => c.jobId === j.id && c.attempt === j.attempts) <= 1`; and a consumer
may be declared fed by an outbox, `delivers(Consumer.prototype.handle,
outbox<OutboxMessage>((m) => m.topic === 'order.paid'))` (#45). The model of
such a promise is the model of one row (the promise's), with these
additions.

- **Counts** (`cnt`) hold the committed count of each term, saturating at
  one past the range (`Counts`), which every literal the promise compares
  a count with is inside. A create of a counted row whose foreign key
  names the tracked row (a variant, like any row a run names) needs the
  row to exist; inside a transaction it is counted when the transaction
  commits (the run's own `pend` field), and forgotten when it rolls back.
  A count of calls is a function from the value of the argument the
  promise compares to a count: a call names the tracked row through its
  argument, counts at once, and no rollback undoes it: a transaction
  with a call stops once more before its commit, so others see the call
  with the row as it was committed before. A count is a number of things:
  in a project with `Decimal` fields it and what it is compared with are
  never scaled to the field's units, and `ever` reads the counts of the
  same moment as the row. Two counts of one
  child model by two foreign keys each count a create through their own
  key. Code the extractor cannot follow that touches the counted rows or
  the tracked row, a write that moves a counted row's foreign key, and a
  counted function the extractor loses (handed to code it cannot follow,
  such as a retry helper, or called recursively: it counts as reaching
  model state, like a query) leave the count unknown: the step reports the
  promise as breakable there and is not followed further, rather than
  choosing every count (a count per key would multiply the states by every
  function from keys to counts).
- **The status stays.** A count changes on steps that write no field the
  promise names (a create of another row, a call), so the slice of named
  fields would drop what decides them: a model with a count keeps the
  status, and with it every process that writes it.
- **Messages** (`msg`, `msgBy`): with a consumer fed by an outbox whose
  foreign key names the tracked row, the model holds the messages about
  the row, one slot each, up to the instance bound. A create of an outbox
  row about the tracked row, matching some consumer's filter (its `tags`),
  takes a free slot: pending, owned by its transaction, until it commits
  (sent) or rolls back (free again); outside a transaction it is sent at
  once. With no free slot the step is not followed, and a note names the
  bound: a pass holds within it, as within the instance bound. A sent message stays sent: the broker may hold it after the
  row is deleted, so code the extractor cannot follow may add messages,
  never take one back.
- **Delivery.** A run of a consumer fed by the outbox, in the variant where
  the message's foreign key is the tracked row, starts only once some
  message is sent, and remembers which (`dm`): any of them, any number of
  times, concurrently included. A rolled-back message is never delivered.
  In the variant where it names another row, the run's statements on the
  tracked row leave the model, as for any other row.
- **Markers** (`mark`, `markBy`): a `claim` keyed by the delivered
  message's id, in a run about the tracked row, inserts when the message
  has no marker (held by its transaction until it commits, done after), and
  inserts nothing when it is done or this run's own; another run's
  uncommitted marker makes it wait. Any other claim (another key, a key the
  IR does not name, a message about another row) says nothing: its
  `matched` test is opaque. A marker model the code also deletes, updates
  or writes through raw SQL, or one with a relation (a cascade or a nested
  write may remove a marker the code never names), is not trusted: every
  claim on it says nothing, with a not-covered entry.
- **A free consumer** (no `delivers`, or a parameter the extractor cannot
  name) is modeled as before: any message, any id, any row. On case 37's
  fixed twin that breaks the promise: the marker dedupes a message, and
  only the outbox (one message per paid order) makes the parcel unique
  (`tests/outbox.rs`).

`conform` lists the model of a promise that counts as not checked: a call
is not a query, and a count spans rows of another model.

## Leases

`lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)` declares that a run
which writes the clock into `leasedAt` owns the row for `LEASE_MS`, or until
another run writes the clock there. It gives two promises, each checked on a
model of its own, built as a user promise's with these changes.

- **What it keeps.** The status (its filters say which rows a takeover can
  match), every integer field of the entity (the filters that fence a
  takeover compare them; a lease's IR tracks them all), and the time field.
- **The clock.** Time is abstract and only moves forward. The model never
  holds an instant: the time field holds a *level*, how many of the waits
  the code and the lease compare with (`thresholds`, in milliseconds,
  ascending) have passed since the instant the row holds. A write of the
  clock sets the level of a stamp the clock just gave (the waits of zero or
  less have passed); `null` sets the last level (long ago, as JavaScript
  reads it in a comparison); anything else, any level. Time passes where a
  test reads it: a test of a wait (`elapsed`) first lets the level the read
  saw grow by any amount, and when the read ran in the same step, the row it
  read grows with it, because it still holds that same stamp (the read saw
  the committed row, or this run's own when it holds the row's lock).
  A wait then holds when the level reached it, or when the read found no
  row. A stamp read in an earlier step grows alone: the row may hold another
  one by now.
- **The holder.** The model keeps which run holds the lease (`holder`, with
  a committed copy that a commit or rollback updates as it does the status):
  a write of the clock that changes the row makes its run the holder; `null`,
  nobody; any other value, or code the extractor cannot follow, any of this
  run, nobody, or nobody alive (`GONE`): an instant the extractor cannot
  read may be the clock, and such a write is checked as a take when it
  makes this run the holder. A run that ends while holding the lease leaves it to `GONE`: the
  lease outlives its run until it runs out or another run takes it.
- **`<name>/after-expiry`.** A write of the clock that changes the row while
  another run (alive or ended) holds it, and the level the writer finds is
  below the lease's length, is a violation at that write. Taking a row
  nobody holds, and the holder writing the clock again (a renewal), are not.
- **`<name>/fenced`.** A run remembers that it took the lease (`took`). Any
  later write of that run that changes the row while another run holds the
  lease is a violation at that write, a write of fields the model does not
  track included (a lease's IR keeps every write of its entity). A run past its lease that nobody took
  over may still write: the lease is lost when it is taken over, not when it
  runs out.

`conform` does not observe the level (a trace shows instants, and when time
passed is not in it): a step's observed values leave the time field out.

Why this keeps the contract: a level only grows, as time does; every amount
of time the code could see pass between two readings is one of the growths
the model allows, because a test may grow its level by any amount; the
clock read a test compares with is the one taken after the last statement
before the test (the extractor makes anything else opaque), so the read it
compares with ran before it. Tying the row's level to a read of the same
step only removes growths the real row could not have without the read
seeing them, since the row holds that same stamp until another statement
runs.

## Promises about what happens later

"A failed payment ends up refunded" is a liveness promise: it speaks of a
later moment. everystate and TLC both check liveness (a `PROPERTY` under
fairness), and #26 built such a form, `eventually`, to find out what it
can say here. Under the contract it says nothing a `promise` does not, so
it is not part of anabasis; this section says why, and what would change
that.

- **A run may die between any two statements** (a crash, a lost
  connection): what it committed stays, the rest rolls back. A model that
  leaves this out passes code a crash breaks (corpus case
  `41-payment-failed-refunded`: FAILED and the refund in two autocommit
  statements; the scenario kills the run between them on Postgres). So a
  liveness model must let runs die.
- **Nothing has to start a run.** No request, message or webhook is
  promised by the code. Then, from any state whose committed row breaks
  the promise, the runs in progress may die and nothing else runs: the row
  stays broken. A liveness promise is violated exactly when a committed row
  can break it, which is what a `promise` checks.
- **Assuming that crons keep firing does not help yet.** A run repairs
  the row for sure only when it already names it (by a value it started
  with, such as a message's field) and its repair cannot miss (a create of
  a counted row, a call, an outbox message). A cron names nothing: it must
  first find the row by a read or write, and every one may miss it (a
  filter the IR dropped) or take a row named by a value the extractor could
  not name for another one. So a fair cron may always take the path that
  misses. Assuming it takes each path now and then forces branches the code
  may never take, which breaks the contract (seen in review). A consumer
  fed by the outbox does name the row, but nothing says a message is
  delivered again after its run died.
- A "no run in progress" invariant (quiescence) has the same verdicts as a
  `promise` too, for the first two reasons.

The equivalence needs every run in progress to be allowed to die. A bound
on deaths (at most one per behaviour, say) is not one: two runs that each
broke the row and each sit before a repair that cannot miss would then
repair it, so a liveness promise would hold where the `promise` does not.
But a bound on crashes is an assumption the code does not give.

So the liveness promise anabasis checks is a `promise` on the committed
row: it holds only when no crash between statements can leave the row
broken, which is what a fix such as case 41's transaction gives. A form
that credits repairs needs repairs that reach the row for sure first:
reads and writes whose whole filter the IR keeps that find the row exactly
when it matches, in models of one row, for crons; declared retries and
redelivery (providers, the outbox) with their fairness, for consumers
(#86).

## Refinement

A violation of a user promise can come from the model stopping too early.
A step whose new value leaves the range is not followed further; when that
value is uncommitted and breaks the promise, the model cannot see what the
run does next (roll back, or fix the value before its commit), so it counts
the step as a violation, as if the run committed the value as it is. Corpus
case 42 is the shape: a top-up adds an input inside a transaction, reads
the row back and throws, rolling back, when it is over the limit. From a
balance of 1, a top-up of 6 makes 7, outside `-2..6`, and before refinement
the model stopped there and reported a violation the rollback rules out.

Such a violation is recorded apart (a `promise` event whose `from` is
`uncommitted`). When every violation found at a statement is of that kind,
anabasis *refines* the model and checks the promise again from scratch:

- **What widens.** The range a computed value is followed in (`Followed` in
  the module), by its width on each side: `-2..6` becomes `-10..14`.
  Values the model *chooses* (inputs, values the extractor could not name,
  what code it cannot follow sets, the first values of a row nothing
  creates) are still chosen in the range of "The range" above. Widening
  those too would never end: a top-up of the largest input on the largest
  balance leaves every range that holds the input.
- **When a refined verdict is kept.** Only when the refined model stopped
  at no value at all (no `bound` event): then every run is followed to its
  end. A refined round that still stops somewhere asks for another round,
  for the statements where it stopped. After `MAX_REFINEMENTS` (3) rounds
  without such a model, or when a round fails, the unrefined verdict is
  reported, with a note naming the statements and the rounds tried.
- **The report** lists each round of a kept refinement: the range before
  and after, and the statements that asked for it (in the notes, and in
  `refinements` in the JSON).

**Why it keeps the contract.** Call the unrefined model M, with followed
range V (the range of chosen values), and a refined one M', with followed
range F, which contains V. Both have the same initial states, the same
choices and the same steps. The followed range appears only in the rule
that stops at a state where a computed value is outside it, and in the
events that rule raises (`bound`, and the `uncommitted` violation). So
every behaviour of M is a behaviour of M', or a prefix of one that M cut
at a state with a value in F but not in V.

M' is kept only when it stops nowhere. Then every behaviour of the model
from the chosen values is followed to its end, by the rules every other
step follows; the violations it finds (each checked on the committed row,
at the commit) contain every violation the code can have from those
choices, and it holds every behaviour of M. What M' drops is what M's stops stood for: an
`uncommitted` violation said "the run may go on to commit this value", and
M' computes what the run goes on to do. A refined round that stops
somewhere is not kept, because a stop is a new place where it would not
know what comes next: one that keeps the promise raises no violation, so
the run that later commits a breaking value would pass (the cross-review
found this: from 5, a top-up of 6 leaves 11, followed, then a write of
-1000 stops at -989, keeping the promise; the run adds 1000 back and
commits 11, which goes unseen). Then M's verdict
stands, which is what anabasis reported before refinement. So refinement
only replaces a verdict with one from a model that follows every run to
its end, and never takes away a step the code can make. A pass stays what
it was: within the instance bound and the range of chosen values.

Refinement does not reintroduce filters the IR dropped (a write that may
miss a row because of a filter on a field the model does not track): the IR
does not keep those filters, so there is nothing to put back. That needs
the IR to carry them first (see the decision table in `plan.md`).

## Running the checker

The promises are not TLA+ properties. A step records what it does in the
variable `event`: a transition that breaks a promise, a status reached, a
way out of a status.

A user promise is first *probed*: the only invariant is `event = {}`, with
`event` in the fingerprint, and the run stops at the first step that does
an event. A promise that holds has no such step, so the probe explores
everything and the check ends there, in one run that keeps no trace. A
model of an entity's built-in promises always has events (the statuses it
reaches) and skips the probe.

When there is an event, one run of the checker explores the whole state
space, and the action constraint `Report`, which every step goes through (to a
state seen before too), prints the events of the step that no earlier step
did, with the states from the initial one to it. The run keeps those states
in `trail`, a ghost variable outside the fingerprint, and register 1
(`TLCSet`) holds the events printed so far. That gives every offending
transition at every write, each with a shortest trace, from one run of any
checker that has an action constraint and `PrintT` (#91).

The fingerprint (`VIEW`) is every variable but `step` (which action ran),
`event` (what it did) and `trail`. A step that does an event into a state
seen before still goes through `Report`, so no event is lost to the
fingerprint.

A step that only exists to report is not followed further: a value
computed outside the range, a count code anabasis cannot follow left at any
value, a message with no free slot. Such a step is taken only when it does
an event, carries `Halt` in `event`, and `Report` drops the state once it
printed what was new. Its guard reads the event set with `Halt` in it
(`ev` never holds `Halt`, so `ev ∪ {Halt} # {Halt}` is `ev # {}`), so the
condition is evaluated once per step: a checker does not keep a `LET`'s
value, and this is where the time of a step goes.

A promise with a field only a filter brought in may be checked again
without it ([refinement](#refinement), the wider model). Which model is
kept, and its refinement, read only the events, so these runs print the
events without keeping `trail`, and the model that is kept runs once more
with it for the traces.

With symmetry, the checker picks which permutation of a state stands for
it by comparing every variable, those outside the fingerprint too. A
variable outside it that a permutation changes could then make two
permutations of one state count as two states. So no variable outside the
fingerprint holds a run: `trail` holds the states as text (`ToString`), and
`step` the run's number (`RunNo`).

**Before #91** the only invariant was `event = {}`, with `event` in the
fingerprint: a run stopped at the first step that did an event no earlier
run found, anabasis added it to a module `Seen`, and ran again until a run
found nothing. A run stops at the first step, in the order the checker
explores, that does an event not in `Seen`; that step is the first step
that does the event at all (an earlier one would have stopped the run), and
the steps explored before it are the ones the single run explores before
it. So one run reports the same events with the same counterexamples, and
`one_run_reports_what_the_rerun_loop_finds` (`check/run.rs`) checks it on
every model of the corpus against that loop.

The state counts changed on 8 of the 66 corpus projects (cases 28, 29, 30
and 36), all down: case 28's `one-active-hold-per-seat`, fixed, 737 to 689
states; case 30's `Job`, 21 to 20. Before, `step` held the run as a model
value, so two permutations of a state reached by different runs could count
twice. Every verdict, place, transition and counterexample of the corpus is
the same as before, on everystate and on TLC.

### Speed

`check` checks its models (an entity's built-in promises, each user
promise) side by side: as many at once as there are cores and, on Linux,
2 GB of available memory for each (`ANABASIS_JOBS` sets the number). Each
checker runs on one worker: everystate evaluates `TLCGet` (the budget of
distinct states) and `PrintT` and `TLCSet` (`Report`) in its sequential
search, so more workers only cost (12.5 s with 4 against 11.4 s with 1 on
the probe of case 28's fixed twin with 3 rows). TLC gets a heap of 1.5 GB.

Checker runs on the corpus (66 projects, 110 models) went from 441 to 145:
from 1 to 16 per model (4.0 on average; 11 for case 02's `Order`) to 1 (76
models: every entity, and every promise that holds) or 2 (33 promises with
a violation; 3 for the one that [refinement](#refinement) checks again).
The time a project of production size takes is under
[Performance](#performance).

everystate runs the models; TLC (`tla2tools.jar`) is the reference, and the
tests check that both give the same verdicts, places, transitions and number
of states on every model. everystate is a crate of this repository
(`crates/everystate`, from upstream v0.4.6, #134) that `check` calls as a
library: no process, no Node, no JSON in between. Each run gets a thread of
its own, with a 1 GB stack as the binary's had, so it starts from the same
fresh state a process did; the string table, which decides the order of
values and so which of several counterexamples of one length is found, is per
run for the same reason (`crates/everystate/UPSTREAM.md`; a test sees it
fail with one table per process, which no corpus report happened to show). The corpus reports (verdict, places,
transitions, counterexamples, states) are identical to those of the
everystate 0.4.4 binary before, and to TLC's.

### The budget

`check` must fit a CI job and never hang one (#92). Each model has a budget,
`[check.budget]` in `anabasis.toml`:

| Key | Default | What it bounds |
|---|---|---|
| `seconds` | 60 | wall time of one model: every checker run, refinement and recheck in it |
| `total` | 100 | wall time of the whole check: a model that starts later has no time left |
| `states` | 5,000,000 | distinct states of one checker run |
| `exit` | 3 | the exit code when a model is over its budget and nothing is violated; not 0 |

The states are counted by the checker itself: every run's configuration has
a second invariant, `UnderBudget == TLCGet("distinct") < states`, which both
everystate and TLC evaluate, so the run stops at the first state past the
budget, at a step or already at the initial states. The time is a
deadline: everystate asks for it every 4096 evaluations (bindings and set
sorts included: the symmetry set of four runs of four processes alone is
331,776 functions), at every element while it closes the symmetry group, and
every 1024 states it expands, and stops; a run that ends
past the deadline counts as stopped, whatever it returned, as the killed
binary did. TLC is killed with every process it started.

Building a model is inside the budget too (#116): a model not built by its
deadline, or with an entry point that starts in more cases than a run has
states (one case per choice of which rows it names are the tracked one,
each a state of its own), is too large without a checker run, and the note
says it was stopped while it was being built. So is the model `check`
builds first to decide what a slice keeps; that slice then keeps every
process with a statement on the entity.

A model stopped any of these ways is **too large, not covered**: every promise of it
gets the verdict `too-large` (never `holds`), with a note naming the limit,
and the report keeps its slice size and the line that says where the states
grew. Nothing found before the stop is shown: a partial exploration may have
missed what decides a dead state, and a violation it did find is listed
again once the bounds are lowered (`[check] instances`, `rows`, `values`).
`check` exits 1 when a promise is violated, else `exit` when a model was
too large. `--update-baseline` and `--format sarif` refuse to run then
(the baseline would drop the entries of the models it could not see, and
code scanning would close their alerts as fixed), and their baseline
entries are not stale. A slice holds the budget's limits, so a change to
`[check.budget]` checks every model again under `watch` and `--changed`,
and `watch` never reuses the report of a model that was too large: it may
fit now.

### Performance

The `performance` job in CI (`.github/scripts/performance.py`) generates a
synthetic project (`.github/scripts/synthetic-project.py`: 32 generic
entities with a lifecycle and an amount, 224 processes, two promises each and
a promise over two rows on one in eight, a planted stale write in one in
four), runs `check` on it with a limit of 120 s, and fails on a slower check,
a model over its budget, or verdicts other than the planted ones. The job
summary has the time.

| When | Time | Checker runs | Machine |
|---|---|---|---|
| #92, before #91 (one worker, a run per event) | 58–72 s (4 runs: 67.0, 58.3, 62.6, 71.9) | 368 | 4 vCPU sandbox |
| #92, before #91, GitHub runner | 97.0 s | 368 | `ubuntu-latest`, 4 vCPU |
| after #91, GitHub runner | 29.2 s and 35.5 s (one run on each of two pushes) | 168 | `ubuntu-latest`, 4 vCPU |
| before #91, Boat sandbox on 4 CPUs (`taskset`) | median 54.8 s (5 runs: 53.6 to 55.6) | 368 | 8 vCPU, load 1 to 3 |
| after #91, same sandbox, runs interleaved with the line above | median 14.7 s (5 runs: 14.4 to 15.4) | 168 | 8 vCPU, load 1 to 3 |
| before #134 (everystate 0.4.4 binary through npm), Boat sandbox on 4 CPUs (`taskset`) | median 23.9 s (5 runs: 22.7 to 30.3) | 168 | 8 vCPU, load 3 to 11 (shared) |
| after #134 (everystate in the process), runs interleaved with the line above | median 21.6 s (5 runs: 18.6 to 22.6) | 168 | 8 vCPU, load 3 to 11 (shared) |

Every run gives the planted verdicts (the job fails otherwise). Before
#91 the check runs on one core (CPU 97%) and its time is the sum of its
100 models; most of it is the four models of a promise over two rows, 10 to
12 s each: their first exploration carries the amount the filters brought
in, then the promise is checked again without it (the note says so). After
#91 the models run side by side (CPU 331% of 400%): the floor is the
largest of the longest model (10.3 s) and the CPU of all of them over 4
cores (49.6 s / 4 = 12.4 s), so 14.7 s is 3.7 times faster, under the
4 times the cores allow. The CPU of all models went down too (58.4 s to
49.6 s): one run per model instead of one per event. On the GitHub runner
those four models take about 26 s each when they run together, against 10 s
in the sandbox.

#134 (everystate called in the process instead of the npm binary) is no
slower: on the same sandbox, busy with other jobs (hence 22 s instead of
15), the two binaries interleaved gave medians of 23.9 s and 21.6 s (every
run after was faster than every run before: rank-sum p ≈ 0.01), with the
same 168 runs, 3,632 states and planted verdicts; an earlier, quieter
series on a build without the evaluator's deadline check gave 14.8 s and
13.0 s. The CPU of the check is about the same (median 79 s and 78 s): the
work is the same exploration, and the time is still bound by the cores and
the longest model (about 10 s). The wall-clock gain matches what is gone,
two process starts per run (the Node launcher, then the checker), not
measured on its own. The `performance` job's memory bound on the large IR
now covers the checkers too, which run inside `anabasis`: 470 MB (limit
512 MB) against 250 MB for the largest single process before; the whole
process tree before peaked at 610 MB.

`check --entity X` builds only the slices and models of the entities it
names (#101); the others are listed as not selected without being
compiled. On the synthetic project plus K routes that each call a stored
procedure through raw SQL (K havoc-only processes that reach every entity,
the shape #101 met on a real monorepo), `check --entity Payment`, release
builds, 5 runs per side interleaved, 8 vCPU sandbox (load 1 to 5). Both
sides were measured before #91 (one checker run per model, models side by
side) reached main; #91 changes the times, which were not measured again:

| K | Before (main): time, peak memory, verdicts | After: time, peak memory, verdicts |
|---|---|---|
| 0 | 0.7 s, 86 MB, all | 0.5 s, 84 MB, all, the same |
| 8 | 100.2 s (100.1–100.2), 145 MB, none: every model too large | 18.7 s (18.3–20.4), 85 MB, all |
| 427 | 101.9 s (101.7–102.9), 1,934 MB (1,925–1,946), none: too large | 19.9 s (18.6–20.7), 157 MB (156–157), all |

Peak memory is the sum of the resident sizes of `anabasis` and its checker,
sampled every 50 ms. Before, each model of Payment was 5.8 MB of TLA+ with
427 processes (every action names every process's variable): the checker
had not finished its initial states when the 60 s budget killed it, and
the check stopped at the 100 s total. After, the models are 28 to 57 KB,
the same for any K from 1 up; the time is the model of
`payment-done-is-empty` (3 checker runs, 810 states, 18 s), which a single
havoc process already makes that slow. With a budget large enough for main
to finish (K = 2 and 3), both sides report the same verdicts, places and
transitions; main explores 3^K times the states.

After #101, the processes the extractor cannot follow still blew up
`check --entity` on a real project (826 processes, about 77,000 havocs):
past 6 GB in about 7 s, no model written. The steps of each process, not the
number of processes, took the memory: tests the model cannot read between
havocs multiplied the paths ("Paths"). The `performance` job now also
generates the synthetic project with 430 routes (the number of such
processes per entity on that project) of 8 stored-procedure calls each, each
under an opaque test and followed by an opaque throw: 654 processes, 113,520
havocs. `check --entity Payment` runs there with a 20 s / 40 s budget, and
the job fails if the largest process peaks over 512 MB, a fixed bound, or
if a verdict of Payment is missing. Release builds, 5 rounds interleaved,
8 vCPU sandbox (load 3.5 to 4.2), peak memory the sum of the resident
sizes of `anabasis` and its checkers sampled every 50 ms:

| Routes | Before (main) | After |
|---|---|---|
| 215 | | 20.4 s (20.3–20.4), 423 MB (423–425), every verdict |
| 430 | killed at the 6 GB cap in 21.7 s (20.9–22.5), no report, 5 of 5 | 20.7 s (20.6–20.7), 610 MB (610–610), every verdict |
| 860 | | 21.2 s (21.2–21.3), 979 MB (977–981), every verdict |

The time is the budget: the status model and `payment-done-is-empty` stop
at 20 s (`too-large`), `payment-amount-never-negative` is violated. The
largest process alone is 250 MB at 430 routes (what the job measures).
What still grows with the routes, about 0.85 MB each: the IR itself, the
copy of its processes in each of the three slices (`anabasis`, 0.39 MB
per route, measured stage by stage), and the places of the collapsed
process in each module, which every checker step expands (#110). On the
real project, `check --entity` gave verdicts on its four checked entities
in 5 to 12 s with peaks of 306 to 575 MB (one run each, on a shared
machine: not vetted).

After #108, `extract` itself blew up on catch-heavy code (#111): a `try`
with an early return, or nested in another, copied what follows it into
each place its catch may be taken. The `performance` job also runs
`.github/scripts/catch-stress.py`: `extract` on the project of
`catch-project.py` (8 services, 320 methods, `try` blocks around database
work nested 3 deep, 2 in a row, early returns, a transaction wrapper with
after-commit hooks queued in a loop), under 20 s and a 1.5 GB peak, with one
process per method and nothing collapsed but those hooks (#109). Release
builds, 6 rounds interleaved on one core (`taskset`), 8 vCPU sandbox (load
not recorded; every side saw it), peak resident size of `extract`:

| Build | Time | Peak | IR |
|---|---|---|---|
| 0080811, before #108 (each such `try` is havoc) | 0.07 s (0.07–0.12) | 33 MB | 560 operations, 560 not covered |
| 9728cb3, #108 | killed at 60 s, 6 of 6 | 3.3–3.6 GB when killed | none |
| #111 | 1.5 s (1.3–1.6) | 461 MB (461–461) | 221,520 operations, 80 not covered |

Bound by one core (wall equals user plus system time), spread over the
passes that walk the whole IR and its serialization, so the time follows the
IR's size. What still grows past linear: about twice what follows per such
`try` in a row and three times per level of nesting. On projects small
enough for `check` to finish, 9728cb3 and #111 give the same verdicts; from
four such methods on one entity both are `too-large` (#113).

#137 runs the havocs of a model as one step ("Havoc subsumption"). Release
builds on 4 CPUs (`taskset`) of an 8 vCPU Boat sandbox, base `origin/main`
at c427903 (with #135), head c40c4b0 (the PR merged with it), sides
interleaved:

| Measure | Before | After |
|---|---|---|
| large IR, `check --entity Payment`, 7 rounds (load 2.6 to 5.7) | median 20.53 s (20.45–20.64), 6 of 7 verdicts `too-large` in every round | median 16.35 s (15.08–20.57), all 7 verdicts in every round (5 violated, 1 holds, 1 n/a) |
| its peak RSS, per process | `anabasis` 250 MB, `everystate` 125–131 MB | `anabasis` 406 MB, `everystate` 19–24 MB |
| the job's synthetic project, 5 rounds (load 4 to 9) | median 12.9 s (12.1–18.6) | median 14.2 s (12.5–14.6) |

Every run passed the job. The synthetic project: no measurable difference
(the ranges overlap), as expected: none of its models has a havoc, and the
slow ones are promises over two rows, which keep a step per havoc. The
large IR: before, the status model and `payment-done-is-empty` stopped at
the 20 s budget; after, its three models check in 0.1 to 1.2 s (54, 10
and 270 states). What is left, the time and the peak, is the report: every
event of the havoc step becomes a transition at each of the 3,440 havoc
places, each with its own trace, an 80 MB JSON of 17,200 findings, 96,320
transitions and 199,520 trace steps. Measured with a diagnostic build that
expands the step's events to one place only: 1.2 MB of JSON, peak 220 MB,
1.9 to 2.7 s. So `report::at_places`, `translate` and serialization take
the extra 186 MB and about 14 s (#143). The collapse of #101 reported the
same through `Expand`; it only shows now because the models finish. With
#134's checkers in `anabasis` (#142's head with this change on it, the job
run once, plus 3 sampled runs), the peak is 433 to 436 MB, below #142
alone (464 to 470 MB, the checkers exploring to the budget): under the
job's 512 MB together. On the same project with 2 routes of 2 calls,
where the base finishes, the verdicts and places of Payment are identical:
57.5 s before (`payment-done-is-empty` 1,620 states), 1.0 s after (270
states), one run each. All 86 corpus reports are identical before and
after (timings aside), on the merged head.

#111's form still copied what follows a `try` with a `return` into the runs
that take its catch and the ones that do not: twice per such `try` in a
row, multiplied through every callee inlined in a `try` (#115). IR v15
writes those joins once (`block`/`leave`). The `performance` job also runs
`catch-stress.py --project consumer`: `extract` on the project of
`consumer-project.py` (6 queue consumers on an abstract base whose
`consume` has an outer and an inner `try` and a transaction callback that
returns early, each running a check runner of 4 `try` blocks whose middle
ones inline a scorer of 3 more, catches that defer, retry and dead-letter
through more `try` blocks), under 20 s and 500 MB, with one process per
consumer and nothing not covered. Release builds, 6 rounds interleaved on
one core (`taskset`), 3 GB address-space cap, 8 vCPU sandbox shared with
other work (load 4 to 8; every side saw it), at the PR's head, peak resident size:

| Project | Build | Time | Peak | IR |
|---|---|---|---|---|
| consumer, 6 (the gate) | 2007970 | aborts at the cap, 6 of 6 (16–19 s) | 2.87 GB when it aborts | none |
| consumer, 6 (the gate) | #115 | 0.05 s (0.05–0.13) | 19 MB (19–19) | 3.96 MB |
| consumer, 1 | 2007970 | 6.21 s (5.03–6.86) | 1371 MB | 857 MB |
| consumer, 1 | #115 | 0.01 s (0.01–0.03) | 11 MB | 0.66 MB |
| catch (#111's gate) | 2007970 | 3.64 s (3.23–4.11) | 460 MB (460–461) | 239 MB |
| catch (#111's gate) | #115 | 1.37 s (0.57–1.77) | 89 MB | 21.5 MB |

Bound by one core, and the time and memory follow the IR's size (the
whole-IR passes and its serialization): what moved them is the IR, 1,300
times smaller on one consumer and 11 times on #111's project. The IR now
grows linearly with each `try`'s throw points, an inlined callee's
included, and with the depth of nesting times them (`extract::ops`
tests). On small generated projects where 2007970's `check` finishes, the
verdicts and findings are the same and the models have fewer states (code
copied into each path was a different place in the model); one that was
`too-large` on 2007970 now finishes. #113 stays open for larger ones.

#93 adds four sound model-level reductions in `check/model/`: canonical
havoc-only collapsing (`HavocKey`), user-promise `single_active_run` under
subsumed havoc (dynamically disabled whenever CEGAR widens `follow != values`),
dominated lock-free `in_tx` idle read bypass plus read/lock-only process
elimination and live-statement pruning, and row-locked transaction prefix
merging (`merge_row_locked_steps`). Measured on Cloud Run `--type large`
(`9 vCPU`, `15 GiB RAM`, `Linux 6.18.60`, `rustc 1.99.1`), release builds
(`--release --locked`), 5 interleaved A/B rounds after 1 warmup per workload,
base `01bb1f4` vs head, `0` errors and `0` verdict mismatches across all
workloads:

| Workload | Base (`01bb1f4`) | After (#93) | States (Base → After) | Speedup |
|---|---:|---:|---:|---:|
| `synth_std_all` (32 entities, 224 procs, 68 user promises) | 1.251 s (1.238–1.416 s) | 0.452 s (0.443–0.491 s) | 3,632 → 928 | 2.77× |
| `synth_large_Order` (654 procs, 430×8 unfollowed calls, 20 s budget) | 21.814 s (21.704–21.899 s, 1 `too-large`) | 2.926 s (2.835–3.028 s, 0 `too-large`) | 298 → 95 | 7.46× |
| `synth_large_Payment` (654 procs, 430×8 unfollowed calls, peak 155 MB) | 1.709 s (1.683–1.747 s) | 1.281 s (1.267–1.331 s) | 298 → 46 | 1.33× |
| `stress_r4_locked_tx` (multi-branch row-locked transactions) | 0.062 s (0.047–0.072 s) | 0.038 s (0.037–0.050 s) | 62 → 10 | 1.63× |
| `stress_r2_user_havoc` (multi-process user promise under havoc) | 4.668 s (4.493–4.776 s) | 0.037 s (0.033–0.041 s) | 3,663 → 93 | 125.59× |
| `stress_r1_hetero_havoc` (heterogeneous multi-havoc processes) | 0.077 s (0.068–0.084 s) | 0.037 s (0.029–0.046 s) | 120 → 120 | 2.10× |

On `synth_large_Order`, `Order:order-one-active-per-owner` graduates from
`too-large` (>20 s) to a real verdict in 2.93 s; on `performance.py`, the
synthetic project runs in `0.5 s` (slowest model `0.1 s`, `928` states) and
`check --entity Payment` stays at `155 MB` peak RSS (`1.3 s`, all 7 verdicts).
Remaining limiters: extraction and report expansion dominate `synth_large_Payment`
at 430×8 unfollowed calls; process startup + extraction dominate small models
(~35 ms); two-row promises, guarded reads outside transactions, and multi-step
non-dominated processes without row locks remain unreduced.

## Declared scope

A real backend has hundreds of entry points. A promise is often meant for a
few of them (the provider's webhook, one worker) under the assumption that
the rest, an admin override or a data fix, is reviewed some other way.
`[scope]` in `anabasis.toml` says which:

```toml
[scope]
include = [{ route = "POST /webhooks/*" }, { class = "PaymentsController" }]
exclude = [{ class = "Admin*Controller" }, { trigger = "cron" }]
```

A pattern names entry points by `class`, by `method` (`Class.method`), by
`route` (method and path, or the path alone when it has no space) or by
`trigger` kind (`http`, `message`, `cron`); `*` matches any run of
characters. An entry point is in scope when an `include` pattern matches it
(or there is no `include`) and no `exclude` pattern does. A pattern that
matches no entry point is an error: a typo in `include` would leave nothing
in scope, and every promise would hold on nothing. So is a scope with no
entry point in it, and one that keeps a consumer an outbox feeds while it
leaves out an entry point that creates, writes or may change its outbox rows: the consumer could
be left with no message and never run.

Leaving out entry points only takes behaviours away, with one exception
handled here: a field that stays empty until a write sets it (`set_later`)
keeps lookups by it from finding the row before that. When no entry point out
of scope writes an entity, every `set_later` field of it stays as in the
unscoped check. When an entry point out of scope writes an entity, each
`set_later` field `f` of it stays only when **both** hold (#107):

1. no entry point out of scope can set `f` — no excluded `write` names `f` in
   `sets`, and no excluded `havoc` of the entity omits `fields` or includes
   `f`; and
2. some admitted entry point (not gated by an outbox `delivery` or a provider
   `callback`) has a unique-row `write` on the entity with `f` in `sets`, no
   `match` or `related` filters, and a status filter matching a state in the
   in-scope reachable status graph, along a control-flow path that uses no
   `set_later` field of the entity (zero-dependency setter: neither directly on
   the write's row, nor through a bind resolved from a `set_later` lookup, nor
   after any earlier statement or condition on that path that touches a
   `set_later` field).

*Soundness argument.* Removing a field from `set_later` only drops the guard
`f \in given` on lookups by `f`, which is monotone and only adds behaviours
(never hiding a safety violation). Keeping `f` requires both conditions above
to hold: (1) ensures no excluded entry point can populate `f` in a state where
no in-scope setter runs; (2) under-approximates the in-scope reachable states
by a monotone fixpoint over clean in-scope `create` and `write` operations
(starting from all states when no admitted process creates or havocs the
entity, where `given \in SUBSET set_later` already lets lookups hit at init).
To prevent false passes, the analysis conservatively drops `f` whenever the
only in-scope setter depends on another `set_later` field (zero-dependency
instead of a least fixed point across `set_later` fields, avoiding multi-hop
chains where an excluded status writer bridges two setters), depends on a
control-dependent bind (`PathBinds` is intersected at join points), tests an
unmodeled or multi-bind `if` condition (`cmp`, `elapsed`, `outcome`, `some`, or
more than one entity bind), runs after a throwing unique-keyed child `create`,
or relies on a rolled-back, `serializable` multi-step, or row-locked filtered
transaction. Every `set_later` field the scope drops lets lookups by it find
the row at any time, and the report's note lists those dropped fields by name.

The scope is an assumption of the check, not a fact about the code: the IR
keeps every process, and `extract` and `conform` ignore the scope. `check`
applies it to the processes before slicing, then slices only the processes
in scope: no model is built over the ones out of it (#116), so on a large
project the check of a few entry points costs what it would on a copy that
has only those. The report states, on every verdict of the model, how many
entry points are in scope and out of it, and lists the excluded processes
the model could keep, read off each one's own statements: one with a
statement on an entity the slice holds (or on an outbox whose rows its
promise counts), a lock on a key whose rows are all of those entities (a
constant key included), or, for a promise that counts calls, a call. The
list may name a process the model would not keep (a write of a field the
promise does not name), never leave out one it would; `tests/scope.rs`
checks that on every corpus project, with each entry point alone in scope
and alone left out. Each is `writes` when it creates, writes or may change
rows the slice holds, or makes a call, otherwise it only reads or locks
them (and leaving it out may hide a lock that serializes writers in scope).
An entry point the list does not name is only counted. A not-covered entry
of an excluded process stays in the list: the code is still there.

No scope, or an empty one, is the check of every process; the report then
has no `scope`. Changing the scope changes the slices, so `watch` and
`check --changed` check again what it touches.

## Checking again only what changed

`anabasis watch` and `anabasis check --changed` (M3) skip an entity whose
model cannot have changed. They decide it on the IR, not on files: the
extractor runs on the whole project every time (it takes milliseconds), and
each entity gets a *slice*, the part of the IR its check reads:

- the entity itself (states, terminal statuses, generated ids);
- its transition tables;
- every process its model keeps, which includes a process that touches
  nothing of the entity but takes a key lock with a constant key (it
  may block the entity's writers);
- every process with a statement on the entity, which
  `transition-is-guarded` reads;
- the bound on concurrent runs.

A user promise has a slice of its own: the promise, its entity, the
processes its model keeps, the bound on concurrent runs and the range of
values. Editing only a promise, the range or a cut that changes what a kept
process does checks that promise again, and nothing else.

The check of an entity runs on its slice alone (the model is compiled from
it), so two equal slices give the same report from the same checker. An
entity is checked again when its slice differs from the earlier one in any
way, locations included: a line added above a write moves the location the
report names. A comment that moves no statement changes no slice.

Files are the wrong unit for this: a constant moved to another file changes
the IR without any location in that file, and a helper inlined into a
process puts its statements in the caller's slice.

- `watch` keeps the slice and the report of every entity from the last
  cycle that read the project; a save that does not parse is reported and
  leaves them as they were. An unchanged entity keeps its report. It watches
  the sources, the schema, `anabasis.toml`, every `.json` file in the
  project, and the `tsconfig*.json` and `package.json` of the directories
  above it up to the repository's root, and `anabasis.promises.ts`; a file a
  `tsconfig.json` extends from elsewhere (a sibling directory) is not
  watched.
- `check --changed REF` compares with the project at the merge base of REF
  and `HEAD` (where the branch left REF), read from a copy of the whole tree
  at that commit. Unchanged entities are not checked and not reported, only
  listed: the base's verdicts are not known. When the base cannot be read
  (no project there, a parse error, a git submodule inside the project,
  whose code the copy does not hold), every entity is checked.

## Trace conformance

`check` says the model contains every behaviour of the code. `anabasis
conform` (M5) tests the other direction on real runs: a run a test recorded
must be a behaviour of the model. When it is not, the extraction missed
something, and the report says where. The code is in
`crates/anabasis/src/conform`; `tests/conform.rs` runs it on traces the corpus
recorded on Postgres, `tests/model.rs` on hand-written ones.

**Recording.** `anabasis init` writes `anabasis.trace.ts`. In a test,
`traceClient(prisma, { file })` returns the client to hand the app, and
`traceRun(() => service.call(...))` marks one run of an entry point. Each
query is written when it returns, from the innermost client extension (before
anything that holds the caller, such as the corpus `Interleaver`): its run,
its transaction, its arguments, what it returned or how it failed, and its
call stack; each interactive transaction adds its commit or rollback and the
stack of its `$transaction` call. Stacks must point at the TypeScript
(vitest maps them; plain Node needs `--enable-source-maps`).

**Which statement a query is.** The innermost frame of its stack in the
project is the statement's line; the frames outside it are matched, in
order, against its `via`. Frames the IR does not have (the test calling in)
are skipped, and entries of `via` the stack lacks (a caller that returned
the promise without awaiting it, whose frame the runtime does not keep) may
be missing; the statement whose `via` the stack shows most of wins. Inside a
transaction, the query's stack is joined to the stack of the `$transaction`
call, cut where the IR files the transaction (frames from there in are its
plumbing, such as a configured wrapper). A run's entry point is the one
process every statement of the run fits; when two fit as well, conform stops
with an error naming them.

**What a provider did.** A trace does not see a provider act. In the
model conform runs, what each provider did is chosen at the start (nothing
yet, or one of its outcomes) and the provider's own action is left out:
it acts once, and an honest answer of nothing is always allowed, so some
start explains every run an honest provider could make. A fake provider in
a test that breaks its declared honesty (a FAILED callback after a PAID
answer) does not conform.

**Which steps a row sees.** Every row of an entity some query returned or
named by id in its `where` (an `updateMany` returns only a count) is checked
on its own as the tracked row, against the model of every slice `check`
builds (the entity's, and each user promise's). A statement is a step of
that row when the model would make it one: a read, write or row lock of a
row named by a unique field is a step when that row is this one (the row
the query returned, else the value its `where` gives the field, compared
with the value the trace last showed the row had: in a row it returned, or
in what a write naming the row by id set; a write nobody can attribute, or
raw SQL that writes, makes the fields it may have set unknown); a read with no unique
filter is a step of the row it returned; a create, a `read_many`, a bulk
write and code the extractor cannot follow are always steps (a create of
another row is a miss); a key lock is a step when a parameter is the
key its parts spell for this row (or each row part is a parameter), or when
it names no row. A nested write is filed as the write plus a `havoc` of the
other model at the same place: each model takes its own. A statement whose
row the trace cannot tell (a field it never showed for the row, or one that
became unknown) makes the verdict *inconclusive*, never a pass; a statement
on one row that found or changed a row no checked row is (a row another
client made, named by a field) is outside. A transaction's commit is where the model folds it, at its last
statement; a transaction whose code may create a row of the entity also
gets the pause the model takes before its commit, on every path through
it.

**What a step observes.** In the module conform runs, `step` records, besides
the process and its instance, the statement (its call path and location),
its kind, its outcome (`hit`, `miss`, `locked`, `changed`), the status it saw
or left, and the tracked values it saw or left. No action reads these: they
are assigned, never tested, so the module has the same steps as the one
`check` runs. The trace gives each of them when the query says it: a read
gives the row it found, an `update` the row it left; an `updateMany`
returns a count, which gives the outcome and, for a status literal in its
`data`, the status, but no values; a bulk write's count says only whether it
missed. The model's own variables (`known`, `pc`, the committed copy) are not
observed: they follow from the steps.

**Decimal values in a trace** are written as text (`"10.5"`), and read into
the model's units exactly; a value that is not a whole number of them is
never rounded: its statement cannot be told, and the verdict is
inconclusive. Real amounts are large in units (`10.50` is 105000 units of
`0.0001`), so conform counts in a coarser unit when it can: the greatest
common divisor of every value the trace shows, provided every literal of
the model and its promise is a whole number of it (case 27 counts units of
`10.50`). The model is linear (sums, differences, comparisons), so a run in
that unit is a run of the model divided; the coarser model has fewer runs,
not more, so this can make a trace fail to conform, never conform falsely.
The report says the unit it used.

**What differs from the model `check` runs.** Only two things, neither of
which adds or removes a step. The tracked row may start in any state, absent
included: a row a test inserted is not code under test. And the bounds are
widened to fit the trace (more concurrent runs, a wider range of values),
which the report says: conformance tests the rules of the extraction, which
do not depend on the bounds.

**What is outside.** A query that matches no statement of the IR is ignored
when it cannot change what a model tracks (a read nothing depends on, a
write of a model that is not an entity, an update that sets neither the
status nor a tracked field, a raw `SELECT` that calls no function but
known built-ins and advisory locks, `FOR UPDATE` included: a lock the model
lacks only removes interleavings), and counted. A raw `SELECT` that calls
any other function may write through it. Otherwise (a
create, a write of the status or of a tracked field, a nested write, raw SQL
that writes, a query outside every run, a query with no call site in the
project) it is *outside the IR*: the trace does not conform. So is a
statement the model of a slice has no step for although it changed a field
that model tracks, including one the IR files under another entity only.

**Failures.** A query that fails for a reason the code does not show (any
Prisma error but a missing row, `P2025`, which the model has, or a forced
crash carrying `57P01`) leaves the projected steps with the whole transaction
it ran in (Postgres aborts it, and its `COMMIT` rolls back): as in the model,
the run stopped before it, and its writes do not record unique lookup values
for the row (nor do modeled rollbacks or unclosed transactions). Because its
call site is still known, every query of such a transaction must still match a
statement of the IR (and a step of each slice whose tracked fields it changes):
an unmapped query that can change tracked state is still reported as *outside
the IR*. Only an error that never reached the database (a validation error the
code caught) leaves a transaction that then committed in the trace. The report
lists them.

**The report.** For each row and model: conforms, or the first step the
model cannot take, with the run (`Process #instance`), the statement and the
calls that led to it, what the code did, and every step the model allows that
run there (none: it waits on a lock, or its run already ended).

Where a real run outside the model can still conform:

- Only what the trace observes is checked. Tests and branches between
  statements are not observed; a branch the model rules out is caught only
  when a later statement shows it. What an `updateMany` or a bulk write
  left, and what code the extractor cannot follow did, is not observed.
- A row only bulk statements touched (case 06's raw `UPDATE`) is checked on
  no row; the report lists it as not checked.
- The order is the order the Node process saw queries return. Runs that
  really overlap in the database may be logged in another order; when every
  observed value stays the same, that order passes (it is the same run from
  every statement's point of view).
- A run that needs wider bounds conforms to a model with those bounds,
  which `check` did not verify; the report says so.
- A row a test inserted may start in a state no code reaches.
- A test that calls a service, not the entry point, is checked as a run of
  the entry point whose statements it matches: code of the entry point
  before the call is not exercised.
- Statements the traced client does not run (another client, plain `pg`,
  database triggers) are not in the trace, and neither is what an extension
  added with `$extends` after `traceClient` does before the query (it sits
  inside the recorder).

Where a run of the model can fail to conform (a false alarm of conformance):
the Node process seeing two queries return in an order the database did not
use; a statement inside code the extractor cannot follow (a `try`/`catch`)
that has no statement of its own in the IR; stacks without source maps;
work a run starts in the background (a timer, an event handler), whose
queries inherit the run and fit no entry point; a lock on a parent row
(#36), which is read as a step of every tracked row whose foreign key the
query was given, so a run on a sibling row can look like it locked this one.

## Limits

What a declared scope leaves out is not checked: a verdict under a scope
holds only for the entry points in it, and the report lists every excluded
one that touches the model's rows.

Where the model says more than the code does (false alarms):

- Promises are checked when a write lands, not when its transaction commits:
  a write that is then rolled back, or overwritten by the same transaction,
  is still checked.
- `known` keeps every test of the run: a run that tests one status, sees the
  row change, reads it again and tests another, can look stale.
- Locks on another entity's row are left out (except a lock on the parent
  of the tracked row through a required foreign key nothing changes, which
  the extractor turns into a key lock, and in a model of several
  rows, by id), so writes they serialize are interleaved anyway.
- The variants of a process are independent choices: two names that are the
  same row in the code can be different rows in the model.

- A violation that still comes from an uncommitted value outside the range
  after the last refinement is reported, though the run may roll it back
  (the note says so).
- A user promise is checked on one row at a time (two, for a promise over
  two rows), and a write that leaves the status alone takes no lock in the
  models of the built-in promises.
- A relation filter on a write is followed for the status (and the tracked
  numbers) of a related row named by a single-field foreign key; a filter
  through a list relation (`some`, `every`, `none`), a nested relation or
  `isNot` is left out, which only matches more rows. A promise reads one
  related row, through a required relation, and only its status; a filter
  on that row from a `read` (not a write) is left out too.
- An aggregation over a `findMany` is followed only as "some listed row has
  one of these statuses"; a count compared with anything but 0 or 1, a sum,
  or a predicate on anything but the status is opaque.
- A test on a tracked field of the row an `update` returns, or of an element
  of a `findMany`, is opaque, so a transaction that writes, reads the result
  and rolls back may look like it commits a broken row.
- Every input may be negative or zero unless the code tests it: validation
  the extractor does not see (a DTO decorator) is not assumed.
- A promise over related rows forgets which related row is which: a write
  of an item by id may move any counted item of the row, and one whose
  foreign key the filter does not give may be any row's. A take from a count
  inside a transaction is a havoc of the row. A count whose filter is not
  exactly one term's is any number.
- A cut (`cut(fn)` in `anabasis.promises.ts`) makes what the function returns
  any value, so tests on it are opaque: the model gets smaller and less
  precise, never smaller than the code.
- A lease assumes one clock that only moves forward: clocks of several
  machines, or one that steps back (an NTP correction), are not modeled.
  `took` belongs to one run: a worker that takes the lease in one entry
  point and finishes in another (two routes, two messages) is not fenced by
  the model, which sees two runs. `conform` does not observe instants, and
  does not know a write of other fields stamps an `@updatedAt` lease: such a
  trace fails to conform (loudly). A field that may hold no instant read
  as `job?.leasedAt!.getTime()` (an optional link before the field) or
  `.getTime()` with no `?.` counts as long ago, where the code may compare
  NaN or throw; a clock read after a query was built but before it was
  awaited (Prisma runs it at the `await`) counts as read after it; a
  `Date` changed in place through a computed method name or in a library
  is not seen.
- A lease: a wait tested in a later step than the read of its stamp grows
  that stamp alone, not the row, so a takeover that reads, runs another
  statement, tests the wait and writes fenced on the token it read may look
  like it takes a live lease. A write's filter on the time field is dropped
  (`leasedAt: { lt: cutoff }`), so a takeover fenced only by it looks
  unfenced. A token the code reads back from the row an `update` returned is
  not a value the IR names, so a finish fenced on it looks unfenced.
- A provider's answers and callbacks are any value unless it is declared
  honest, and an honest answer may be nothing at any time.

Where the model may say less (a pass that is not a proof):

- A decimal model follows values on the column's grid only: an input with
  more places, rounded by the database on write, is not followed (the
  report says so).
- A pass under `assume(p, 'honest')` holds for an honest provider whose
  outcome is decided once, and whose callbacks carry one of its declared
  outcomes: a provider that fails an attempt and charges on the next, or
  that sends an intermediate webhook (`PROCESSING`), is not that, and needs
  its own declaration.

- `no-dead-state`, as above.
- Everything holds within the instance bound and for one row at a time; a
  user promise also within the range of values, and a step that leaves the
  range is not followed further (the report notes where). A promise over two
  rows holds within the row bound: N rows of its entity, N ids of every
  other.
- `conform` does not check the model of a promise over two rows (it follows
  one row at a time); its report lists it as not checked.
- A write of a relation that no recognized entry point reaches (an
  `@OnEvent` handler, a lifecycle hook) is only listed in `uncovered`, as
  any unreached write: the relation it changes is still read as fixed.
- A Prisma client extension (soft deletes, a read replica) is modeled as
  plain queries: an exact read through one may in truth find nothing.
- A test the IR made opaque, or a condition on a read that found nothing,
  narrows nothing, so `no-stale-transition` does not see it.
