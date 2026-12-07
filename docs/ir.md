# IR, version 19

The version is the `ir` field; when it goes up is in
[`formats.md`](formats.md#when-a-version-goes-up), and each bump is in
[`CHANGELOG.md`](../CHANGELOG.md).

The IR is the boundary between the extractor (TypeScript and a schema in) and
the generator (TLA+ out). It is JSON, and it names no framework, ORM or
database: it speaks of entities and their states, statements, transactions,
isolation levels and locks. What a stack supplies enters through
[adapters](#adapters), one per kind: v1 has NestJS (framework), Prisma (data
access) and Postgres (database). The extractor is tested up to the IR, the
generator from the IR, so both halves can be wrong independently and caught
independently.

`anabasis extract <project>` prints it. Every corpus project has its IR written
by hand next to `expected.toml` (`expected-ir.json`), and `cargo test` checks
that the extractor produces exactly that, byte for byte after parsing. The two
examples at the end of this document are two of those files, and a test keeps
them identical.

## The contract, in IR terms

> The model contains every behaviour the code can have. It may contain more,
> never fewer.

The extractor never drops what it does not understand. Each such place becomes
one of:

- an operation that can do anything: `havoc` (any number of creates, writes or
  deletes of the entity, any status), or a single `write` / `create` whose
  status is `"unknown"`; plus an `uncovered` entry with the file, line and why;
- an `uncovered` entry alone, when the code is not in the model at all (a
  write no recognized entry point reaches) or when leaving it out can only add
  behaviours (a lock the extractor cannot read).

`crates/anabasis/tests/unrecognized.rs` holds a project made of such patterns
and fails if any of them comes out silently.

## What the corpus changed

Building the corpus against a real Postgres turned up places where the original
pattern table would have broken the contract. These were open in v0 and are
now the rule. They are written in the terms of the v1 stack, where they were
found; the [adapters](#adapters) section says which part is generic and which
part each adapter supplies.

1. **A transaction is not one atomic step.** Prisma's `$transaction(fn)` runs at
   the database default, `READ COMMITTED`. Each statement sees the latest
   committed data and a plain read takes no lock, so another transaction can
   commit between a read and the write that depends on it. Case
   `02-order-ship-cancel` reproduces it. The rule:
   - every database statement is one atomic step, inside a transaction or not;
   - a transaction contributes only its locks (held until it ends) and its
     rollback on `throw`;
   - `Serializable` is the exception: one atomic step that may also abort.
2. **The unit of interleaving is the database statement, not `await`.** An
   `await` on something that is not the database (an HTTP call to a provider)
   adds no interleaving, so it is not in the IR.
3. **One row per entity.** All five v1 promises speak about one record at a
   time, so the model holds one row per entity and every operation targets it
   or does nothing. The IR still names the row of every operation, because
   whether two operations of one process touch the same row, and whether a
   lock key is that row's, depends on it. When the id comes from
   `@default(uuid())` (every corpus model), no execution can hold the id before
   the `create` that makes it, so a `FOR UPDATE` always finds the row.
4. **Locks are modeled only when recognized.** A lock only removes
   interleavings, so leaving one out keeps the model sound (a false alarm,
   never a false pass). `SELECT ... FOR UPDATE` excludes every write to the
   row. An advisory lock excludes only holders of the same key, and two keys
   are the same only when the extractor can show it: `hashtext('account:' ||
   id)` and `hashtext(id)` are different locks (case `03-account-lock-keys`).
5. **Types are not runtime guarantees.** A `data` object the extractor cannot
   see into (`data: dto`, a spread of the body) may carry any `status`, whatever
   its TypeScript type says. It becomes a write of `"unknown"` and an
   `uncovered` entry.
6. **Raw SQL that writes a tracked table means "any status".** v1 reads SQL only
   for the lock patterns and to find which tables a statement writes. An
   `UPDATE` becomes a write of `"unknown"` to `"*"`, unguarded; any other write
   (`INSERT`, `DELETE`, `MERGE`, ...) becomes `havoc`; both are listed in
   `uncovered` (case `06`).
7. **Advisory locks come through `$executeRaw`.** `SELECT
   pg_advisory_xact_lock(...)` through `$queryRaw` fails at run time in Prisma 7
   (it cannot deserialize `void`), so real code uses `$executeRaw`. Both are
   recognized.

The decision log of the whole project is in [`plan.md`](plan.md#decisions).

## What changed from v18, and why

Declared trust assumptions from `[trust]` in `anabasis.toml` are recorded
structurally. This is an addition: every v18 IR is a v19 IR with the version
changed.

1. **`assumptions`** (array, absent when empty): lists every injected external
   dependency resolved under `[trust].packages` (`origin`, `package`, `at`,
   `why`), so downstream tools and reports surface the exact assumptions that
   verdicts depend on.

## What changed from v17, and why

Exact omissions in `uncovered` are distinguished structurally (#164). This is
an addition: every v17 IR is a v18 IR with the version changed.

1. **`exact` on `uncovered`** (boolean, absent when `false`): `true` only when
   leaving the construct out of the IR matches database runtime semantics
   exactly — specifically, a pure single-statement transaction-scoped lock
   (`SELECT ... FROM <table> WHERE <unique> = $n FOR [NO KEY] UPDATE` or
   `SELECT pg_advisory_xact_lock(<key>)`) taken on the plain client outside any
   transaction, where Postgres releases the lock when its statement ends. Every
   other `uncovered` entry (havoc, unmodeled writes/values, session/shared/try
   advisory locks, locks on a separate connection or escaped handle, impure SQL,
   unread code) keeps `exact` absent (`false`). `anabasis mutate` uses this
   structural flag (never the free-text `why`) so exact omissions do not force
   `not_modeled` while any non-exact entry still does.

## What changed from v16, and why

Entry points no longer need a framework adapter (#136). This is an
addition: every v16 IR is a v17 IR with the version changed.

1. **Trigger `exported`**: in generic mode (`[entry_points] mode =
   "generic"` in `anabasis.toml`), every exported entry point whose reachable
   code touches the database is a process with `{"kind": "exported"}`, unless
   the framework adapter recognizes it (then it keeps its own trigger):
   exported functions and aliases of overloaded functions, exported objects
   (including method shorthands, nested objects, local object aliases, and
   `Object.freeze(...)`), functions handed to pure pass-through or external
   non-data-access wrapper calls (such as `asyncHandler(async (...) => ...)`),
   exported classes, class expressions, and class aliases (including public
   function fields and static methods). Parameters typed as a union holding
   classes (and nullish) or a destructured object type holding classes are
   resolved member-by-member; `any`, untyped, non-destructured object types,
   merged interfaces, `...rest`, and other unresolvable shapes collapse to
   havoc on call, and any exported shape outside these rules stays listed in
   `uncovered` (#150). It over-approximates: a repository method only a
   service calls runs on its own too, at any time. A declared scope narrows
   it.

## What changed from v15, and why

Work started with `void` and never awaited has a write summary (#125).
This is an addition: every v15 IR is a v16 IR with the version changed.

1. **`havoc` with `fields`**: code that only updates rows of the entity
   that exist, and only these fields of them (to any value, any number of
   times), and creates and deletes none. `fields` names only fields the IR
   tracks, and may be empty: work that writes the entity, but nothing of it
   the IR holds. Without `fields`, a `havoc` is what it was. A model that
   reads none of the fields leaves such a havoc out; one that reads one of
   them takes it as a plain `havoc` of the entity
   ([model.md](model.md#write-summaries)).
2. `void this.service.method(...)` outside every transaction is that
   method's write summary at the call, one `havoc` per entity its reachable
   statements may change: with `fields` when they only write existing rows
   (the fields their writes set, the status included when they set one,
   and `set_later` fields they give a value), without when they may create
   or delete rows of it or run code the extractor does not follow. Before,
   any statement under a `void` was a havoc of every entity, and real
   after-commit hooks (an outbox, a notification, a retry that starts the
   delivery again) broke every promise of the project.

## What changed from v14, and why

Code that joins again is written once (#115). These are additions: every
v14 IR is a v15 IR with the version changed, and no corpus IR changed.

1. **`block`** (`label`, `body`) and **`leave`** (`label`): a `leave`
   inside a block goes on after it. The tree had no other way to write
   two paths meeting again, so the extractor copied what follows into each
   path: after an `if` whose two sides both go on and one may `return`,
   and after a `try` whose catch may be taken, both the runs that take it
   and the ones that do not. Each such `if` or `try` in a row doubled
   what follows, and a callee inlined into a `try` multiplied again: on a
   generated project with the shape of a real backend's queue consumers
   (`.github/scripts/consumer-project.py`), one consumer was 857 MB of
   IR; now it is 0.66 MB, growing linearly with the throw points.
2. The extractor still copies where only one path gets what follows (an
   `if` with a `return` on one side), so code without such joins keeps
   its v14 IR. A `try` with a `return`, a `try` inside it or around it,
   or a call inside it that needed a block, is written
   `block [block [the body, each place an exception may come from leaving
   to the catch; leave past the catch]; the catch]`: the body and the
   catch once each.
3. Both have `at` (and `via`), like every operation: a block's is where
   the code that joins is, a `leave` reports its block's. A label names one block of its process, numbered in the order the
   process opens them. A `leave` never leaves a loop or a transaction: an
   exit from inside a loop body ends the iteration, and the block is left
   from just after the loop (`if opaque [leave]`), the runs v14 gave it.

## What changed from v13, and why

Unique keys enter the model (#41, corpus case `32-refund-unique`). These
are additions: every v13 IR is a v14 IR with the version changed.

1. **`keys` on an entity** whose rows some promise counts or totals
   (`rows<Child>`): the unique keys of the model a create may collide on,
   each as the list of its fields, in schema order (`@id` and `@unique`
   fields, then `@@id` and `@@unique` as written). A key made only of
   `generated` fields is left out: no two creates draw the same value. Left
   out when empty. The model uses a key that is the foreign key alone
   (`@@unique([refundId])`): then at most one related row exists per
   promise row ([model.md](model.md#unique-keys)).
2. **`on_conflict` on a `create`**: `"skip"` for `createMany({ ...,
   skipDuplicates: true })`, which inserts nothing when a key of the row is
   taken and goes on; left out for `"throw"`, a create that fails then.
3. **`createMany`** whose `data` the extractor sees whole (an array of
   objects written out, or one object) is one `create` per row, in order,
   at the call; any other `data` stays `havoc`, as before.
4. A key of one field written `@@unique([f])` or `@@id([f])` names a row as
   `@unique` does (a `row` may be `{"f": ...}`).

## What changed from v12, and why

A promise may now filter, total and test the rows of another model tied
to its row (#40, corpus cases `29-ledger-double-post`,
`30-job-batch-complete`, `31-transfer-lock-parent`), and the code's own
counts and sums of them are followed. These are additions: every v12 IR is
a v13 IR with the version changed.

1. **Count and sum terms.** The count term of v11 gains two optional keys:
   `{"count": R}` and the new `{"sum": R}`, where `R` is `{"entity",
   "field", "where", "of"}`: the rows of `entity` whose foreign key `field`
   holds the promise row's id and that pass `where` (left out: all of
   them), a test of their status and enum fields; `of`, for a sum, the
   integer it totals. `every(t)` is a count of the rows failing `t` that is
   0, `some(t)` one of the rows passing it above 0. With `where` or a sum,
   the related entity lists `field` in `relations` and the fields `where`
   and `of` read in `fields`.
2. **`aggregate`.** `{"op": "aggregate", "entity", "where", "match",
   "sum", "bind"}`: a Prisma `count` or `aggregate({ _sum: { f: true } })`
   whose whole filter is in `where` and `match` (else it is no operation,
   and a test of its number is opaque). `bind` names the number;
   `paid._sum.amount ?? 0` is that name. `paid._sum.amount` alone is null
   over no rows, which no integer is: a value nobody knows.

## What changed from v11, and why

A write may filter on a related row, a promise may read one, and code may
test the rows a `findMany` returned in memory (#42, corpus cases
`33-job-queue-paused` and `34-job-claim-parent-filter`). These are
additions: every v11 IR is a v12 IR with the version changed.

1. **`related` on `write`**: a filter on a row the written row relates to
   by a single-field foreign key (`queue: { status: ACTIVE }`, or the same
   under `is`), `[{ "entity", "row", "where", "match" }]`: the write matches
   a row only while its related row passes `where` (the status) and `match`
   (tracked numbers). `fk` is the written row's foreign key the filter goes
   through (two relations to one entity are two keys); `row` is the row that
   key names in the same `where` (`{"id": "queueId"}`), or `"?"`. `isNot`, a filter on a model
   that is not an entity, and one on fields the IR does not keep are left
   out: they only match more rows. Postgres reads the related row at the
   statement's snapshot and does not lock it ([model.md](model.md#a-related-row)).
2. **`match` and `exact` on `read_many`**, as on `read` (v8): the
   comparisons on relations and tracked numbers, and whether the whole
   `where` is in the IR (a `findMany` with `skip`, `cursor`, `take` or
   `distinct` never is).
3. **`{"some": "jobs", "in": [...]}`**, a condition: some row of the list
   `read_many` `jobs` returned has its status in the list. It is what
   `jobs.some(j => j.status === S)`, `jobs.filter(j => j.status === S).length
   > 0` (or `>= 1`, or truthy) and the negation of `jobs.every(...)` say,
   when the predicate tests nothing but the row's status and reaches no
   database. Any other predicate leaves the test opaque.
4. **`via` on a promise's field term**: `{"field": "status", "via":
   "queueId"}` is the status of the row the foreign key `queueId` names
   (`j.queue.status`, from `promise<Job & { queue: Queue }>`). A promise
   over one row reads one relation, a required one, and only its status.
5. **`throws` on a row `lock`**: the lock throws when it finds no row. An
   `update` whose `data` changes nothing tracked and whose `where` is only
   the unique field that names the row, and whose `data` surely sets a
   column (`queue.update({ where: { id }, data: { lastClaimAt: new Date() }
   })`: an inline literal, `new X()` or template, which cannot be `undefined`), is a row lock: inside a transaction it
   serializes with the other writers of that row until the transaction ends,
   and outside one it waits for the lock (when the model has transactions),
   holds nothing once its statement ends, and still throws on a missing row
   (an `updateMany` does not). Prisma sends no `UPDATE`, and
   locks nothing, when `data` sets no column, so a `data` that may be empty
   or all `undefined` stays out.

## What changed from v10, and why

A consumer fed by an outbox, an idempotency marker and calls to an outside
API (#45, corpus cases `37-order-outbox-ship` and `38-job-paid-call`).
These are additions: every v10 IR is a v11 IR with the version changed.

1. **`delivery` on a process**: `{ "entity", "param", "filter", "at" }`,
   from `delivers(Consumer.prototype.handle, outbox<Row>(m => ...))` in
   `anabasis.promises.ts`. The process runs only for a row of `entity` that
   a committed transaction created and that `filter` (text fields equal to
   literals) matches; `param`, its first parameter, holds that row's
   fields by name. A model with no `delivery` on a consumer keeps it free,
   as before. The outbox is an entity, with its `relations`.
2. **`tags` on a `create`**: the text fields some delivery filters on that
   the create sets to a literal (`{"topic": "order.paid"}`); a field left
   out may hold anything, so the row may match any filter on it.
3. **`claim`**: `{ "entity", "key", "bind", "at" }`, an insert that skips a
   duplicate key (`createMany({ data: [{ key }], skipDuplicates: true })`)
   of one row whose unique fields are `key`, on any model, an entity or
   not; `bind` holds whether it inserted (`{"matched": bind}`, from
   `.count`). When the code also writes that model another way (a delete,
   an update, raw SQL), every claim on it has key `"?"` and each such
   write is in `uncovered`: a marker someone may remove proves nothing.
4. **`call`**: `{ "target", "args", "at" }`, a call to a function some
   promise counts (`calls(fn, ...)`), after the function's own statements,
   with the values of the argument fields the promises read, as the run
   called it (the callee may change them afterwards). Not a database
   statement.
5. **Count terms in a promise**: `{"count": {"entity", "field"}}`, the
   committed rows of `entity` whose foreign key `field` holds the promise
   row's id (`rows<Child>(c => c.field === p.id).count()`), and
   `{"calls": {"target", "row", "match"}}`, the calls to `target` whose
   argument field `row` holds the row's id and, for each `{"arg", "field"}`
   of `match` (at most one), whose argument field `arg` equals the row's
   field `field` when the promise is checked. Both are integers.
## What changed from v9, and why

Promises about a step and about a row's past (#43). Added fields only: every
v9 IR reads the same, with `"ir"` bumped (readers deny unknown fields).

| v9 | v10 | Why |
|---|---|---|
| `"ir": 9` | `"ir": 10` | the shape grew |
| a promise is about the row at every moment | `"kind": "step"` (absent means `always`): about every step that changes the committed row | `step<Row>(name, (before, after) => ...)` in `anabasis.promises.ts` |
| a field term's `row` names one of two rows | in a step, `"row": "before" \| "after"` | a step names the row before and after it |
| `holds` has `cmp`, `not`, `and`, `or` and provider terms | also `{"ever": e}`: `e` held on the committed row at some moment since the create, up to the moment the enclosing expression is about; fields inside name that moment's row | the row's past, without a variable in the code |
| `fields` are the `Int` fields promises name | also the `Int` fields the `where` of a write tests, when the write changes the status or a field of an entity a promise names, until the set closes | that filter decides what the promise sees (corpus case 35) |

## What changed from v8, and why

Promises over money speak of `Decimal` columns (#38, corpus case
`27-wallet-decimal`). These are additions: every v8 IR is a v9 IR with
the version changed.

1. **Decimal fields.** An entry of `fields` may be `{"name", "at", "type":
   "decimal", "scale"}`: a decimal column that keeps `scale` places. An
   integer field has neither key. The model counts a decimal's values as
   integers in units of `10^-scale` ([model.md](model.md#user-promises)),
   which Postgres adds and subtracts exactly.
2. **Decimal literals.** A literal that is not an integer is `{"dec":
   "10.5"}`, exact and canonical (no trailing zero, no exponent), wherever
   an integer may be: a value, a `match`, a `set`, a promise term. It is
   not written in units: a literal compared only with an input has no
   column to take a scale from, so the model, which knows the unit it
   counts, converts it. An integer stays an integer.
3. **Sums and differences.** A value may be `{"plus": [a, b]}` or
   `{"minus": [a, b]}` (Decimal.js `.plus`, `.minus`; `.negated()` is
   `{"minus": [0, a]}`), followed exactly wherever a value goes.

## What changed from v7, and why

A promise may now relate two rows (#39): no two holds of one seat are both
active. The IR carries what relates rows, and only that.

1. **`relations` on an entity**: its foreign keys to other entities, `{
   "field", "entity", "references", "optional", "at" }` (from Prisma's
   `@relation(fields: [...], references: [...])`, single-field ones;
   `optional`, left out when false, for a key that may be null). Only the
   entities a promise names a foreign key of, and the related ones below,
   list them; left out when empty.
2. **Which models are entities.** Besides models with a status enum and
   models a promise names, the models a relation a promise names points at,
   and, from those, the models their own relations point at (a seat's show):
   a lock on the parent row or a relation read through it needs their rows.
   They usually have no status and no fields: only relations.
3. **Relations are tracked fields.** A `create` gives each relation of the
   new row its value in `set`, and a write that changes one has it in `set`
   (a name, or `"?"` with an `uncovered` entry when the extractor cannot
   name it: a create's own result is not followed). The relation field
   counts too (`seat: { connect: { id } }` sets `seatId`), as does the
   `update` part of an `upsert`; a raw `UPDATE` sets every relation of the
   table to `"?"`; `connect` or `disconnect` from the side without the key
   is a nested write into the other model (`havoc`).
4. **`match` and `exact` on `read`.** A read's comparisons on relations (a
   plain value or `equals`) and on tracked numbers are kept in `match`, as a
   write's are. `exact` (left out when false) says the whole `where` is in
   `where` and `match`, for a read of no unique field of an entity with
   relations: then whether it finds a row is decided by the rows the model
   holds. A read with `skip`, `cursor` or `take` is never `exact`.
5. **`rows` and `row` in a promise.** A promise with two parameters lists
   their names in `rows`, and each field term says which row it is on
   (`{"field": "seatId", "row": "a"}`); foreign keys may be compared, for
   equality only, with foreign keys.
6. **A read a lock names its row through stays.** `FOR UPDATE` on the show
   by `seat.showId` keeps the read of the seat in the IR.

The model of a promise over two rows is described in
[`model.md`](model.md#several-rows).

## What changed from v6, and why

Real backends (#36) guard writes and name rows in ways v6 could not say, so
correct code came out as a false alarm. Each addition is a field that is
left out when it does not apply, and no earlier field changed meaning.

1. **`where: {"same_as": <bind>}`.** A write filtered by the status an
   earlier read saw (`where: { id, status: current.status }`) is a
   compare-and-set: it matches only while the row still has that status.
   v4 could only drop such a filter (`"any"`), which made every guarded
   webhook look like a race (case `20-order-cas-webhook`).
2. **`set_later` on an entity, and `sets` on a write.** A unique field with
   no default that no create sets has no value until a write gives it one
   (a provider's reference, recorded with the status that follows the
   call), so no run can find the row by it before that write (case
   `21-payment-provider-ref`). Anything that may give the field a value
   another way takes it off the list: a create that sets it, `data` the
   extractor cannot see into, raw SQL that writes the table, `havoc`. So
   does a lookup by it that may match a row with no value: only Prisma's
   unique `where` (`findUnique`, `update`, `upsert`) refuses a `null` or
   missing value, while `findFirst` or `updateMany` read `null` as `IS NULL`
   and drop an `undefined` filter, and an input may be either. A unique
   `where` that gives another unique field too drops an `undefined` one and
   finds the row by the other, and a field a relation stores its key in
   (`@relation(fields: [...])`) gets a value through `connect`, which no
   `data` names: neither is listed. A compound unique key (`a_b`, from
   `@@unique` or `@@id`) counts as another unique field.
3. **Enum fields in `fields`, and `{"label": ...}` values.** A promise may
   read an enum that is not the status as a discriminator (a ledger line's
   `type`, case `24-ledger-entry-type`). Such a field is in `fields` with
   `enum` and `values`; a create, a write, a filter and a test give it one
   of its values as a label, or name it on a read (`entry.type`), and the
   model holds the value's position in `values`.
4. **App-made ids are `generated`.** Not a new field: a unique field with
   no default is generated when every create gives it the result of a
   random id generator of a known package written in its own `data` (`id:
   uuidv7()`), and at least one does (case `22-order-uuidv7`).

## What changed from v5, and why

Leases (#46): a worker that writes the time it took a row owns it for a
while, and a later write must not take it over before then. The IR carries
time only where a lease names it, as it carries numbers only where a
promise names them.

1. **`times` on every entity**: the `DateTime` fields a lease names, in
   schema order (left out when empty). An entity a lease names also lists
   every required integer field in `fields`: the filters that fence a
   takeover compare them, and the promise does not name them.
2. **Every write of an entity a lease names** is in the IR, a `write` with
   no `to` and no `set` when it touches no tracked field: a run that lost
   the lease must not write the row at all. An `@updatedAt` field a lease
   names is set to `{"now": true}` by every create and write that does not
   set it.
3. **The clock in `set`.** A `create` or `write` sets a time field to
   `{"now": true}` (the instant the clock gives when the statement runs, from
   `new Date()` or `Date.now()`), to `null` (no instant), or to `"?"` (any
   instant, with an `uncovered` entry).
4. **`elapsed` conditions.** `{"elapsed": "<read>.<field>", "ms": n}`: at
   least `n` milliseconds have passed since the instant a time field of a
   read holds, by a clock read after the last statement before the test. It
   is how `Date.now() < job.leasedAt.getTime() + LEASE_MS` reads (negated),
   in any arrangement of `+`, `-`, `<`, `<=`, `>`, `>=`, `getTime()`,
   `valueOf()`, unary `+`, `new Date(...)` and `?? 0` (a `Date` plus a number
   is a string, and `stamp?.getTime()` with no `?? 0` may be NaN: both
   opaque). A field that holds no
   instant counts as long ago, as JavaScript's `null` (and `?? 0`) does in a
   comparison. Any other comparison of times is `"opaque"`, with an
   `uncovered` entry.
5. **Lease promises.** A promise holds either `holds` or `lease`: `{"field",
   "ms", "kind"}`, `kind` `after_expiry` or `fenced`. `lease<Job>('job-lease',
   (j) => j.leasedAt, LEASE_MS)` gives two of them, `job-lease/after-expiry`
   and `job-lease/fenced` ([model.md](model.md#leases)).

## What changed from v4, and why

A provider, a queue or a webhook has no code to read. v5 carries what
`anabasis.promises.ts` declares about one (#22): its outcomes, where the
code hears from it, and whether it is trusted. Additions only: an IR with
no declared provider is its v4 form with `"ir": 5`.

1. **`providers`.** Each declared provider: its `name`, the `entity` whose
   rows it acts on, its `outcomes` and `honest` (from `assume(p,
   'honest')`), at its declaration. What it did with a row is its phantom
   state; the database does not hold it.
2. **`callback` on a process.** The provider calls this entry point to
   report what it did: `row` names the row by the process inputs, and
   `outcome` is the input that carries the outcome.
3. **The `ask` operation.** A call of a function linked by `answers`: it
   asks the provider about the row `row` and binds its answer (an outcome,
   or nothing) to `bind`. It is not a database statement and is kept only
   when a condition tests its answer.
4. **`outcome` conditions.** `{"outcome": <name>, "in" | "not_in": [...]}`
   tests an answer bind or a callback's outcome input against outcomes;
   `null` in the list is no answer (`undefined`).
5. **Provider terms in promises.** `{"provider": <name>, "in" | "not_in":
   [...]}` tests what the provider did with the row; `null` is nothing yet.

## What changed from v3, and why

v3 spoke the language of the v1 stack: isolation levels were Prisma's names,
the lock on a computed key was Postgres' advisory lock, and two triggers were
named after a broker and a library. Each one is now a generic meaning, and the
adapter that supplies it is in the code (`crates/anabasis/src/adapter/`) and
in [Adapters](#adapters). The change is renames only: no corpus verdict,
location, state count or not-covered entry moved, and every `expected-ir.json`
is its v3 form with these applied.

| v3 | v4 | Why |
|---|---|---|
| `"ir": 3` | `"ir": 4` | the shape changed |
| `"isolation": "ReadCommitted"` (Prisma's names) | `"read_committed"` (the SQL standard's, snake case): `read_uncommitted`, `read_committed`, `repeatable_read`, `snapshot`, `serializable`, `unknown` | a level is the database's semantics, not the ORM's spelling. The level is the one the database runs: Postgres runs `ReadUncommitted` as `read_committed`, and has no `Snapshot` (`unknown`) |
| lock `"kind": "advisory"` | `"kind": "key"` | the meaning is "an exclusive lock on a key the code computes, held until the transaction ends"; `pg_advisory_xact_lock` is how Postgres supplies it |
| trigger `{"kind": "kafka", "topic": t}` | `{"kind": "message", "transport": "kafka", "channel": t}` | the model treats every delivered message alike; the broker is a label for the report |
| trigger `{"kind": "bullmq", "queue": q}` | `{"kind": "message", "transport": "bullmq", "channel": q}` | a job is a message on a queue |
| trigger `{"kind": "event", "pattern": p}` | `{"kind": "message", "channel": p}` | the same, when the framework does not say which transport |

Kept on purpose: `status` keeps its `enum` key (an enumeration is generic; it
names the type that lists the states), `fields` stays the integer fields a
promise names, and `uncovered` reasons still quote the code they point at
(`$transaction`, `pg_advisory_lock`): they describe the user's code, not the IR.

## What changed from v2, and why

Promises a user writes (M4) talk about counters and balances, so the IR
carries numbers now, but only the ones a promise names: they are the slicing
criterion.

1. **`promises`.** The promises of `anabasis.promises.ts`, each with its
   entity, its location and its expression (`holds`).
2. **Entities without a status.** A model a promise names is an entity even
   with no status enum: `status` is `null` and `states` is empty, and the five
   built-in promises do not apply to it.
3. **`fields` on every entity**: the `Int` fields some promise names (and,
   since v10, those a write's filter tests when the write changes what a
   promise names). Only these numbers are in the IR. A write that touches one of them (and not the
   status) is a `write` with no `to`; a create says the value of each.
4. **Integers in conditions and filters.** A comparison of integers the IR
   can name is a condition (`cmp`), and a write's filter on a tracked field is
   kept (`match`). Anything else about a number stays opaque or is dropped,
   which only adds behaviours.

## What changed from v1, and why

1. **`generated` on every entity.** Writing the generator showed that the
   model needs to know which unique fields have no value before the row
   exists. Point 3 above says a `FOR UPDATE` by `id` always finds the row when
   the id is `@default(uuid())`; v1 did not carry that fact, so the generator
   could not use it, and the fixed twin of case 02 raced in the model (a
   `FOR UPDATE` on a row not created yet locks nothing). `generated` lists the
   unique fields whose `@default` is drawn at random at creation (`uuid()`,
   `cuid()`, `nanoid()`, `ulid()`; not `autoincrement()` or `sequence()`, whose
   next value anyone can guess) and that no create in the code sets: a create whose `data` sets the field, or that the extractor
   cannot see into, takes it off, and so does code the extractor cannot follow
   (`havoc`), which may create rows with any id.

## What changed from v0, and why

v0 was a proposal written before the extractor existed. Writing the extractor
and the fourteen expected IRs forced these changes.

1. **`via` is the call stack, everywhere.** Every operation inlined from
   another function carries `via`: the call sites from the entry point down to
   the function that holds it, outermost first; it is left out when empty. v0
   used it on some helper operations only, and once as a string. Traces need
   the whole path, and a rule with exceptions cannot be checked.
2. **`wrapper` on `transaction`.** A transaction opened through a wrapper
   configured in `anabasis.toml` sits at the wrapper's call site and names it in
   `wrapper` (v0 put the name in `via`). The isolation level is read from the
   wrapper's own `$transaction` call.
3. **No `return`.** An early `return` leaves the function it is in, and after
   inlining that function is no longer visible in the IR: a `return` op would
   mean "leave the process" or "leave the transaction" depending on where the
   helper was inlined. The extractor restructures instead: whatever follows a
   branch that returns moves into the branches that do not, and `if c then []
   else [rest]` is written `if (not c) then [rest]`. `throw` stays: it ends the
   process wherever it is, and rolls back the transactions it leaves.
4. **`row` says which field and which value.** `{ "id": "event.orderId" }`, not
   `"event.orderId"`. A row is selected by a unique field, and the same value
   used as `id` and as `trackingCode` names two different rows. Values are
   names rooted at the process inputs and binds (see below), so the same name
   in two inlined helpers is the same value.
5. **Advisory key parts name the field.** `{ "row": "Account", "field": "id" }`
   instead of `{ "row": "Account" }`, for the same reason.
6. **Reads.** `read` has a `where` (a `findFirst` can filter on the status).
   `read_many` is a step of its own with a `bind`, at the point the code runs
   it; `for_each` refers to it by `source` and names the element in `bind`. In
   v0 the source sat inside the loop, which moved the read to the loop's start.
7. **`havoc`.** New: code the extractor cannot follow may create, write or
   delete rows of the entity, any number of times, with any status. A single
   `write` of `"unknown"` cannot stand for that: a tx handed to an unknown
   function may write twice.
8. **`uncovered` is `{ at, why }`**, deduplicated by location and reason.
9. **Empty `else` is left out**, and so is an empty `via` or an absent `bind`.
10. **Every recognized entry point is a process**, even with an empty body (for
    example a route that only enqueues a job). An empty body is a statement:
    "this runs and touches no status". Processes are sorted by `at`.

## Shape

```text
{ ir, entities[], processes[], transition_tables[], promises[], providers[], uncovered[] }
```

**Entity**: a kind of record (a table, a model) whose rows have a state field
taking one of a fixed list of values, or one a user promise names; the
data-access adapter says which records and fields these are. `status` gives
the state field, the name of the type that lists its values (`enum`) and its
location (`null` when the record has no state field); `states` lists the
values in order with their locations; `default` is the state a create gets
when it names none (or `null`); `terminal` comes from `anabasis.toml`;
`generated` lists the unique fields no run can know before a create made the
row (see "What changed from v1"), in schema order; `set_later` lists the
unique fields no row has a value in until a write gives it one (see "What
changed from v6"), in schema order (left out when empty); `fields` lists the
fields besides the status some promise names (and every required integer of
an entity a lease names), in schema order (left out when empty): `{ "name",
"at" }` for an integer, plus `"enum"` (the type's name) and `"values"` (in
order) for an enum, or `"type": "decimal"` and `"scale"` for a decimal that
keeps `scale` places; `times` lists the time fields a lease names, in schema
order (left out when empty); `relations` lists its foreign keys to other
entities (see "What changed from v7"); `keys`, on an entity whose rows a
promise counts or totals, lists the unique keys a create may collide on
(see "What changed from v13").

**Promise**: `{ "name", "entity", "at", "rows", "holds" }`, from
`anabasis.promises.ts`. `rows` (left out for a promise on one row) names
the two rows of a promise over two different rows. `holds` is `{"cmp": [a,
op, b]}`, `{"not": e}`, `{"and": [...]}` or `{"or": [...]}`, where a term is
`{"field": "<name>"}` (the status, a tracked field or a relation; with
`"row"`, on that row), an integer, a decimal literal (`{"dec": "0.5"}`),
or a status or enum value name, and `op`
is one of `=`, `!=`, `<`, `<=`, `>`, `>=` (the status and an enum field are
compared with one of their values, by `=` and `!=` only, and a relation
with a relation, by `=` and `!=`); or `{"provider": <name>, "in" |
"not_in": [...]}`, what that provider did with the row against its outcomes
(`null`: nothing yet; not in a promise over two rows). A term may also be
a count, an integer: `{"count": {"entity", "field"}}`, the committed rows
of `entity` whose foreign key `field` holds the row's id, or `{"calls":
{"target", "row", "match"}}`, the calls to `target` whose argument field
`row` holds the row's id and whose argument field `arg` equals the row's
field `field` for each `{"arg", "field"}` of `match` (at most one); neither
in a promise over two rows (see "What changed from v10").
**Promise**: `{ "name", "entity", "kind"?, "at", "rows"?, "holds" }`, from
`anabasis.promises.ts`. `kind` is absent for `promise` (the row at every
moment) and `"step"` for `step` (every step that changes what its model
holds of the committed row; it must hold when the row is the same before
and after). `rows` (left out for a promise on one row) names the two rows
of a promise over two different rows. `holds` is `{"cmp": [a, op, b]}`,
`{"not": e}`, `{"and": [...]}`, `{"or": [...]}` or `{"ever": e}`, where a
term is `{"field": "<name>"}` (the status, a tracked field or a relation;
with `"row"`, on that row: one of `rows`, or in a step, outside `ever`,
`"before"` or `"after"`), an integer, a decimal literal (`{"dec": "0.5"}`),
or a status or enum value name, or a count or a sum of related rows
(`{"count": R}`, `{"sum": R}`, in a promise over one row, outside `ever`;
see "What changed from v12"), and
`op` is one of `=`, `!=`, `<`, `<=`, `>`, `>=` (the status and an enum field
are compared with one of their values, or with themselves on the other row
of a step or of a promise over two rows, by `=` and `!=` only, and a
relation, which only a promise over two rows names, with a relation, by `=`
and `!=`); or `{"provider": <name>, "in" | "not_in": [...]}`, what that provider
did with the row against its outcomes (`null`: nothing yet; in a promise
over one row only, outside `ever`). `{"ever": e}` (from `ever(row, ...)`,
in a promise over one row) holds when `e` held on the committed row at some
moment since it was created, up to the moment the enclosing expression is
about (now, in a `promise`; the row before the step, in a `step`); inside
it, fields name that moment's row.

**Provider**: `{ "name", "entity", "outcomes", "honest", "at" }`, from
`anabasis.promises.ts`: an outside system that does one thing per row of
`entity`, at any moment, ending in one of `outcomes`, decided once. With
`honest`, its answers and callbacks say only what it already did; without
it, they may say anything. Left out when there is none.

A promise may also be `{ "name", "entity", "at", "lease" }`: `lease` is
`{"field": <time field>, "ms": <length>, "kind": "after_expiry" | "fenced"}`.

**Process**: an entry point that can run at any time, any number of times, with
any input, with up to N instances at once. `id` is `Class.method`, or the
name of an exported function (`object.member` for a member of an exported
object); two entry points may share one (`at` tells them apart). `trigger` says what starts it, for the
report; the model treats them all alike, which covers duplicate and
out-of-order delivery. The framework adapter finds them
([NestJS](#framework-nestjs)), and in generic mode also every exported
function and method that reaches the database ([generic](#generic-entry-points)):

| `kind` | Meaning | Fields |
|---|---|---|
| `http` | a request | `route`: `"POST /orders/:id/ship"` |
| `message` | a message or job delivered from outside | `channel` (a topic, a pattern, a queue, or a configured decorator's argument/method name); `transport` (`kafka`, `bullmq`, or the configured decorator name), left out when the framework does not say |
| `cron` | a schedule | `schedule`: the expression, or the name of a constant for it |
| `exported` | generic mode: an exported function, or a method of an exported class, that reaches the database; what calls it is unknown | none |

The trigger also says what found the entry point: `exported` is generic
mode's, every other kind the framework adapter's. The check report lists
each entry point with it (`entry_points[].found_by`: `framework` or
`generic`).

`body` is the code that runs, with services, helpers and wrappers inlined.
`callback` (left out when absent) is `{ "provider", "row", "outcome" }`: the
provider calls this process to report what it did with the row `row`, and
the input `outcome` carries it. The extractor writes it only when both are
plain parameters of the method (or properties of one); otherwise the link
is listed in `uncovered` and the process stays adversarial.
`delivery` (left out when absent) is `{ "entity", "param", "filter", "at" }`:
the process runs only for a row of the outbox `entity` that a committed
transaction created and `filter` matches, with that row's fields in its
first parameter `param` (see "What changed from v10").

**Transition table**: a module-level `const` whose name ends in `_PREDECESSORS`,
mapping each status to the statuses it may come from (a TypeScript
convention, not a library's). `entity` comes from its
`Record<XStatus, XStatus[]>` type when `XStatus` is
a database enum, and otherwise from the keys (`Partial<...>`, an enum of
the code that mirrors the database's, with keys written `[XState.PAID]`); `predecessors`
lists the statuses in enum order, and a status the table has no entry for
(a `Partial` one, read with `?? []`) has none. A table the extractor cannot
read is listed in `uncovered`.

**Uncovered**: `{ "at": "file:line:col", "why": "...", "exact"?: true }`.
`exact` is omitted when `false` (the conservative default) and set to `true`
only when omitting the construct from the IR matches database runtime semantics
(see "What changed from v17").

`at` is always `file:line:column`, relative to the project root, 1-based, with
the column counted in characters. For a statement it is where the call starts
(after `await` and `return`); for `if` the keyword (a `case` keyword for a
`switch` arm, the start of a `?:` or `&&`); for a process the method, after its
decorators.

## Operations

Each database operation is one statement: one atomic step another run can
interleave with. The last column says what supplies it in v1; the adapters'
tables below give the details.

| `op` | Fields | Meaning | v1 source |
|---|---|---|---|
| `create` | `entity`, `status`: `{ "default": true }`, a status, or `"unknown"`; `set`; `tags` (an outbox row's text fields a delivery filters on, set to a literal); `on_conflict`: `"skip"`, or left out for `"throw"` | inserts one row; when a unique key of it is taken, fails or (with `"skip"`) inserts nothing and goes on | Prisma `create`, `upsert`, `createMany` (one per row) |
| `read` | `entity`, `row`, `where`, optional `match`, optional `exact`, `bind`, `on_no_match` | reads one row | Prisma `findUnique`, `findFirst` |
| `read_many` | `entity`, `where`, `bind` | reads the rows a loop walks | Prisma `findMany` |
| `write` | `entity`, `row`, `where`, optional `match`, optional `to`, optional `set`, optional `sets`, `on_no_match`, optional `bind` | updates the rows it matches | Prisma `update`, `updateMany`, `upsert`; a raw `UPDATE` (Postgres) |
| `lock` | `kind`: `row` (with `entity`, `row`, optional `throws`) or `key` (with `key`) | an exclusive lock held until the transaction ends; outside a transaction it waits and holds nothing after its statement | Postgres `FOR UPDATE`, `pg_advisory_xact_lock`; an `update` changing nothing tracked |
| `transaction` | `isolation`, optional `wrapper`, `body` | its statements' locks and rollback, at a level | Prisma `$transaction(fn)`, configured wrappers |
| `if` | `cond`, `then`, optional `else` | a branch | TypeScript `if`, `?:`, `&&`/`\|\|`, `switch` arms |
| `for_each` | optional `source`, `bind`, `body` | a loop | TypeScript `for ... of` |
| `throw` | | ends the run, rolling back the transactions it leaves | TypeScript `throw` |
| `block` | `label`, `body` | its body; a `leave` of its label goes on after it. `at` is where the code that joins is: the function, the `try`, the loop or the labeled block | where two paths join after a `return` or a catch |
| `leave` | `label` | goes on after the block around it with this label; never out of a loop or a transaction. `at` is its block's | `return`, `break`, `continue`, a catch taken |
| `aggregate` | `entity`, `where`, optional `match`, optional `sum`, `bind` | reads how many rows match, or the total of `sum` over them | Prisma `count`, `aggregate({ _sum })` |
| `havoc` | `entity`, `fields` (optional) | anything may happen to rows of the entity; with `fields`, only those fields of rows that exist may change, to any value, any number of times (a write summary) | what the extractor cannot follow; work started with `void` |
| `ask` | `provider`, `row`, `bind` | asks a provider about one row; `bind` is its answer, or nothing. Not a statement | a call of a function `answers` links |
| `claim` | `entity` (any model), `key`, `bind` | inserts one row unless its unique `key` exists; `bind` says whether it inserted | `createMany({ data: [{ key }], skipDuplicates: true })` |
| `call` | `target`, `args` | a call some promise counts, with the argument fields it reads. Not a statement | a call of a function `calls` names |

Every operation also has `at`, and `via` when it was inlined.

- `row` is `"*"` (whatever rows the filters match: a bulk `updateMany`, raw
  SQL) or `{ "<unique field>": "<name>" }`. `"?"` as the name means the
  extractor could not name the value; it equals nothing.
- `where` is what the statement's filter says about the status: `"any"`,
  `{ "in": [...] }` or `{ "not_in": [...] }`. The data-access adapter maps its
  filter forms onto these; a filter on something the IR does not track is
  dropped, which only matches more rows. On a `write`, `{ "same_as": <bind> }`
  asks for the status the read `bind` saw: a compare-and-set, given only when
  nothing else in the filter speaks of the status. It matches only when that
  read saw the row the write names and the row still has that status; when
  the read saw another row (or none), it says nothing.
- `sets` on a `write` lists the entity's `set_later` fields its `data` gives
  a value (left out when empty).
- `to` is a status or `"unknown"`; a write that leaves the status alone has
  none (it is in the IR for a tracked field it sets).
- A **value** is a number: an integer, a decimal literal (`{"dec":
  "10.5"}`), a sum or difference of two values (`{"plus": [a, b]}`,
  `{"minus": [a, b]}`), or a name (see below) of a number: an input
  (`"qty"`, `"body.amount"`), a tracked field of a read (`"product.stock"`)
  or of an element of a list the IR does not track. `"?"` is any value. A
  value of an enum field is `{ "label": "<value>" }`, or the name of such a
  field of a read (`"entry.type"`).
- `set` on a `create` gives every tracked field of the new row its value:
  what the statement says, else the schema's integer default, else `"?"`. On
  a `write` it gives each tracked field the write touches a value,
  `{"add": v}` or `{"sub": v}`; anything else, and anything the extractor
  cannot evaluate, is `"?"`, with an `uncovered` entry. A time field is set to
  `{"now": true}`, `null` or `"?"` (on a `create`: what the statement says,
  else `{"now": true}` for `@default(now())`, `null` for an optional field
  with no default, else `"?"`).
- `match` is what a write's or read's filter says about tracked fields and
  relations: `[{"field", "op", "value"}]`, all of which the row must
  satisfy; a comparison left out only matches more rows. `exact` on a read
  says nothing was left out (see "What changed from v7").
- `on_no_match` is `"throw"` (the statement fails when no row matches) or
  `"noop"` (it does nothing).
- `isolation` is the level the transaction runs at, in the SQL standard's
  names: `read_uncommitted`, `read_committed`, `repeatable_read`, `snapshot`,
  `serializable`, or `unknown` when the extractor cannot read it. The
  data-access adapter reads the level the code asks for, and the database
  adapter says which level it gets (its default when the code asks for none,
  and a stronger level when the database runs a request so). Only
  `serializable` changes the model (one atomic step that may abort); every
  other level, `unknown` included, lets each statement be its own step, the
  weakest.
- `for_each` runs its body any number of times, zero included; with a `source`,
  an element that is the tracked row matched the `read_many`'s `where` when it
  ran. `break` and `continue` end an iteration, which "any number of times"
  already covers; with a label (`break outer`, also through `a: b:`), they end
  an iteration of the loop the label names, or leave the labeled block; a
  plain `break` passes labeled blocks by.
- `key` is `"unknown"` or `{ "fn": <function or null>, "parts": [...] }`: the
  parts concatenated, inside the function the database adapter found around
  them (`hashtext` in Postgres; compared, never evaluated), a
  part being a string or `{ "row": <entity>, "field": <field>, "value": <name> }`:
  the value of that field of the row named `value` in this process (the same
  name as in a `row`). A part becomes a row part only when exactly one
  (entity, field) of the same process selects a row by that value; otherwise
  the key is `"unknown"`, which conflicts with nothing. Two keys of different
  processes are equal when `fn`, the texts and each part's `row` and `field`
  match and the named rows are the same row; inside a process, a lock protects
  only statements on the row its key names.

**Names.** A value the IR refers to is a name rooted at a process parameter
(`id`, `event.orderId`, `job.data.trackingCode`) or at a bind (`order`,
`due[].id`). Within one run of a process, the same name is the same value; a
name rooted at a loop element or at a bind made inside a loop is new in every
iteration. Binds are named after the variable in the code, with `#2`, `#3`
added when a name repeats in a process; a loop element destructured in place
is named after its source (`due[]`).

**Conditions.** `cond` is `"opaque"` (depends on data outside the model, so both
branches are possible), `{ "status": <bind>, "in" | "not_in": [...] }`,
`{ "matched": <bind> }` (the read found its row, or the write matched one),
`{ "cmp": [a, op, b] }` (two values, never two literals, compare so),
`{ "elapsed": <read>.<time field>, "ms": n }` (see "What changed from v5"),
`{ "outcome": <name>, "in" | "not_in": [...] }` (an `ask` answer or a
callback's outcome input is one of those outcomes; `null` is no answer), or
`and` / `or` / `not` of those. A test of what a provider said is a condition
only through a declared link (`answers`, `callback`); anything else about a
string stays opaque. A `cmp` appears only when the project tracks a
numeric field; an equality needs a literal or a tracked field on one side
(two inputs compared for equality are as often strings as numbers). A tracked
enum field is compared only with one of its labels, by `=` (`!==` is a `not`
of it); anything else about it is `"opaque"`. A field of
a read that found no row makes a `cmp` false and its negation true
(`p?.stock < qty` is false), so a negated `cmp` stays a `not`. Negations are pushed down to the atoms (a
negated status test flips `in` and `not_in`), tests of the same bind are
merged, and one `"opaque"` stands for all of them in an `and` or `or`. A
status test on a read that found no row sees no status: `in` is false and
`not_in` true (in the code, `order?.status !== X` is true; without `?.` the
access throws, which ends the same way for the guard).

### Constant tables

A module-level object whose values are plain data (strings, numbers,
booleans, and arrays and objects of them) and that nothing changes, directly,
through a local alias or a destructured copy of one of its parts, through
a callback that receives one (`forEach`, `map`), through any method that
does more than read it (`valueOf()` hands it out, `__defineGetter__` changes
it), or through a direct `eval` in a file that imports it, is a table (a module-level alias may be
exported, so it counts as a change): `OUTCOME_STATUS`,
`NEXT_STEPS`. An index by a literal or an enum member folds to that key's
value. An index by a name the IR does not hold (an input, a field of a read)
splits the rest of the enclosing block on the key: one opaque `if` per key of
the table, at the index, each branch running the rest of the block with
every lookup by that same name folded to the key's value. Two tables indexed
by the same name stay tied, and so does a later test of what they returned.
A TypeScript type is no promise at run time, so one more branch takes a key
the table lacks. There the lookup is `undefined`, or a member of
`Object.prototype` when the key is `constructor` or `toString`: never one of
the table's values, but not surely `undefined` either, so a test against
`undefined` is opaque, and reading a property of it may throw (unless
through `?.`). Prisma leaves a field set to `undefined` alone (that
write has no `to`) and rejects a function, which fails the statement, a
failure the model already has. Only a key the database guarantees goes
without that branch: a required status, or a required enum field, of a read
with no `select` or `omit`, whose every value the table has. A default
(`status = X` in a parameter or a destructuring) takes such a lookup as
either the default or not; on any value that may be `undefined` (an input
too), what evaluating the default runs is under an opaque `if`. A binding that outlives the split block (a
`var`) is afterwards any of the values the branches left it.

An input tested by a `case` or a `===` on a string (`switch (body.status) {
case ReservationState.CANCELLED: return this.move(id, body.status); }`,
`if (event.state === 'CANCELLED')`, or the `else` of a `!==`) is that string
inside the branch where the test holds, until the first thing that may run
code: a call, `new`, `await`, an assignment, the end of a statement. In
practice it is narrowed in the arguments of the branch's first call: a
lookup by it there is that key's value, as with a literal key, and a write
of it writes that status, also in the function it is handed to. What is
narrowed is the path as written (`body.status`: a binding and static
properties), in that function and outside any loop entered since, while it
still evaluates to the input it was tested as. A copy with a default
(`const { status = X } = body` narrows `status`, not `body.status`), a row
found by the input (`found?.id`), a property the code writes anywhere
(through `this` too) or that a getter or setter defines, and any later use
keep their value (#126). A loose `==` narrows nothing, and neither does a
test of a field of a read.

On the way, an equality of two constants (`"DONE" === "DONE"`, `undefined
=== "DONE"`) is decided, and an `if` or `?:` on it runs one side only; a
`for ... of` over a constant array runs its body once per element; after
an iteration that may `break` or `continue`, the rest of the loop is under an
opaque `if` (it may run or not: more runs than the code has, never fewer). Splits nest at most three deep, on tables of at most sixteen keys,
and an unrolled array has at most sixteen elements; past that, or on a
table the extractor does not trust, the lookup is an unknown value, with the
`uncovered` entry that brings.

## What is in the IR

The IR keeps what can change which status steps run, and nothing else:

- every `create`, `write` and `havoc` of a tracked entity; writes that touch
  neither `status` nor a tracked field are not in it, and neither are
  statements on models that are not entities (except writes nested into a
  tracked one);
- a `read` or `read_many` only when something depends on it: a condition on its
  status, its match or a tracked field of it, a value a create or write uses,
  or a loop over its rows;
- locks (a transaction that only locks and reads is dropped);
- an `if` only when a branch keeps something; a `for_each` or `transaction`
  only when its body writes;
- a `throw` only when a status step can follow it or it is inside a
  transaction (its rollback matters); a `throw` at the end of a process outside
  any transaction only ends it early.

## Not understood

Each of these becomes the operation shown plus an `uncovered` entry. The
TypeScript patterns (loops, `try`/`catch`, dynamic dispatch, values changed in
memory) are the core's; the rows that name a Prisma call, raw SQL or a
decorator are what the Prisma, Postgres and NestJS adapters do with what they
cannot map, and another adapter lists its own.

| Pattern | IR |
|---|---|
| `data` the extractor cannot see into, a status it cannot evaluate | `write`/`create` of `"unknown"` |
| a value of a tracked field it cannot evaluate (arithmetic, a call, `multiply`, a spread) | that field set to `"?"` |
| a `Date` changed in place anywhere in the project (`setTime`, `setHours`, ...): no instant the code holds is trusted | every comparison of times `"opaque"`, every written instant `"?"` |
| an instant written into a lease's time field that is not the clock or `null` (a value from the request, `new Date(Date.now() + n)`) | that field set to `"?"` |
| a comparison of times other than the clock against one time field of a read plus a constant (two fields, a time from the request, equality, scaling), or with a clock read before a statement that runs before the comparison (in a loop, before the iteration) | `"opaque"` |
| raw SQL `UPDATE` on a tracked table | `write` of `"unknown"` to `"*"`, every tracked field `"?"` |
| other raw SQL writes, SQL built at run time or from fragments (`Prisma.raw`, `Prisma.join`), `CALL`/`DO` | `havoc` |
| a model or method picked at run time (`prisma[model]`, `prisma.order[method]`) | `havoc` |
| a function picked at run time from values that reach the database (`handlers[kind](id)`) | `havoc` of every entity |
| statements started together: two or more under `Promise.all`/`allSettled`, any under `race`/`any` (it settles while they run) | `havoc` of every entity |
| the client or a tx handed to a function the extractor cannot read, or a callback that reaches the database handed to a library (`Promise.all(ids.map(...))`) | `havoc` of every entity |
| a call on an injected interface or abstract class whose implementations reach the database | `havoc` of every entity |
| `try`/`catch` that declares a `var` in the `try`, gives the catch parameter a default, has a `finally` that reaches the database or leaves early, or whose `try` holds a transaction that asks a provider or makes a counted call (both stay after its rollback); every other `try`/`catch` is modeled (see the TypeScript patterns below) | `havoc` of every entity |
| a configured ambient wrapper whose body is not a shape modeled (see the Prisma adapter), or one called inside a transaction another wrapper keeps in another store | `havoc` of every entity |
| the hooks an ambient wrapper runs after its commit, when code the extractor does not follow (a havoc inside the transaction, a call that is handed the queue or the context) may have queued some | `havoc` of every entity, after the transaction |
| a method two project subclasses of the client declare (`client.touch()`) | `havoc` of every entity |
| `while`, `for (;;)`, `for ... in` around database work | `havoc` of every entity |
| recursion that reaches the database | `havoc` of every entity |
| `delete`, `deleteMany`, `createMany` whose `data` is not written out row by row, other model methods | `havoc` |
| a nested write into a tracked model through a relation | `havoc` |
| a `data` the extractor cannot see into (a body, a spread of one) | `havoc` of every tracked model reachable through relations; when it surely lacks some relation field (the rest of `const { lines, ...rest } = order`, case `122-order-domain-save`), only of what the relation fields it may hold reach; when key-set narrowing (#57, case `57-order-dto-nested-write`) proves a finite set of runtime keys containing no relation field of the target model (a concrete NestJS HTTP `@Body()` DTO class under unconditional `ValidationPipe({ whitelist: true })` with `@ValidateNested` + `@Type` for nested DTOs, an unescaped internal scalar domain model `new SomeModel(...)`, or a pure closed literal / `.map` projection), no spurious related-entity havoc is emitted |
| a statement on the client inside a transaction (it runs outside it) | `havoc` |
| an object or array changed after it was built (`list.push(...)`, `delete where.status`), handed to other code, or copied while it holds other objects | treated as unknown: a `data` becomes a write of `"unknown"`, a filter `"any"`, a list in a test `"opaque"`. Handed to a function or a static or object-literal method of the project that neither changes the parameter that receives it nor hands it on (a mapper, a predicate such as `isPaid(order)`), it stays known. The function must have a body, be declared once and not reassigned, and not read `arguments` or call `eval` (default values of its parameters included). A method of a `const` object literal counts only when every reference to that object, in its file and in the files that import it, reads one of its members (an alias, an argument or a write may replace the method), no file loads its module with `import()`, and the object has no method that reads `this`, no getter or setter and no property with a computed name. A static method of a class never counts: there are too many ways to replace one. A method that calls back with the value (`forEach`, `map`, `reduce`, ...) hands it on, and a file that calls `eval` keeps nothing known |
| a property written in memory anywhere in the project (`x.status = ...`, `delete x.id`), or any property written through a computed key, `Object.assign` or `Reflect.set` into an object that may be a read or an input (anything but `this` in a class and a local bound once to a new object, array or collection: `{}`, `[...items]`, `new Map()`), or a read or input handed to code that may change it | values of that property are not trusted: a status test becomes `"opaque"`, a row name through it `"?"`, an object that could gain it unknown. Handing out a field of an input (`log({ id: event.id })`) changes only what lies below it: `event.id` and `event.type` keep their names, `event.id.x` does not, and `event.id` still names a row but is no longer a number (it may be an object changed in place); a field of a read handed out (a `Decimal`, a `Date`) is itself unknown after. Calling a method the extractor does not follow on a read or an input hands it out as `this` (a built-in method that only reads is exempt while no code assigns a property of its name) |
| a class field the code assigns anywhere (`this.step = ...`, `this.step++`), instance or static; any field of a class that hands `this` to a call (`set(this, 'step', 1)`, `new Helper(this)`) or writes it through a computed key or `Object.assign(this, ...)`, and of every class that extends it or that it extends (a parent the extractor cannot name, such as a mixin's result, may be any class), when that happens in a constructor, a field initializer or a static block of a class that extends nothing (anywhere else, in another method, in a decorator or under a parent class whose constructor may return any object, `this` may be anything, and so is any property of anything); any field of every class once `this` outside a class is handed out or a writer like `Object.assign` is taken as a value | not its initial value: unknown (a database handle it starts with is kept); a method of the client subclass is then not followed |
| a value chosen at run time (a `?:`, a `??` fallback, a reassignment) that may be the client, a delegate or a function that reaches the database | `havoc` of every entity when called |
| a `$transaction` started inside another one (it runs on its own connection) | `havoc` of every entity |
| database work whose promise is not awaited where it starts (`const p = prisma.order.update(...)`, no `await`), but for the `void` of a method below | `havoc` of every entity |
| `void this.service.method(args)` outside every transaction, the method a class method called on an injected instance with plain data as arguments (no function, instance or class) | its write summary, at the call: per entity its reachable statements change, a `havoc` with the tracked `fields` its writes set, or a plain `havoc` when they may create or delete rows or run code the extractor does not follow; computed once per method, with every argument any value, and anything when the method calls code it loses track of whose callee comes from its own values (a parameter, a local, `this`, a computed key); listed as not covered when it names a field (when the work runs is not modeled). A `void` inside a transaction, of a closure, or with a callback that reaches the database stays the row above |
| a raw SQL lock (`FOR UPDATE`, advisory lock) the extractor cannot read, or taken outside any transaction | nothing (`uncovered` only); an `update` taken as a row `lock` outside a transaction stays in the IR and holds nothing after its statement |
| a Prisma client extension | modeled as plain queries (`uncovered` only) |
| a method or function field with a decorator v1 does not read (`@OnEvent`, `@Interval`, `@Process`, ...), a lifecycle hook, or module-level code (including callbacks it hands to `setInterval` and the like), that reaches the database | nothing (`uncovered` only, at the method) |
| a write no recognized entry point reaches | nothing (`uncovered` only) |

## Adapters

The IR above is generic. Three kinds of adapter translate a stack into it,
each in a module of its own under `crates/anabasis/src/adapter/`:

| Kind | Question it answers | v1 | In the code |
|---|---|---|---|
| framework | where the entry points are, what starts each one, and which providers the container injects for a token into a class | NestJS | `adapter/framework.rs`, concrete `Framework` reading NestJS names from one static table (generic mode is a flag on it) |
| data access | which records, state fields and unique fields exist; which values are its client; which calls read, write, lock or open a transaction; which database the project uses | Prisma | `adapter/prisma/` (the schema reader, the datasource, and `table.toml`, the data-access table), read directly by `adapter/table/` (`TableAccess`): a library's calls are data, in the format of [the data-access table](data-access-table.md) |
| database | what a raw statement, an isolation level and a failed statement mean under concurrency | Postgres | `adapter/postgres.rs`, behind the `Database` trait |

The generator and the checker read only the IR, so they know no adapter; the
trace reader of `anabasis conform` reads what the Prisma instrumentation wrote
and asks the database adapter what a raw statement and a failed one mean.

The interpreter in `extract/` knows none of the three by name. A value the
data-access adapter made (its client, a model accessor, its namespace
object) hands every call on it back to the adapter, which evaluates the
arguments with the interpreter and emits the generic operations; the safety
nets ask the adapter which calls look like its own by their shape alone. An
injected parameter or field asks the framework adapter which providers the
container gives for its token (from `@Inject(TOKEN)`, else its type) into
that class: a set, nothing, or "cannot say". A set of one is that provider;
a set of several is a choice the code does not show, and a call through it
runs each provider as an alternative (an `if` with an opaque condition per
alternative). When the adapter cannot say, or a provider is one the
extractor cannot build (a `useValue`, a `useFactory`), the declared type
decides, as before: a class is an instance of itself, an interface or
abstract class makes `havoc` where a call through it reaches the database.

Every adapter keeps the contract. A meaning it maps a feature to must allow
at least every behaviour the real stack has (Postgres' `REPEATABLE READ` may
be recorded as `repeatable_read`, which the model runs like
`read_committed`, never as `serializable`). What it cannot translate becomes
`havoc` or an `uncovered` entry, as in [Not understood](#not-understood). A
stack with no adapter is refused, not approximated: a Prisma schema whose
datasource is not Postgres is an error naming the provider, because another
database's isolation and locks checked with Postgres' rules could pass code
that races. No new per-framework or per-ORM adapter is planned
([roadmap](roadmap.md#no-per-framework-adapters)).

### Generic entry points

With `[entry_points] mode = "generic"`, no framework adapter is needed.
These are the shapes generic mode reads, each an entry point with the
`exported` trigger:

- an exported function (`export function`, `export const f = () => ...`,
  `export default`, `export { f }`, an exported `const` bound to another
  function of the file);
- a public method of an exported concrete class, its own or inherited,
  static or not (`this` is the class in a static one), and a public
  function field of one (`cancel = async (id) => ...`);
- a function member (`key: () => ...`, `key: function () {...}`) of an
  exported object literal; `this` in a `function` member may be anything
  that reaches the database.

Each one is run; it is kept when its code reaches the database by the
syntactic scan, or when its run did something (a statement, a `havoc`, an
`uncovered` entry): the scan never drops one alone. A parameter is what
its declared type says. One that holds database access (an instance of a
project class that reaches it, the client, an interface some project
class implements) is that value, as an injected dependency is. Plain data
(primitives, literals, `Date`, arrays and object types of those, project
interfaces, aliases and classes that do not reach the database) is an
input. Anything else (no type and no default, `any`, a union holding a
class, an object type holding one, destructured or not) may reach the
database: a call through it is a `havoc`, listed in `uncovered`.

Exported code holding functions in any other shape (a method shorthand
`{ async go() {} }`, a nested object, a function handed to a call such as
`export const h = wrap(async () => ...)`, a class expression, an alias of
an overloaded function, a public class field that may hold a function
such as `cancel = doCancel`) is not read: it is listed in `uncovered`, and
what it does is in the model only where an entry point calls it. Private
methods (`private`, `#name`) and abstract classes are left out: their code
runs only inside the entry points that call it.

The NestJS table in `adapter/framework.rs` stays a precision layer underneath: a method it
recognizes keeps its route, topic or schedule, and its dependency
injection still resolves what an instance holds; elsewhere a constructor
parameter is an instance of its declared class.

Code that reaches the database from nowhere exported (a handler written
inline in `router.post(...)`, a `setInterval` at the top of a file) is no
entry point. The last safety net lists its writes in `uncovered` when no
entry point reaches them; when one does, only the runs of that entry point
are in the model, so what the unexported code adds by calling the same
write differently is not.

### Framework: NestJS

All NestJS-specific names (packages, decorators, HTTP verbs, lifecycle hooks,
module metadata keys, provider keys, metadata writers, `forwardRef`,
`Transport.KAFKA`, BullMQ's `process`) live in one static table in
`crates/anabasis/src/adapter/framework.rs`; the parsing and container
resolution code reads from that table and names no framework itself.

| NestJS | IR trigger |
|---|---|
| `@Controller(prefix)` + `@Get`/`@Post`/`@Put`/`@Patch`/`@Delete`/`@Options`/`@Head`/`@All` `(path)` | `http`, `route`: `"POST /prefix/path"` |
| `@EventPattern`/`@MessagePattern(pattern)`, with `Transport.KAFKA` somewhere in the app | `message`, `transport`: `kafka`, `channel`: the topic |
| the same on another transport | `message` with no `transport`, `channel`: the pattern |
| `@Processor(queue)` (`@nestjs/bullmq`, `@nestjs/bull`) and its `process` method | `message`, `transport`: `bullmq`, `channel`: the queue |
| `@Cron(expression)` | `cron`, `schedule`: the expression, or the `CronExpression` member |
| any named-imported method decorator listed in `[entry_points] decorators` (`anabasis.toml`, #59) | `message`, `transport`: the decorator name, `channel`: its string/`{ name }` argument, first argument text, or method name |

Services injected by class are inlined like any helper. Dependency
injection follows the `@Module` graph: a class the container builds in a
module (a class provider, `useClass`, a controller) gets, for a token, that
module's own providers, else those its imported modules export (following
re-exports), plus those of `@Global()` modules; a class in several modules
gets every one of them. The graph says nothing, and the declared type
decides, for a class no module holds (a factory may build it), for a token
whose provider is `useExisting`, `useValue` or `useFactory` (not followed
yet), for a field without `@Inject` (the code fills it; `@Inject()` with no
token injects it by its type), for a class the code of a
`useValue` or `useFactory` provider names, directly or in the instances a
constant it names holds (it may hand out its own instance, which the
framework runs too), for a class the project names as a value anywhere
but inside `@Module` or `@Inject` metadata, as a parent class or as the
object of a static member (a class built with `new` is code's, not the
container's) (a guard in
`@UseGuards(...)`, middleware in `consumer.apply(...)`, a class held in a
constant or handed to a package's module or to the bootstrap): the
framework or the code may build it elsewhere, for a parameter with a decorator other than `@Inject`, `@Optional`,
`@Self`, `@SkipSelf` or `@Host` (the project's own `@InjectRepo()` or a
package's `@InjectRepository()` may name another token), for a constructor
parameter of a parent class when a subclass has a constructor of its own
(`super(...)` passes it), and when part of the graph cannot be read: a
spread of providers, an import, export, `useClass` or controller it
cannot resolve (an export
written as `{ provide }` exports its token), a value or factory provider
whose code calls anything, a class decorator that may declare a
module the adapter cannot read (an alias or re-export of `@Module`), a
package call handed a module of the project (`ConditionalModule.registerWhen(OrdersModule, ...)`), an
import that is not a module it reads (one through a
barrel's `export *` included), a module class with a static method or a
parent class (it can build dynamic modules). A token imported from a package (`APP_GUARD`) is a token like any
other, and dynamic modules of packages (`ConfigModule.forRoot()`) are
assumed not to bind the project's own tokens. Methods with other
decorators (`@OnEvent`, `@Interval`, `@Process`, ...) are not entry points
unless their imported name is listed under `[entry_points] decorators` in
`anabasis.toml` (plain identifier names without `@`, no duplicates; built-in
NestJS decorators take precedence on collisions, and unimported, default-,
namespace-member, or field decorators stay fail-closed in `uncovered`).
Lifecycle hooks (`onModuleInit`, `onApplicationBootstrap`, `onModuleDestroy`,
`beforeApplicationShutdown`, `onApplicationShutdown`) are not entry points:
the database work they reach is `uncovered`.

### TypeScript patterns

Some patterns are the core's, not an adapter's, since they are plain
TypeScript:

| TypeScript | IR |
|---|---|
| `try { ... } catch (e) { ... }` whose `try` block reaches no database statement (no Prisma call, no function that makes one, no call that is handed a client) and does not `return`, `break`, `continue` or declare a `var`, and whose catch parameter has no default value | the catch body under an `if` with an opaque condition, at the `catch`; the caught error is an unknown value. What the `try` would emit (tests, throws, returns) leaves the IR: a throw in it goes to the catch, and the catch may run before any of it. Locals the `try` assigns are unknown afterwards, as every local assigned after its declaration is. Case `26-payment-provider-catch` |
| `try { ... } catch (e) { ... }` whose `try` block can reach the database or leaves early, with no `var` in the `try`, no default in the catch parameter, and a `finally` (if any) that reaches no database statement and does not leave early | the catch is taken from every place an exception can leave the `try`: an `if` on an opaque condition, at the `catch`, before each statement, before each `return`, `break` or `continue`, and at the end, holding the catch's operations; what follows the `try` runs after either path. A `throw` in the `try` takes the catch. A statement that fails did nothing, which the place before it stands for. Outside a transaction what ran before stays. A transaction the exception leaves rolls back, so the catch is taken where it began: an opaque `if` before the `transaction` with the catch, after a `havoc` of each entity the transaction havocs (code the extractor does not follow may have committed on another connection); the transaction's tests, like its writes, are undone with it, and a `throw` inside it stays a `throw` (the run stopping there). A catch that rethrows is a run that stops after its statements. A transaction that asks a provider or makes a counted call keeps them after its rollback, which this path would lose: the whole `try` is `havoc` then. When the `try` or its catch has a `return`, `break` or `continue`, or the `try` is inside another or holds one, those places would each need a copy of what follows the `try` (and of every such `try` after or around it, #111): the same runs are written `if opaque [the body, a `throw` taking the catch] else [the body cut short before any statement, `return`, `break` or `continue`, at a `throw`, or at a rolled-back transaction; the catch]`, and an inner `try` written so passes the outer catch only through its own. Case `99-order-consumer-catch` |
| a `try` whose catch parameter has a default value | `havoc` when the statement reaches the database (see [Not understood](#not-understood)) |

### Data access: Prisma

| Prisma | IR |
|---|---|
| a `model` with a field `status` typed by an `enum` | an entity; `status` names the field and the enum, `states` its values, `default` its `@default` |
| a `model` a user promise names | an entity (with `status: null` when it has no status enum) |
| `Int` fields a user promise names | `fields` |
| `Decimal` fields a user promise names | `fields` with `"type": "decimal"` and the `scale` of `@db.Decimal(p, s)` (`@db.Money`: 2; none: Prisma's `Decimal(65, 30)`); `@db.Decimal` with no arguments has no scale, and a promise naming it is an error |
| `new Prisma.Decimal(x)`, `Prisma.Decimal(x)` | the value `x`; a decimal string or number is a literal |
| `.lt`, `.lte`, `.gt`, `.gte`, `.eq` and their long names on a tracked `Decimal` field or a `Prisma.Decimal`; `.isZero()`; `.isFinite()`, `.isNaN()` | `cmp` (`isZero`: `= 0`; `isFinite`: `x = x`, false only on NaN; `isNaN` its negation). `.isNegative()` and `.isPositive()` are `"opaque"`: Decimal.js calls `-0` negative, and the model has one zero |
| `<`, `===` and the other JavaScript comparisons on a Decimal.js object | `"opaque"`: they compare its text or its reference, never its number |
| `.plus` / `.add`, `.minus` / `.sub`, `.negated()` of two numbers the IR can name | `{"plus": [a, b]}`, `{"minus": [a, b]}` (`negated`: `{"minus": [0, a]}`) |
| any other Decimal.js method (`.mul`, `.div`, `.mod`, `.abs`, `.toDecimalPlaces`, ...), `Number(d)` | a value the extractor does not follow: `"?"` with an `uncovered` entry where a write uses it, `"opaque"` in a test |
| `enum` fields (not the status) a user promise names | `fields`, with `enum` and `values` |
| a `DateTime` field a lease names | `times`; every required `Int` field of its model in `fields` |
| `new Date()`, `Date.now()`, `getTime()` of a field in `times` | the clock and a stamp, in `set` (`{"now": true}`) and `elapsed` |
| `@id` / `@unique` fields with `@default(uuid())`, `cuid()`, `nanoid()` or `ulid()` that no create sets | `generated` (not `autoincrement()` or `sequence()`, whose next value anyone can guess) |
| `@id` / `@unique` fields with no default that every create sets, in its own `data`, to a call of `v4` or `v7` from `uuid`, `randomUUID` from `node:crypto` or `crypto`, `nanoid` from `nanoid`, `ulid` from `ulid` or `createId` from `@paralleldrive/cuid2` | `generated` (not through a variable, a parameter or a function of the project: the run may hold the id before the create) |
| optional `@unique` fields with no default that no create sets | `set_later`, unless `data` the extractor cannot see into, raw SQL that writes the table or `havoc` may give them a value, or a lookup other than a unique `where` (`findFirst`, `updateMany`, ...) filters on them |
| `where.status` set to a read's `status` (`status: order.status`, or `equals`) | `where: {"same_as": "order"}` |
| `create`, the `create` part of `upsert` | `create`; `set` from `data` (a `Decimal` field also takes a decimal string), else a numeric `@default`, else `"?"` |
| `createMany({ data: [{...}, ...] })` on a tracked model, every row an object written out (or `data` one object) | one `create` per row, in order; `on_conflict: "skip"` with `skipDuplicates: true` |
| `@id`, `@unique`, `@@id([...])`, `@@unique([...])` (with `fields:`, `name:` or `map:`) of a model whose rows a promise counts or totals | `keys`, without the keys made only of `generated` fields |
| `findUnique(OrThrow)`, `findFirst(OrThrow)` | `read` (`on_no_match`: `throw` for the `OrThrow` forms, else `noop`) |
| `findMany`, when a loop walks it | `read_many` |
| `count({ where })`, `aggregate({ where, _sum: { f: true } })` of a tracked model, when every key of `where` is the status or a tracked field or foreign key compared with a value the IR can name | `aggregate`; any other `count`, `aggregate` or `groupBy` is a number nobody knows |
| `update`, `updateMany`, the `update` part of `upsert` | `write` (`on_no_match`: `throw` for `update`, `noop` for `updateMany`) |
| `where.status`: a literal, `equals`, `in`, `notIn`, `not`, `AND`, `OR`, `NOT` | `where` |
| `where` on a tracked field, top level and its `AND`: `equals`, `not`, `lt`, `lte`, `gt`, `gte`, a plain value | `match` |
| `data` on a tracked field: a value or `set`; `increment`; `decrement` (`multiply`, `divide`: `"?"`) | `set`: a value, `add`, `sub` |
| `$transaction(fn)`, `$transaction(fn, { isolationLevel })` | `transaction`; the level from `Prisma.TransactionIsolationLevel.X` or `'X'` in snake case, through the database adapter; no level is the database default; a level that is not a literal is `unknown` |
| a function configured as a transaction wrapper in `anabasis.toml` | `transaction` with `wrapper`, at the wrapper's call site; the level read from the wrapper's own `$transaction`, `unknown` when its code cannot be read |
| an ambient wrapper: a configured wrapper whose callback takes no client or one client parameter `(tx)`, when `[transactions] ambient` names the injected clients (`Db`) that send each call to the transaction it keeps in async-local storage | `transaction` with `wrapper` around every statement its callback sends through an ambient client (or through `tx` when the wrapper forwards it), however deep; outside one, an ambient client is the plain client. The wrapper's body must be an optional join (`if (<store>.getStore()) return work();`, `if (<class>.<hasTransaction>()) return work();`, `const current = <store>.getStore()?.<client key>; if (current) return work(current);`, or via a static getter `<class>.<tx>`), then opening a transaction directly (`<client>.$transaction`), via `super.$transaction`, or via a private same-class forwarding helper (`private openTransaction(cb, opts) { return super.$transaction(cb, opts); }`, case `213-order-ambient-context-wrapper`), with either no queue (`(tx) => <store>.run(tx, work)` / `() => work(tx)`), a pre-allocated queue (`const <queue> = []; const <result> = await <open>((tx) => <store>.run({ <client key>: tx, <queue key>: <queue> }, work), options); for (const <hook> of <queue>) await <hook>(); return <result>;`, case `98-payment-client-subclass-tx`), or a post-work snapshot queue (`let <queue> = []; const <result> = await <open>(async (tx) => <class>.run(tx, async () => { const res = await work(tx?); <queue> = [...<class>.getStore()!.<queue key>]; return res; }), options); for (const <hook> of <queue>) await <hook>(); return <result>;`, case `213-order-ambient-context-wrapper`). `<store>` is one constant `new AsyncLocalStorage()` (imported from `node:async_hooks`), declared in the wrapper's file or in a module it imports (re-exports, barrel files included), which every file of the project only reads with `getStore()` and enters only in this `run` (no namespace import or re-export, `import()` or direct `eval` of its module or of a barrel that re-exports it); it may be the static field of a helper class (`<class>.<field>`, cases `121-booking-static-tx-store` and `213-order-ambient-context-wrapper`) with no parent, no decorator, and unique static members limited to verified helpers (`getStore()`, `get <tx>()`, `hasTransaction()`, the wrapper's own `run(tx, cb)`, `afterCommit(cb)`, and an optional empty constructor). `work`, `current`, `tx`, `res`, `<queue>`, `<result>` and `<hook>` appear nowhere else (no default parameter initializers, no generators, no reassignment except the single snapshot assignment). The wrapper may be a method of the project's own subclass of the client (`this.$transaction`, `super.$transaction`, or a private forwarding helper), called on an injected instance of it: a method with a body that only one class extending the client (or with a heritage that is no plain name) declares, and that no code assigns, is followed with the client as `this`; on a configured `[transactions] wrappers` method of a `[transactions] ambient` client subclass, unrelated dynamic writes (`obj[k] = v`) or a constructor returning a verified read-only `new Proxy(this, { get })` do not collapse the method to `havoc` once a whole-project soundness audit proves the wrapper method, private forwarding helper, `$transaction`, transitive DI holders, `@Module` metadata, `PrismaClient`/`AsyncLocalStorage` imports, and global reflection/prototype surfaces cannot overwrite or hijack it (#213). Any other member of such a class (a field, an injected dependency, a getter, an abstract or ambiguous method) is a value that may reach the database, so a call through it is `havoc`. A wrapper with no join, called inside its own transaction, opens a second one and is `havoc`. That the ambient clients read this store is what `anabasis.toml` vouches for (and when a constructor proxy is audited, its `get` trap must only forward from `target` or the verified ambient store). Inside the transaction, `<store>.getStore()` is the context: the transaction client, or with a queue an object holding it and the queue, never nullish. With a queue, every `getStore()` in the project must be tested (`if (ctx)`, `!ctx`), read for the client (never written) or used as `ctx.<queue>.push(...)`, directly or through a `const` (or via the verified static `afterCommit(cb)` helper while inside an active ambient transaction); any other use makes the wrapper `havoc`. `<queue>.push(hook)` runs `hook` where it is queued, as it will run after the commit (outside every transaction, the code it closes over in scope), and what it does goes after the transaction in a `for_each` over the hooks queued, any number of times and in any order; a havoc inside the transaction, a push of something other than a function, or a push inside a `for ... of` the transaction runs makes what runs after the commit a havoc. The body is read for the level, and the join branch leaves the IR (no transaction is open there). Any other body (work run twice, outside the store, next to other statements, another store) is `havoc` with an `uncovered` entry, also when called inside an open ambient transaction, where it otherwise joins it |
| `$queryRaw`, `$executeRaw` and their `Unsafe` forms | the SQL text, with its parameters, handed to the database adapter |
| `delete`, `deleteMany`, `createMany` with `data` built at run time (or `skipDuplicates` not a literal), other model methods, nested writes, `$transaction([...])` | `havoc` (see [Not understood](#not-understood)) |
| a client extension | plain queries, with an `uncovered` entry |
| the `datasource` `provider` | which database adapter applies |

The trace instrumentation `anabasis init` writes (`anabasis.trace.ts`) is a
Prisma client extension, so the trace `conform` reads is in Prisma's terms
too: model operations, raw query text, Prisma's error codes (`P2025`, a row an
`update` must find, is the only failure the model shows).

### Database: Postgres

| Postgres | IR |
|---|---|
| each statement | one atomic step, inside a transaction or not |
| no isolation level asked for | `read_committed`, the server default |
| `READ UNCOMMITTED` | `read_committed` (Postgres runs it so) |
| `REPEATABLE READ`, `SERIALIZABLE` | `repeatable_read`, `serializable` |
| `SELECT pg_advisory_xact_lock(<key>)`, the key a concatenation of literals and parameters, maybe inside one function (`hashtext`) | `lock` `key`; the function is `fn` |
| `SELECT ... FROM <table> WHERE <unique column> = $n FOR UPDATE` (or `FOR NO KEY UPDATE`) | `lock` `row` |
| the same on a table that is no entity, with `$n` a required foreign key read from an entity's row (`payout.transferId`, `payout` read by its id with a read that throws when it finds nothing) | `lock` `key`: the text `parent_lock_text` writes (`Payout.transferId -> Transfer.id FOR UPDATE of `) and a row part naming that row, so every run that locks the parent of the same row that way holds the same key (#36). `"unknown"` when code may change the foreign key: a write or an `upsert` that sets it or goes through its relation (`connect`, ...), `data` the extractor cannot see into, a raw `UPDATE` of the table, `havoc`, and a write of the parent that may change the column the key references, directly or nested from another model (`ON UPDATE CASCADE` carries it into the child). Left out when the key is optional or the read may find nothing (a null locks no row), when the schema says `relationMode = "prisma"` (no foreign keys in the database: the parent may not exist), or when the parent is named any other way |
| session, shared and `try` advisory locks, `SKIP LOCKED`, `NOWAIT`, other row locks | nothing, with an `uncovered` entry (a lock only removes interleavings) |
| `UPDATE` of a tracked table | `write` of `"unknown"` to `"*"`, unguarded |
| `INSERT`, `DELETE`, `MERGE`, `TRUNCATE`, `COPY` on a tracked table | `havoc` |
| `CALL`, `DO`, `EXECUTE` | `havoc` of every entity |
| an error inside a transaction | the transaction aborts and its commit rolls back (what `conform` assumes of a failed statement) |

A `SELECT` that calls a function Postgres does not list as harmless may write;
`conform` counts such a statement in a trace as one that may change data.

The planned patterns of the next phase (several rows per entity with foreign
keys, promises over related rows, `Decimal` fields, ambient transactions,
catch paths, outbox, leases, unique keys) enter this IR by adding fields and
operations, not by renaming these: the plan's
[decision table](plan.md#decisions) says where each one goes.

## Example: `02-order-ship-cancel/buggy`

The wrapper `runTransaction` is configured in `anabasis.toml`; the transaction
is filed under its call site, at `read_committed` (read from the wrapper).

<!-- expected-ir: corpus/cases/02-order-ship-cancel/buggy/expected-ir.json -->
```json
{
  "ir": 19,
  "entities": [
    { "name": "Order", "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:22:3"},
      "default": "PENDING", "terminal": ["DELIVERED", "CANCELLED"], "generated": ["id"],
      "states": [
        {"name": "PENDING", "at": "prisma/schema.prisma:11:3"},
        {"name": "PAID", "at": "prisma/schema.prisma:12:3"},
        {"name": "SHIPPED", "at": "prisma/schema.prisma:13:3"},
        {"name": "DELIVERED", "at": "prisma/schema.prisma:14:3"},
        {"name": "CANCELLED", "at": "prisma/schema.prisma:15:3"}
      ] }
  ],
  "processes": [
    { "id": "OrdersController.create", "trigger": {"kind": "http", "route": "POST /orders"},
      "at": "src/orders/orders.controller.ts:14:3",
      "body": [
        { "op": "create", "entity": "Order", "status": {"default": true}, "at": "src/orders/orders.service.ts:11:12",
          "via": ["src/orders/orders.controller.ts:15:12"] }
      ] },
    { "id": "OrdersController.ship", "trigger": {"kind": "http", "route": "POST /orders/:id/ship"},
      "at": "src/orders/orders.controller.ts:19:3",
      "body": [
        { "op": "transaction", "isolation": "read_committed", "wrapper": "runTransaction",
          "at": "src/orders/orders.service.ts:16:12", "via": ["src/orders/orders.controller.ts:20:12"],
          "body": [
            { "op": "read", "entity": "Order", "row": {"id": "id"}, "where": "any", "bind": "order",
              "on_no_match": "throw", "at": "src/orders/orders.service.ts:17:27",
              "via": ["src/orders/orders.controller.ts:20:12"] },
            { "op": "if", "cond": {"status": "order", "not_in": ["PAID"]}, "at": "src/orders/orders.service.ts:18:7",
              "via": ["src/orders/orders.controller.ts:20:12"],
              "then": [
                { "op": "throw", "at": "src/orders/orders.service.ts:19:9",
                  "via": ["src/orders/orders.controller.ts:20:12"] }
              ] },
            { "op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "SHIPPED",
              "on_no_match": "throw", "at": "src/orders/orders.service.ts:21:14",
              "via": ["src/orders/orders.controller.ts:20:12"] }
          ] }
      ] },
    { "id": "OrdersController.cancel", "trigger": {"kind": "http", "route": "POST /orders/:id/cancel"},
      "at": "src/orders/orders.controller.ts:24:3",
      "body": [
        { "op": "transaction", "isolation": "read_committed", "wrapper": "runTransaction",
          "at": "src/orders/orders.service.ts:27:12", "via": ["src/orders/orders.controller.ts:25:12"],
          "body": [
            { "op": "read", "entity": "Order", "row": {"id": "id"}, "where": "any", "bind": "order",
              "on_no_match": "throw", "at": "src/orders/orders.service.ts:28:27",
              "via": ["src/orders/orders.controller.ts:25:12"] },
            { "op": "if", "cond": {"status": "order", "not_in": ["PENDING", "PAID"]},
              "at": "src/orders/orders.service.ts:29:7", "via": ["src/orders/orders.controller.ts:25:12"],
              "then": [
                { "op": "throw", "at": "src/orders/orders.service.ts:30:9",
                  "via": ["src/orders/orders.controller.ts:25:12"] }
              ] },
            { "op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "CANCELLED",
              "on_no_match": "throw", "at": "src/orders/orders.service.ts:32:14",
              "via": ["src/orders/orders.controller.ts:25:12"] }
          ] }
      ] },
    { "id": "WebhooksController.payment", "trigger": {"kind": "http", "route": "POST /webhooks/payments"},
      "at": "src/webhooks/webhooks.controller.ts:22:3",
      "body": [
        { "op": "if", "cond": "opaque", "at": "src/webhooks/webhooks.controller.ts:23:5",
          "then": [
            { "op": "write", "entity": "Order", "row": {"id": "event.orderId"}, "where": {"in": ["PENDING"]},
              "to": "PAID", "on_no_match": "noop", "at": "src/webhooks/webhooks.controller.ts:24:13" }
          ] }
      ] },
    { "id": "WebhooksController.carrier", "trigger": {"kind": "http", "route": "POST /webhooks/carrier"},
      "at": "src/webhooks/webhooks.controller.ts:34:3",
      "body": [
        { "op": "if", "cond": "opaque", "at": "src/webhooks/webhooks.controller.ts:35:5",
          "then": [
            { "op": "write", "entity": "Order", "row": {"id": "event.orderId"}, "where": {"in": ["SHIPPED"]},
              "to": "DELIVERED", "on_no_match": "noop", "at": "src/webhooks/webhooks.controller.ts:36:13" }
          ] }
      ] }
  ],
  "transition_tables": [],
  "uncovered": []
}
```

The fixed twin adds one operation at the top of each transaction (the
locations after it move down one line), which makes the read and the write one
exclusive section:

```json
{ "op": "lock", "kind": "row", "entity": "Order", "row": {"id": "id"}, "at": "src/orders/orders.service.ts:17:13",
  "via": ["src/orders/orders.controller.ts:20:12"] }
```

What the checker should find on the buggy twin, as a trace: `create`,
`payment` (PAID), `ship` reads PAID, `cancel` reads PAID, `cancel` writes
CANCELLED, `ship` writes SHIPPED at `orders.service.ts:21`. That breaks
`terminal-is-final` and `no-stale-transition`; `transition-is-guarded` fails
without the checker, on the IR alone, at lines 21 and 32.

## Example: `03-account-lock-keys/buggy`

The arms that only write `failedLogins` are not in the IR. The early returns of
`unlockIfExpired` and of the consumer became conditions on what follows them.
`lockAccount` is inlined, so its lock carries the call that led to it.

<!-- expected-ir: corpus/cases/03-account-lock-keys/buggy/expected-ir.json -->
```json
{
  "ir": 19,
  "entities": [
    { "name": "Account", "status": {"field": "status", "enum": "AccountStatus", "at": "prisma/schema.prisma:19:3"},
      "default": "ACTIVE", "terminal": [], "generated": ["id"],
      "states": [
        {"name": "ACTIVE", "at": "prisma/schema.prisma:11:3"},
        {"name": "LOCKED", "at": "prisma/schema.prisma:12:3"},
        {"name": "SUSPENDED", "at": "prisma/schema.prisma:13:3"}
      ] }
  ],
  "processes": [
    { "id": "AccountsController.create", "trigger": {"kind": "http", "route": "POST /accounts"},
      "at": "src/accounts/accounts.controller.ts:9:3",
      "body": [
        { "op": "create", "entity": "Account", "status": {"default": true},
          "at": "src/accounts/accounts.service.ts:14:12", "via": ["src/accounts/accounts.controller.ts:10:12"] }
      ] },
    { "id": "AccountsController.failedLogin", "trigger": {"kind": "http", "route": "POST /accounts/:id/failed-logins"},
      "at": "src/accounts/accounts.controller.ts:15:3",
      "body": [
        { "op": "transaction", "isolation": "read_committed", "at": "src/accounts/accounts.service.ts:19:12",
          "via": ["src/accounts/accounts.controller.ts:16:11"],
          "body": [
            { "op": "lock", "kind": "key",
              "key": {"fn": "hashtext", "parts": ["account:", {"row": "Account", "field": "id", "value": "id"}]},
              "at": "src/accounts/account-lock.ts:8:9",
              "via": ["src/accounts/accounts.controller.ts:16:11", "src/accounts/accounts.service.ts:20:13"] },
            { "op": "read", "entity": "Account", "row": {"id": "id"}, "where": "any", "bind": "account",
              "on_no_match": "throw", "at": "src/accounts/accounts.service.ts:21:29",
              "via": ["src/accounts/accounts.controller.ts:16:11"] },
            { "op": "if", "cond": {"and": [{"status": "account", "in": ["ACTIVE"]}, "opaque"]},
              "at": "src/accounts/accounts.service.ts:23:7", "via": ["src/accounts/accounts.controller.ts:16:11"],
              "then": [
                { "op": "write", "entity": "Account", "row": {"id": "id"}, "where": "any", "to": "LOCKED",
                  "on_no_match": "throw", "at": "src/accounts/accounts.service.ts:24:16",
                  "via": ["src/accounts/accounts.controller.ts:16:11"] }
              ] }
          ] }
      ] },
    { "id": "AccountsController.reinstate", "trigger": {"kind": "http", "route": "POST /accounts/:id/reinstate"},
      "at": "src/accounts/accounts.controller.ts:20:3",
      "body": [
        { "op": "transaction", "isolation": "read_committed", "at": "src/accounts/accounts.service.ts:55:12",
          "via": ["src/accounts/accounts.controller.ts:21:12"],
          "body": [
            { "op": "lock", "kind": "key",
              "key": {"fn": "hashtext", "parts": ["account:", {"row": "Account", "field": "id", "value": "id"}]},
              "at": "src/accounts/account-lock.ts:8:9",
              "via": ["src/accounts/accounts.controller.ts:21:12", "src/accounts/accounts.service.ts:56:13"] },
            { "op": "read", "entity": "Account", "row": {"id": "id"}, "where": "any", "bind": "account",
              "on_no_match": "throw", "at": "src/accounts/accounts.service.ts:57:29",
              "via": ["src/accounts/accounts.controller.ts:21:12"] },
            { "op": "if", "cond": {"status": "account", "not_in": ["SUSPENDED"]},
              "at": "src/accounts/accounts.service.ts:58:7", "via": ["src/accounts/accounts.controller.ts:21:12"],
              "then": [
                { "op": "throw", "at": "src/accounts/accounts.service.ts:59:9",
                  "via": ["src/accounts/accounts.controller.ts:21:12"] }
              ] },
            { "op": "write", "entity": "Account", "row": {"id": "id"}, "where": "any", "to": "ACTIVE",
              "on_no_match": "throw", "at": "src/accounts/accounts.service.ts:61:14",
              "via": ["src/accounts/accounts.controller.ts:21:12"] }
          ] }
      ] },
    { "id": "UnlockCron.unlockExpired", "trigger": {"kind": "cron", "schedule": "EVERY_MINUTE"},
      "at": "src/accounts/unlock.cron.ts:15:3",
      "body": [
        { "op": "read_many", "entity": "Account", "where": {"in": ["LOCKED"]}, "bind": "due",
          "at": "src/accounts/unlock.cron.ts:17:23" },
        { "op": "for_each", "source": "due", "bind": "due[]", "at": "src/accounts/unlock.cron.ts:21:5",
          "body": [
            { "op": "transaction", "isolation": "read_committed", "at": "src/accounts/accounts.service.ts:39:12",
              "via": ["src/accounts/unlock.cron.ts:22:13"],
              "body": [
                { "op": "lock", "kind": "key",
                  "key": {"fn": "hashtext", "parts": ["account:", {"row": "Account", "field": "id", "value": "due[].id"}]},
                  "at": "src/accounts/account-lock.ts:8:9",
                  "via": ["src/accounts/unlock.cron.ts:22:13", "src/accounts/accounts.service.ts:40:13"] },
                { "op": "read", "entity": "Account", "row": {"id": "due[].id"}, "where": "any", "bind": "account",
                  "on_no_match": "throw", "at": "src/accounts/accounts.service.ts:41:29",
                  "via": ["src/accounts/unlock.cron.ts:22:13"] },
                { "op": "if", "cond": {"and": [{"status": "account", "in": ["LOCKED"]}, "opaque"]},
                  "at": "src/accounts/accounts.service.ts:42:7", "via": ["src/accounts/unlock.cron.ts:22:13"],
                  "then": [
                    { "op": "write", "entity": "Account", "row": {"id": "due[].id"}, "where": "any", "to": "ACTIVE",
                      "on_no_match": "throw", "at": "src/accounts/accounts.service.ts:45:13",
                      "via": ["src/accounts/unlock.cron.ts:22:13"] }
                  ] }
              ] }
          ] }
      ] },
    { "id": "RiskDecisionsConsumer.onDecision", "trigger": {"kind": "message", "transport": "kafka", "channel": "risk.decisions"},
      "at": "src/risk/risk-decisions.consumer.ts:18:3",
      "body": [
        { "op": "if", "cond": "opaque", "at": "src/risk/risk-decisions.consumer.ts:19:5",
          "then": [
            { "op": "transaction", "isolation": "read_committed", "at": "src/risk/risk-decisions.consumer.ts:20:11",
              "body": [
                { "op": "lock", "kind": "key",
                  "key": {"fn": "hashtext", "parts": [{"row": "Account", "field": "id", "value": "decision.accountId"}]},
                  "at": "src/risk/risk-decisions.consumer.ts:21:13" },
                { "op": "read", "entity": "Account", "row": {"id": "decision.accountId"}, "where": "any",
                  "bind": "account", "on_no_match": "throw", "at": "src/risk/risk-decisions.consumer.ts:22:29" },
                { "op": "if", "cond": {"status": "account", "not_in": ["SUSPENDED"]},
                  "at": "src/risk/risk-decisions.consumer.ts:23:7",
                  "then": [
                    { "op": "write", "entity": "Account", "row": {"id": "decision.accountId"}, "where": "any",
                      "to": "SUSPENDED", "on_no_match": "throw", "at": "src/risk/risk-decisions.consumer.ts:24:13" }
                  ] }
              ] }
          ] }
      ] }
  ],
  "transition_tables": [],
  "uncovered": []
}
```

The fixed twin differs only in the consumer's lock, which now goes through
`lockAccount` and so has the same key as everyone else:

```json
{ "op": "lock", "kind": "key",
  "key": {"fn": "hashtext", "parts": ["account:", {"row": "Account", "field": "id", "value": "decision.accountId"}]},
  "at": "src/accounts/account-lock.ts:8:9", "via": ["src/risk/risk-decisions.consumer.ts:22:13"] }
```

`transition-is-guarded` holds on both twins (every status write is in a
transaction that locks before it reads). Only the checker tells them apart:
with different keys, the trace is `unlockExpired` reads LOCKED, `onDecision`
reads LOCKED and writes SUSPENDED, `unlockExpired` writes ACTIVE at
`accounts.service.ts:45`, on a status its condition no longer accepts.

## How the generator reads it

[`model.md`](model.md) describes the TLA+ model `anabasis check` builds from
the IR, and why each of its rules keeps the contract.

## Limits of v1

Most of these are limits of the v1 adapters, not of the IR.

- Only `status` fields and the `Int` fields promises name (or filters of the
  writes that change them test) are tracked, one row per entity. A test in
  an `if` on an untracked field stays opaque, even when it decides such a
  write.
- A tracked field of the row an `update` returns, or of an element of a
  `findMany`, is not a value the IR names: tests on it are opaque.
- A read's filter on a tracked field is dropped (the read may find a row the
  filter would not); only a write keeps it, in `match`.
- An entry point is a controller route, an `@EventPattern`/`@MessagePattern`, a
  BullMQ `process` or a `@Cron`. Anything else (lifecycle hooks, `@OnEvent`,
  `@Interval`, code in `main.ts`) is not a process; the writes it holds are
  listed in `uncovered` as unreached.
- Values returned by library calls are assumed not to be the application's
  services (a service fetched from `ModuleRef` is not followed).
- An exported constant object changed from another module is not seen (a
  change in its own module is).
- Followed exactly: services injected by class, helpers, `bind`/`call`/`apply`,
  `super`, entry points inherited from a parent class, class fields holding
  arrow functions, getters that return a value, a client made with
  `new PrismaClient()`.
- In-memory write distrust is target-scoped (#65, #130): writes into freshly
  allocated local plain objects/arrays/buffers/typed arrays/collections
  (`const where = {}; where.status = status;`, `header[10] = 0`,
  `counts[k] = ...`), owned nested fresh containers
  (`result.bySource[k] = ...`, prototype-pollution-safe
  `config[method][field] = state`), fresh instances of safe non-decorated
  (or NestJS metadata-only) classes (`Object.assign(new Dto(), ...)`),
  known-key `Object.assign`/`Reflect.set`/`Object.defineProperty` calls
  (`Object.assign(target, { extra })`), and `this` written dynamically or
  handed out inside ordinary instance methods (`onModuleInit() {
  bus.subscribe(this.handle.bind(this)); }`, `register(this)`,
  `Object.assign(this, init)`, `this[k] = v`) when the whole-project audit
  proves the method cannot run with a foreign `this` do not poison unrelated
  `row.status`, `Date` lease checks, or client subclass methods across the
  project (while still distrusting that class's own hierarchy). Any write or
  escape channel that could alias a read, input, `Date`, prototype, or
  unrelated class — plus in-process direct/alias/container/closure/spread/
  constructor/computed-call mutations tracked by the interpreter — still
  distrusts the read.
- Opaque write payload key-set narrowing (#57, `adapter/table/dto.rs`): when a
  top-level or nested Prisma write `data` payload is opaque to the value
  interpreter, `nested_writes_in` skips related-entity havocs only when
  `analyze_nested_payload` proves a sound finite upper bound on runtime keys
  disjoint from the target model's relation fields — either (a) a NestJS HTTP
  `@Body()` concrete class DTO (value-imported, `tsconfig.json` enabling
  `experimentalDecorators` and `emitDecoratorMetadata`, strict side-effect-free
  `class-validator` decorators, `@ValidateNested` + `@Type` for nested DTOs,
  inline `ValidationPipe({ whitelist: true })` as the final pipe with no
  unverified global/controller/method/param pipe or `APP_PIPE` after it) or
  (b) an unescaped internal scalar domain model (`new SomeModel(...)`), closed
  object literal, or pure `.map`/`.filter`/`.slice` projection. Every missing
  or unsafe pipe, declared/inherited relation field, index signature, getter,
  opaque heritage, `@Transform`/`@Validate`/`@ValidateIf`, mutation/escape,
  or meta-programming channel (`eval`, `Function`, `Proxy`, `Reflect`,
  `globalThis`, `.constructor`, prototype/property tampering) fails closed to
  full `havoc` + `uncovered`.
- A Prisma schema split over several files is refused with an error.
- Raw SQL is read for locks and written tables only; a stored function that
  writes a tracked table behind a `SELECT` is not seen.
- The batch form `$transaction([...])` becomes `havoc`.
- Time enters only through a lease's field. A write's filter on it
  (`leasedAt: { lt: cutoff }`) is dropped, which only matches more rows, so
  a takeover fenced only by such a filter is not seen as waiting. A read's
  time field is tracked only from a `read`, not from an element of a
  `findMany` (a test on that is opaque in the model).
