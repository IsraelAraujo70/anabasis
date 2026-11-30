# The model

`anabasis check` turns the [IR](ir.md) into one TLA+ module per entity (for
the five built-in promises) and one per user promise, runs a model checker on
each and reports every promise. This document says what that
module contains and why each rule keeps the contract:

> The generated model contains every behaviour the code can have. It may
> contain more, never fewer.

The code is in `crates/anabasis/src/check`: `model.rs` (IR to model),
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
- Advisory locks whose key names a row of another entity, and keys the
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
model allows it.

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
when it is `Serializable`.

A run that reaches its end without running a statement on the entity did
nothing to it and is not a step.

## The database

- **Visibility.** A write inside a transaction is visible only to that
  transaction until it commits; everyone else reads the last committed status
  (READ COMMITTED). The module keeps `status` (what the row-lock holder sees)
  and `committed`.
- **Row locks.** A write inside a transaction, and `SELECT ... FOR UPDATE`,
  take the row's lock until the transaction ends. A write or `FOR UPDATE` by
  someone else waits for it. A `FOR UPDATE` on a row that does not exist yet
  locks nothing.
- **A write that may not match.** A write whose filter matches the committed
  status waits for the lock; one that does not match does not wait, and does
  nothing.
- **Advisory locks** exclude only holders of the same key (`ir.md`), and are
  released when the transaction ends. Taking a key you hold succeeds.
- **Transactions.** A `throw` inside one rolls it back: its writes are undone
  and its locks released. `Serializable` is one atomic step from its first
  statement to its end: meanwhile no other instance moves (on one row, a
  serializable transaction that commits is equivalent to running alone; one
  that aborts is a failure, below). Code before its first statement is not
  part of it. Any
  other level, `RepeatableRead` and unknown ones included, is treated as
  `ReadCommitted`, which allows more interleavings.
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
- **Values.** Each field the promise names is an exact integer, in a range
  declared in `anabasis.toml` (`[check] values = [-2, 2]` by default), with a
  committed copy as for the status. An input (`qty`, `body.amount`) takes any
  value in the range when its run starts and keeps it for the run; one
  rooted at an element of a list the model does not hold takes a new value
  every iteration. A value of the IR that is `"?"` is any value in the range.
  A comparison (`cmp`) is evaluated on these values; one on a field of a read
  that found no row is false, one on a read of a row that may not be the
  tracked one is opaque.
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
  a pass.
- **Code the extractor cannot follow** sets any status and any values.

`known` and the built-in events (`reach`, `exit`, stale and terminal
transitions) are not in these models; their events are `promise` and
`bound`.

## Running the checker

The promises are not TLA+ properties. A step that does something new records
it in the variable `event`: a transition that breaks a promise, the first time
a status is reached, the first transition out of a status. The only invariant
is `event = {}`. A run of the checker stops at the first such step, with the
shortest trace to it; anabasis adds what it found to `Seen` (a module of its
own) and runs the checker again, until a run explores the whole state space
and finds nothing new. That gives every offending transition at every write,
each with a trace, from any checker that checks invariants.

The fingerprint (`VIEW`) is every variable but `step`, which only says which
action ran and is there to translate the trace. A state with an event differs
from every state without one, so no event is lost to the fingerprint.

everystate runs the models (`-json`); TLC (`tla2tools.jar`) is the reference,
and the tests check that both give the same verdicts, places, transitions and
number of states on every model.

## Checking again only what changed

`anabasis watch` and `anabasis check --changed` (M3) skip an entity whose
model cannot have changed. They decide it on the IR, not on files: the
extractor runs on the whole project every time (it takes milliseconds), and
each entity gets a *slice*, the part of the IR its check reads:

- the entity itself (states, terminal statuses, generated ids);
- its transition tables;
- every process its model keeps, which includes a process that touches
  nothing of the entity but takes an advisory lock with a constant key (it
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

## Limits

Where the model says more than the code does (false alarms):

- Promises are checked when a write lands, not when its transaction commits:
  a write that is then rolled back, or overwritten by the same transaction,
  is still checked.
- `known` keeps every test of the run: a run that tests one status, sees the
  row change, reads it again and tests another, can look stale.
- Locks on another entity's row are left out, so writes they serialize are
  interleaved anyway.
- The variants of a process are independent choices: two names that are the
  same row in the code can be different rows in the model.

- A user promise is checked on one row at a time, and a write that leaves the
  status alone takes no lock in the models of the built-in promises.
- A test on a tracked field of the row an `update` returns, or of an element
  of a `findMany`, is opaque, so a transaction that writes, reads the result
  and rolls back may look like it commits a broken row.
- Every input may be negative or zero unless the code tests it: validation
  the extractor does not see (a DTO decorator) is not assumed.
- A cut (`cut(fn)` in `anabasis.promises.ts`) makes what the function returns
  any value, so tests on it are opaque: the model gets smaller and less
  precise, never smaller than the code.

Where the model may say less (a pass that is not a proof):

- `no-dead-state`, as above.
- Everything holds within the instance bound and for one row at a time; a
  user promise also within the range of values, and a step that leaves the
  range is not followed further (the report notes where).
- A test the IR made opaque, or a condition on a read that found nothing,
  narrows nothing, so `no-stale-transition` does not see it.
