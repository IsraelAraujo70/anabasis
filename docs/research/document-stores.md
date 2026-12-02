# Research note: MongoDB and DynamoDB in the model

Issue [#32](https://github.com/IsraelAraujo70/anabasis/issues/32), for the
v2.x phase, since closed ([roadmap](../roadmap.md#no-per-framework-adapters));
the note stays as research.
This note maps the semantics of two databases onto the model anabasis
generates ([`ir.md`](../ir.md), [`model.md`](../model.md)): MongoDB
(single-document atomicity, conditional updates, multi-document transactions,
read and write concerns) and DynamoDB (conditional writes,
`TransactWriteItems`, eventual and strong reads). It then says what the
contract needs from each one:

> The generated model contains every behaviour the code can have. It may
> contain more, never fewer.

It is research, not a plan. No code changes with it. Every claim about a
database cites a primary source, listed at the end. A claim marked
*(derived)* is our own reasoning from the cited text, not something the
source states. A claim marked *(to verify)* is what the first corpus
scenario has to settle before any rule depends on it.

## The answer, short

| | MongoDB | DynamoDB |
|---|---|---|
| Build the adapter? | Yes, in two steps, after DynamoDB | Yes, first of the two |
| Why | Single-document statements fit the model as it is. Transactions, read and write concerns, Mongoose's `save()` and hooks, and Prisma's MongoDB connector add rules. Only real-database scenarios can justify those rules, and a single-node scenario cannot justify all of them. The guarantees depend on deployment settings the code does not show. | One request is one atomic step. There are no interactive transactions and no locks. A conditional write is a guard checked on the latest version of the item. The model needs fewer rules than Postgres did. The cost is on the data-access side. |
| Biggest false-pass risk | Prisma 6 on MongoDB does not guard `update({ where: { id, status } })` with its filter. It reads the ids, then writes by id inside a transaction ([below](#prisma-on-mongodb-is-a-read-then-write)). Next come operations inside a transaction that do not pass its session, an upsert whose filter does not match an existing document, and rollbacks. | `UpdateItem` and `PutItem` create the item when it is missing. Next come eventually consistent reads (the default), and SDK retries that make one write land twice or report a landed write as failed. |
| First data-access adapter | Mongoose (`@nestjs/mongoose`), then the native driver. Prisma's MongoDB connector only after its scenario passes. | AWS SDK v3 `DynamoDBDocumentClient` commands |
| Real database in CI | A single-node replica set in Docker. MongoDB transactions need a replica set. | DynamoDB Local in Docker. It cannot show eventual consistency or transaction conflicts, so the rules for those stay model-only. |

Both adapters wait for two v1.0 items. The first is the stack-neutral IR from
the roadmap: an entity that is not a Prisma model, isolation that is not
Prisma's names, and locks that are not Postgres'. The second is a `delete`
operation, since v1 turns a delete into `havoc`. Both stores also need a
declaration in `anabasis.toml` for what the code does not say:

- for MongoDB, the write concern, the read preference and the read concern;
- for DynamoDB, the tables and their key schema, TTL and global tables.

## What the model assumes today

A new database touches the facts the model encodes about Postgres
([`model.md`, "The database"](../model.md#the-database)):

1. Every statement is one atomic step, inside a transaction or not.
2. A write's filter is tested again on the row it finds once it holds the
   row's lock, so a filter on the status is a guard.
3. A read sees the latest committed version (READ COMMITTED). A transaction
   sees its own writes, and no one else sees them until it commits.
4. A write or `FOR UPDATE` on a row whose lock another transaction holds
   waits for it.
5. `Serializable` is one atomic step that may abort. Every other level is
   READ COMMITTED.
6. A failure the code does not show (deadlock, timeout) rolls back the
   transaction and ends the run. That is the same as the run stopping
   before it, which the model already has.
7. A commit is permanent.
8. One row per entity. A create either makes the tracked row or makes some
   other row.

Changing these rules means sorting each new rule into one of two kinds. The
rest of the note uses this split:

- **A rule that removes behaviours** (an atomic step, a guard, an abort
  instead of a wait, "reads see the latest") can cause a false pass. It
  enters only with a corpus scenario that shows the real database doing
  that and nothing more.
- **A rule that adds behaviours** (a stale read, a rollback, a retry that
  lands twice) can only cause false alarms. It keeps the contract without a
  scenario. A scenario is still worth having, to show the rule is not wider
  than it needs to be.

This split decides which scenarios are required and which are only useful.
It also answers what to do when a scenario cannot run on a local emulator.

## What both stores need

Both stores bring the same new needs. The model should get each of these
once, not once per adapter:

- **Settings outside the code.** The guarantees depend on deployment
  settings that may live in a connection string or in the cloud console.
  For MongoDB these are the write concern, the read concern, the read
  preference, arbiters and `writeConcernMajorityJournalDefault`. For
  DynamoDB they are TTL and global tables. The weakest DynamoDB setting is a
  multi-Region global table (MREC), which the first adapter does not model.
  So a table with no declaration is checked as a one-Region table, and the
  verdict prints that assumption.
  The extractor reads them where the code states them as literals. Where
  it cannot, the model assumes the weakest setting. `anabasis.toml` can
  declare a stronger one, and every verdict prints the settings it
  assumed. Decision on
  [#33](https://github.com/IsraelAraujo70/anabasis/issues/33).
- **A stale-read rule.** A read may return an older committed version of
  the row: any version committed before the read started, absent included,
  not necessarily newer than what the same run saw or wrote before. Reads
  are not monotonic. This adds behaviours. MongoDB needs it for reads from
  secondaries and for `local`/`majority` reads across a failover. DynamoDB
  needs it for every eventually consistent read and every GSI read. The
  model already keeps `committed`. The rule needs the set of versions the
  row has had, which the bounded instances keep finite.
- **Create-or-write.** `UpdateItem`, `PutItem` and an upsert either write
  a row or create one. The IR has `upsert` only as its two Prisma parts, and
  the two stores choose the branch differently:
  - DynamoDB names the item by its key. The statement writes the item if it
    exists and creates it if it does not. A failed condition throws and
    never creates.
  - MongoDB chooses by the filter: an upsert "Creates a new document if no
    documents match the filter" ([M-upsert]). A filter that fixes the status
    can miss a document that exists in another status. The insert then fails
    with a duplicate key when the filter fixes `_id` or a uniquely indexed
    field. Otherwise it creates a second document, with no concurrency
    needed.
- **Creates that throw.** In v1 a create on a row that already exists makes
  another row and succeeds. With a key the client chooses, both stores throw
  instead: DynamoDB's `PutItem` with `attribute_not_exists(pk)` throws
  `ConditionalCheckFailedException`, and a MongoDB insert with a taken `_id`
  or unique field throws a duplicate key error. A `create` needs that outcome,
  "exists, throws", so the code's catch has a branch to take. Without it the
  "already exists" branch is unreachable, which is a false pass. Neither
  store generates a key the client cannot guess (DynamoDB has no generated
  keys; MongoDB's `ObjectId` is made by the driver unless the code sets
  `_id`), so `generated` is empty for DynamoDB. Create-or-write also sets
  `born`.
- **Delete.** Both stores delete with a filter or condition. In v1 a delete
  is `havoc`, which would turn every DynamoDB codebase into "anything can
  happen". The IR needs a `delete` with a guard: the row becomes absent, and
  a later create may make it again (a TTL delete is the same, run by the
  database at any time).
- **A missing status.** Neither store has a column type that keeps the
  status inside an enum, and both can hold an item without the field. Each
  entity's states get one more value, `missing`, and the filters have to
  handle it. In MongoDB `$ne` and `$nin` match a document without the
  field ([M-ne], [M-nin]). DynamoDB does not document what a comparison
  with a missing attribute gives ([D-ops]); one of its own examples implies
  `<>` is true ([D-put], *derived*). Until a scenario pins it, a comparison
  on a missing attribute takes both outcomes, which only adds behaviours.
- **Retries the code does not see.** The client may retry a statement
  without telling the code: MongoDB's retryable writes ([M-retry]) and the
  AWS SDK's retry modes ([SDK-retry]). Section by section below, that means
  "the write may land more than once, with other runs in between" or "the
  write landed and the code was told it failed".
- **Conformance (M5).** The trace has to come from the driver, not from a
  Prisma extension. For MongoDB, that is command monitoring or Mongoose
  middleware. For DynamoDB, it is SDK middleware. What a step observes
  stays the same: the statement, its outcome, and the status and values
  it saw or left. This checks the application's statements against the
  model, not the database's own protocol. MongoDB tried trace-checking its
  replication protocol against TLA+ and found it impractical ([A-XM20]).
  anabasis does not need that.

## MongoDB

### What MongoDB guarantees

**One document.**
- "In MongoDB, write operations are atomic on the single-document level,
  even if modifying multiple values" ([M-atom]).
- A read never sees "the document with only some of the fields updated"
  ([M-iso]).
- A filter is re-checked under concurrency: "For parallel updates, each
  command ensures the query condition still matches. To prevent conflicts
  during concurrent updates, include the expected current value in the
  update filter" ([M-atom]). The same page has two concurrent `updateOne`
  calls with the same filter on a counter: "The second update then fails to
  match … and does not run."

That is the Postgres rule that makes `where.status` a guard. Model rules 1
and 2 carry over unchanged for `updateOne`, `findOneAndUpdate`,
`replaceOne` and `deleteOne` with a filter.

**Many documents.**
- "When a single write operation (e.g. `db.collection.updateMany()`)
  modifies multiple documents, the modification of each document is atomic,
  but the operation as a whole is not atomic" ([M-atom]).
- On one tracked row, that is one step per document, which is what the
  model does with `row: "*"`.

**Cursors.**
- "MongoDB cursors can return the same document more than once in some
  situations… If one of these operations changes the indexed field on the
  index used by the query, then the cursor could return the same document
  more than once" ([M-iso]).
- Also: "Reads may miss matching documents that are updated during the
  course of the read operation" ([M-iso]).

This breaks a rule the model relies on: "a list holds a row once"
([`model.md`, "Loops"](../model.md#loops)). See the false passes below.

**Upserts.**
- An upsert is not atomic across two clients: "To avoid multiple upserts,
  ensure that the `filter` field(s) are uniquely indexed" ([M-upsert],
  [M-fau]).
- Without a unique index, two concurrent upserts with the same filter can
  both create.

**Multi-document transactions.**
- "Until a transaction commits, the data changes made in the transaction
  are not visible outside the transaction" ([M-txn]). That matches model
  rule 3.

The isolation inside a transaction depends on the read concern, and the
docs hedge it:
- `local` "can be rolled back". On a replica set "you might observe
  stronger read isolation where the operation reads from a snapshot at the
  point in time that the transaction was opened". The word is *might*
  ([M-txn]).
- `majority` and `snapshot` give majority-committed data only "if the
  transaction commits with write concern "majority"" ([M-rc], [M-txn]).
- Reads inside a transaction can be stale on purpose: a read "can read the
  now-deleted document since the operation uses a snapshot from before the
  write operation" ([M-txn-prod]).

**Write conflicts.** MongoDB aborts where Postgres waits:
- "If a transaction is in progress and a write outside the transaction
  modifies a document that an operation in the transaction later tries to
  modify, the transaction aborts because of a write conflict"
  ([M-txn-prod]).
- A transaction that cannot get its locks within 5 milliseconds (the
  default) aborts ([M-txn-prod]).
- For a write outside a transaction on a document a transaction has
  modified, the same page says two things. One passage says "the write
  waits until the transaction ends". The `findOneAndUpdate` example says
  MongoDB "returns a write conflict error to the external operation".
- The callback API (`withTransaction`) retries "the transaction as a whole"
  on a `TransientTransactionError`, and the commit on an
  `UnknownTransactionCommitResult` ([M-txn-app]).

**The session.** "Each operation in the transaction must be associated with
the session" ([M-txn]). Mongoose says what happens otherwise: "If you
don't, your operation will execute outside of the transaction"
([MG-txn]). Mongoose 8.4 and later can attach the session by itself with
`mongoose.set('transactionAsyncLocalStorage', true)` ([MG-txn]), so the
extractor has to read that option. Reads inside a transaction "are not
guaranteed to see writes performed by other committed transactions or
non-transactional writes" ([M-txn-prod]). That includes the same run's own
writes made outside the session.

**Write concern and rollback.**
- "The implicit default write concern is `w: majority`" ([M-wc]), "for
  *most* MongoDB deployments" since 5.0 ([M-rollback]).
- With arbiters, when the data-bearing voting members are not more than the
  voting majority, the default is `{ w: 1 }` ([M-wc]).
- `{ w: 1 }` "only provides acknowledgment of write operations on the
  primary. Data may be rolled back if the primary steps down before the
  write operations have replicated to any of the secondaries"
  ([M-rollback]). That includes transactions committed with `w: 1`.
- Even `majority` writes can roll back on a server set to
  `writeConcernMajorityJournalDefault: false`: "majority" writes "could
  possibly roll back in the event of a transient loss (e.g. crash and
  restart) of a majority" ([M-rollback]).
- MongoDB's own paper measures the loss. In its one-hour failure simulation,
  1,297 to 22,174 of about 4 million acknowledged `w: 1` writes were lost
  ([A-TC19]).

**Read concern and staleness.**
- `local` is the default for reads, and "Data may be rolled back"
  ([M-rc]).
- `majority` returns durable data ([M-rc]), but Jepsen showed it reads from
  a "possibly stale" snapshot ([J-340]).
- Only `linearizable` reads with `majority` writes let threads "read and
  write a single document as if a single thread performed these operations
  in real time" ([M-iso]). That holds on the primary, for a filter on one
  document, and outside transactions ([M-rc]).
- Secondaries "may return data that lags behind the primary… reads may be
  stale but never out of order" ([M-iso]).
- The causal-consistency table: only `majority` reads with `majority` writes
  keep read-your-writes, monotonic reads, monotonic writes and
  writes-follow-reads under a partition. `local` with `w: 1` keeps none of
  them ([M-causal]).

**Retryable writes.**
- Drivers "retry specific write operations once after network errors"
  ([M-retry]). They are on by default since the 4.2 drivers.
- The single-document writes are retryable. A bulk write that includes
  `updateMany` is not, and neither is a write with `w: 0`.
- `findOneAndUpdate` with retryable writes keeps a copy of the document "in
  a special side collection for each node" ([M-fau]). That is how a retry
  gets the first attempt's answer instead of applying twice.
- The docs warn that a client unresponsive for longer than the logical
  session timeout may see "the write … retry and apply again" ([M-retry]).

**What Jepsen found.** Jepsen has three MongoDB analyses: 4.2.6, 3.6.4 and
3.4.0-rc3 ([J-index]).
- 4.2.6: "even at the strongest levels of read and write concern, it failed
  to preserve snapshot isolation". The anomalies were read skew, cyclic
  information flow, duplicate writes, a transaction observing its own future
  effects, and, under the defaults, lost writes and dirty reads ([J-426]).
- Transactions ignore the database- and collection-level concerns and
  default to `local` and `w: 1`.
- `snapshot` "did not guarantee snapshot unless paired with write concern
  `majority`".
- "A single write could be applied multiple times." After publication,
  "MongoDB identified a bug in the transaction retry mechanism which they
  believe was responsible for the anomalies observed in this report; a patch
  is scheduled for 4.2.8" (SERVER-48307) ([J-426]). So the vendor tied
  *all* the anomalies to that bug, and no independent test has checked the
  fix.
- 3.6.4: causal sessions keep their promises only with `majority` reads and
  writes ([J-364]).

No Jepsen analysis of MongoDB is newer than 4.2.6 ([J-index]). The fixes
since then are the vendor's word, not an independent test.

### Prisma on MongoDB is a read-then-write

Prisma's MongoDB connector is the cheapest way in, because the extractor
already reads Prisma. It is also where a false pass is most likely.

- **The filter is dropped at write time.** The docs tell MongoDB users to
  stay on Prisma 6.19, because "MongoDB support for Prisma ORM v7 is coming
  in the near future" ([P-mongo]). Prisma 8 release candidates bring MongoDB
  back ([P-rel]). Their update path has to be read again before the adapter
  relies on what follows. In 6.19:
  - `updateMany` runs the user's filter as a `find` to get the ids, then
    issues `update_many` with the filter `{ _id: { $in: ids } }` alone: "We
    need to load ids of documents to be updated first because Mongo doesn't
    return ids on update" ([P-write]).
  - A single `update` reads the id with the filter in a node of its own
    ([P-update-read]), then writes through the same function by that id.

  So
  `update({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } })`
  is a read of the status, then a write by id that does not test it.
- **It runs inside a transaction.** The MongoDB connector lacks the
  `UpdateReturning` capability ([P-caps]). So `update` and `updateMany`
  always flag their query graph as transactional ([P-update]). The engine
  runs a transactional graph in a MongoDB transaction with no options of its
  own, and retries it on transient errors for up to 12 seconds ([P-exec]).
- **What that means.** The status guard holds only if the transaction
  detects that the document changed between its `find` and its write: the
  write conflict above, then Prisma's retry re-reads the filter. MongoDB
  states that detection without a caveat on the read concern
  ([M-txn-prod]). But Prisma's transactions inherit the client's write
  concern ([P-exec]), so with `w: 1` the commit itself may roll back
  (rule 4) *(derived)*.

An adapter that maps Prisma's `where.status` on MongoDB to a guard, as on
Postgres, removes behaviours on the strength of a transaction it has not
checked. The IR should say what the engine does: a `transaction` holding a
`read` with the filter, then a `write` by id with `where: "any"`. Whether
that transaction is one atomic step is then decided by the transaction rule
below, from the concerns. The scenario that justifies any stronger mapping is
corpus case M6.

### Mapping onto the IR

| In the code | In the IR |
|---|---|
| Mongoose schema `status: { type: String, enum: [...] }` or `@Prop({ enum })` (`@nestjs/mongoose`), Prisma `enum` with the `mongodb` provider | entity and states, plus `missing` |
| `insertOne`, `create`, `new Model().save()` on a new document | `create`, with the "exists, throws" outcome when the code sets `_id` or a unique field |
| `doc.save()` on a loaded document | `write` by `_id` with `where: "any"`. With the schema option `optimisticConcurrency`, a guard "unchanged since the read". The version key `__v` alone is not one: Mongoose updates it only from `save()` ([MG-guide]). |
| `schema.pre(...)`/`post(...)` hooks and plugins on a tracked model that touch the query, the update or the document | followed like a helper, or `havoc` plus `uncovered` |
| `updateOne`, `findOneAndUpdate`, `replaceOne` with a filter | `write`. `where` comes from the filter's status (`$eq`, `$in`, `$nin`, `$ne`, with `$ne`/`$nin` also matching `missing`), `match` from numeric comparisons, `on_no_match: "noop"` (they return `null` or `matchedCount: 0`, they do not throw) |
| the same with `upsert: true` | create-or-write (new): a `write` if the filter matches, otherwise an insert (a duplicate-key throw when the filter fixes a unique field, else a second row) |
| `updateMany` | `write` to `"*"` |
| `$set`, `$inc` | `set`, `add`/`sub`. `$mul`, pipeline updates and `$setOnInsert` on a tracked field become `"?"` |
| `deleteOne`, `findOneAndDelete`, `deleteMany` with a filter | `delete` (new) |
| `findOne`, `findById` | `read` (with a consistency, below) |
| `find` walked by a loop or cursor | `read_many`, with the element allowed to be the tracked row in more than one iteration (new) |
| `session.withTransaction(cb)`, Mongoose `connection.transaction(cb)` | `transaction`, with the read and write concern as its isolation, and a body that may run more than once (the callback is retried) |
| an operation inside the callback without `{ session }` (and without `transactionAsyncLocalStorage`) | `havoc` plus `uncovered`, as v1 does for the client inside `$transaction`. Mapping it as a plain statement outside the transaction is not sound: the transaction's later reads come from its snapshot and miss that statement, which READ COMMITTED rules cannot show. |
| `bulkWrite` | one step per operation. Ordered or not, it is not atomic. |
| `aggregate` with `$merge` or `$out`, `$where`, `mapReduce`, `runCommand` | `havoc` |
| change streams | a process (a framework adapter, like a consumer) |
| a weak write concern (`w: 1`, `w: 0`) or a read preference other than `primary`, stated or assumed | the rollback and stale-read rules below |

MongoDB has no `FOR UPDATE` and no advisory locks. The idioms that take
their place are a guarded `findOneAndUpdate` that sets a lock field, or a
write inside a transaction that takes the document's write lock
([M-txn-prod]). Both are writes in the IR, with nothing new.

### New model rules

1. **Transactions on one document** *(removes behaviours, needs a
   scenario)*. Under snapshot isolation, one document behaves as if the
   transaction ran in one step that may abort. Its reads come from one
   snapshot, and its write aborts if anyone changed the document after that
   snapshot ([M-txn-prod]). On one row, that is the existing `Serializable`
   rule *(derived)*. Jepsen saw snapshot isolation fail even under `snapshot`
   and `majority`, duplicated writes included, which matter on one row. The
   vendor's patch is the only evidence of a fix ([J-426]). So the rule is off
   by default. It turns on only for a transaction with `snapshot` read
   concern and `majority` write concern, by an explicit declaration in
   `anabasis.toml`, and the verdict prints that assumption. Case M3 proves
   only the case without failures. Proving it under failover needs a
   three-node replica set and a partition. Every other transaction keeps the
   READ COMMITTED rules. Those contain snapshot isolation on one row, on one
   premise: no statement of the same run touches the row outside the session
   between the transaction's first statement and a later read inside it
   (the session rule above makes such a statement `havoc`). Under that
   premise, a transaction that would abort may instead finish on a newer
   version, and an abort is already a stopped run *(derived)*.
2. **Abort instead of wait** *(no change needed)*. Where Postgres waits for
   a lock, MongoDB may abort. A run that aborts is a stopped run, which the
   model has. A run that waits and then goes on is a behaviour Postgres has
   and MongoDB may lack, so it is a false alarm at worst. The current lock
   rule over-approximates both readings of the docs.
3. **Retried callback** *(adds behaviours)*. The body of a `withTransaction`
   may run any number of times. Every attempt but the last aborts, and only
   the last commits. Code after the callback sees the last attempt.
4. **Rollback of acknowledged writes** *(adds behaviours)*. This applies
   with `w: 1` or an unknown write concern, and with `majority` when
   `writeConcernMajorityJournalDefault` is `false` or unknown. A committed write, and every
   later write built on it, may later be undone, back to the last version a
   majority had ([M-rollback]). This applies to commits too. With `local`
   reads, a read may also see a write that is later undone. To encode it,
   keep the versions not yet acknowledged by a majority, and let a step
   either advance the majority point or drop that suffix *(derived)*.
5. **Stale reads** (from the shared list) *(adds behaviours)*. They apply to
   reads from secondaries, and to `local` or `majority` reads, since a
   deposed primary can serve them across a failover ([J-340], [M-iso]).
   `linearizable` reads of one document are exact.
6. **A cursor repeats rows** *(adds behaviours)*. A `read_many` element may
   be the tracked row in more than one iteration, each time with the status
   the row had then ([M-iso]).
7. **Upsert by filter** *(adds behaviours)*. An upsert whose filter matches
   no document inserts, even when the row exists in another status. With no
   unique field in the filter, one upsert alone makes a second row, and two
   concurrent upserts may both create. On one tracked row, the later
   statements that name the row by that filter may hit either row
   ([M-upsert]).

Rules 4 and 5 need no scenario to keep the contract. They will raise false
alarms on code that reads and then writes without a guard, which is the code
they should flag.

### Where a false pass is most likely

In order of how much a wrong mapping removes:

1. **Prisma's `where.status` taken as a guard.** It is a read and a write by
   id ([P-write]). Its safety comes from a transaction under the client's
   concerns.
2. **A transaction taken as one atomic step without its concerns.** Jepsen
   found read skew and lost writes under the defaults, and transactions
   ignore collection-level concerns ([J-426]).
3. **An operation inside the callback without `{ session }`.** It runs
   outside the transaction, so the atomicity and rollback the IR would give
   it do not exist. Mapped as a plain statement outside the transaction, it
   is still a false pass. Take a run that reads PAID in the session, then
   writes SHIPPED without it, then reads again in the session. The second
   read returns PAID from the snapshot, and the run writes CANCELLED over a
   terminal SHIPPED. READ COMMITTED rules make that second read see SHIPPED.
4. **An upsert read as "write if the row exists".** An upsert guarded by
   `status: 'PAID'` on an order already CANCELLED does not do nothing. It
   creates a second order, SHIPPED, which a later `findOne({ orderId })` may
   pick ([M-upsert]).
5. **`doc.save()` and hooks.** `save()` writes by `_id` with no status in its
   filter. A hook can rewrite the filter or the update where the extractor
   does not look ([MG-guide]).
6. **`w: 1` treated as durable.** Take the payment from case 01, refunded
   and acknowledged with `w: 1`. A failover rolls it back to PAID, and a late
   `payment.failed` guarded by `status: { $ne: 'REFUNDED' }` lands. The model
   says REFUNDED is final, while the database left it ([M-rollback]).
7. **A cursor taken as holding a row once.** A cron that walks
   `find({ status: 'DUE' }).sort({ nextRunAt: 1 })` and moves `nextRunAt`
   forward can see the same document again and charge it twice ([M-iso]).
8. **`$ne`/`$nin` mapped like Prisma's `not`/`notIn`.** Those also match a
   document without the field ([M-ne], [M-nin]). A guard the IR reads as
   "status is not X" also lets through documents with no status. Whether a
   Mongoose create always sets the status depends on defaults and validators
   *(to verify)*.
9. **Reads taken as current.** With a read preference of `secondary*`
   (often in the connection string, not in the code), every read can be
   stale ([M-iso]).

### Corpus cases that would prove it

Each case has twins, `expected.toml`, a hand-written `expected-ir.json` and
a scenario, as in [`corpus/README.md`](../../corpus/README.md#adding-a-case).
The first five run on Mongoose.

| Case | Planted bug | Breaks | Rule it proves |
|---|---|---|---|
| M1, port of 01 | `findOneAndUpdate` guarded by `$nin` that misses REFUNDED | terminal-is-final | filters as guards; `$nin` and `missing` |
| M2, port of 02 without a transaction | `findById`, test, then `updateOne({ _id })`; fixed puts the status in the filter | terminal-is-final, no-stale-transition | the filter is re-checked under concurrency ([M-atom]) |
| M3, port of 02 in `withTransaction` | the read passes `{ session }` and the write does not; fixed passes it to both and declares `snapshot`/`majority` | no-stale-transition | the missing session is `havoc`; rule 1 without failures (fixed must pass: the write conflict aborts the race) |
| M4, a cursor | the cron above re-charges a document its own update moved forward in the index | a user promise on a charge counter | rule 6; v1's "a row once" gives a false pass |
| M5, upsert | an upsert guarded by the status runs on an order in another status and makes a second document; the later transitions split between them; fixed puts a unique index on `orderId` and drops the status from the upsert filter | a user promise per document | rule 7; create-or-write chosen by the filter |
| M7, `save()` | `findById`, test, change the status, `save()`; fixed sets `optimisticConcurrency` | terminal-is-final, no-stale-transition | `save()` is unguarded without the option |
| M6, Prisma 6 on MongoDB | the fixed twins of 01 and 02 on the `mongodb` provider must keep their verdicts, with a server-side delay between Prisma's `find` and its `update_many` | the same as 01, 02 | what Prisma's `update` is ([P-write]), and whether its transaction keeps the guard |

### Scenarios on the real database

- **Required (rules that remove behaviours):** M2, M3 and M6 on a
  single-node replica set (`mongod --replSet` in Docker). Transactions do
  not run without one ([P-mongo]). The harness interleaver
  (`corpus/harness/src/interleave.ts`) holds a caller after a query returns.
  Its MongoDB version can hook driver command monitoring or Mongoose
  middleware. That forces the read-to-write gap in M2 and M3. M6 needs to
  hold inside a single Prisma call, between its `find` and its write, so the
  delay has to come from the server. MongoDB's test fail points are the
  candidate *(to verify)*.
- **Useful (rules that add behaviours):** rollback and stale reads (rules 4
  and 5) need a three-node replica set and a partition or a killed primary,
  as in Jepsen's setup. That is heavy for CI. These rules keep the contract
  without it, so the scenario is a later item and can run outside CI.
- **Conformance:** every M scenario records a trace from command
  monitoring, and `conform` reads it as it reads Postgres traces.

### Verdict for MongoDB

Build it, in two steps.

1. **Mongoose (and the native driver), single-document statements.** Use
   the filters as guards, `missing`, `delete`, create-or-write, the cursor
   rule, `save()`, and stale reads and rollback by default. Transactions
   stay READ COMMITTED, and an operation without the session is `havoc`.
   This step is sound with M1, M2, M4, M5 and M7.
2. **Transactions as one step under a declared `snapshot`/`majority`, and
   Prisma's connector**, each only after its scenario (M3, M6) passes, and
   rule 1 only by declaration. Until then,
   Prisma on MongoDB is a read and an unguarded write inside a READ
   COMMITTED transaction. That is sound and noisy.

## DynamoDB

### What DynamoDB guarantees

**One item.**
- The four CRUD operations are atomic ([D-items]).
- "Conditional writes check their conditions against the most recently
  updated version of the item", and a failed condition returns
  `ConditionalCheckFailedException` ([D-items]).

That is model rule 2, with no locks and no waiting: the check and the write
are one step, and a miss throws.

**Create-or-write.**
- `UpdateItem` "Edits an existing item's attributes, or adds a new item to
  the table if it does not already exist" ([D-update]). The developer guide
  calls it an upsert ([D-items]).
- With `PutItem`, "the new item completely replaces the existing item"
  ([D-put]).
- Neither acts like Prisma's `update`, which throws when the row is
  missing.

**Reads.**
- Eventually consistent reads are the default, and they "might not reflect
  the results of a recently completed write operation" ([D-read]).
- With `ConsistentRead: true`, a read reflects "the updates from all prior
  write operations that were successful" ([D-read]).
- "All reads from GSIs and streams are eventually consistent" ([D-read]).
  Changes reach a GSI "within a fraction of a second, under normal
  conditions" ([D-gsi]). That is a typical figure, not a bound.

**Transactions.**
- `TransactWriteItems` "groups up to 100 write actions in a single
  all-or-nothing operation", and `ConditionCheck` tests an item the
  transaction does not write ([D-txn]). One transaction cannot target the
  same item with more than one action ([D-txn]).
- A transaction is one request: the code cannot read, decide and write
  inside it.
- The isolation table ([D-txn]):
  - `PutItem`, `UpdateItem`, `DeleteItem` and `GetItem` are serializable
    with respect to transactions;
  - `Query` and `Scan` are read-committed;
  - `BatchWriteItem` as a whole is not serializable, though each action in
    it is.
- A standard write that collides with a transaction fails with
  `TransactionConflictException`. A cancelled transaction fails with
  `TransactionCanceledException`, which the SDKs do not retry ([D-txn]).
- A transactional write that updates an item in the middle of a `Query` or
  `Scan` may or may not show in the rest of that read ([D-txn]).
- A `ClientRequestToken` makes a retry idempotent for 10 minutes
  ([D-twi]). The developer guide asks for one only "If you are not using an
  AWS provided SDK" ([D-txn]), which implies the SDKs fill it in.

**Batches.** `BatchWriteItem` is atomic per item, not as a whole. Failed
items come back in `UnprocessedItems`, and its puts and deletes take no
conditions ([D-batch]).

**Retries.**
- The SDKs retry transient errors (timeouts, I/O failures, 5xx) and
  throttling, by default ([SDK-retry]).
- An atomic counter is "not idempotent", and a retry after a failed
  `UpdateItem` "would risk updating the counter twice" ([D-items]).
- A conditional write "can be *idempotent* if the conditional check is on
  the same attribute that is being updated" ([D-items]).

Any other retried write lands again whenever its condition still holds:
one without a condition, with `attribute_exists(pk)`, or with a condition on
another attribute. Other runs can write between the two landings
*(derived)*. Take X writing `SET #s = :shipped` under `attribute_exists(pk)`;
it lands and its response is lost. A refund then moves SHIPPED to CANCELLED,
and X's retry lands, CANCELLED to SHIPPED.

For a status transition guarded on its own attribute, idempotence cuts the
wrong way. Take
`SET #s = :shipped` with the condition `#s = :paid`. If the first attempt
lands and its response is lost, the retry fails its condition. The code gets
`ConditionalCheckFailedException` for a write that happened *(derived)*.

**TTL.** "Items with valid, expired TTL attributes might be deleted by the
system at any time, typically within a few days after their expiration"
([D-ttl]), and reads return them until then ([D-ttl-exp]).

**Global tables.**
- In multi-Region eventual consistency (MREC), a conflict is resolved by
  "last writer wins" ([D-global]). Even a strongly consistent read "may
  return stale data if the item was last updated in a different Region"
  ([D-global]).
- In MREC, "Conditional writes evaluate the condition expression against
  the version of the item in the Region", and transactions are atomic only
  in their Region ([D-global]).
- Multi-Region strong consistency (MRSC) evaluates conditions "against the
  latest version of an item", and does not support transactions
  ([D-global]).

**Independent tests.** Jepsen has no analysis of DynamoDB ([J-index]). A
managed service cannot be partitioned from outside. What DynamoDB
guarantees rests on AWS's documentation and on AWS's own papers. Those say
strongly consistent reads are served by the leader replica and eventually
consistent reads by any replica ([A-ATC22]). They also say a transaction is
"submitted as a single request" and serializable "with respect to other
DynamoDB operations" ([A-ATC23]).

### Mapping onto the IR

DynamoDB has no schema, and TypeScript types are not runtime guarantees
([`ir.md`, point 5](../ir.md#what-the-corpus-changed)). So an entity has to
be declared. `anabasis.toml` gives the table, its key attributes and, for
single-table designs, how the entity's keys look (`pk = "ORDER#{id}"`), plus
the status attribute and its states. ElectroDB or Dynamoose entity
definitions can supply the same thing later.

| In the code (`@aws-sdk/lib-dynamodb`) | In the IR |
|---|---|
| `GetCommand` | `read` of the row named by its key, with `consistency: strong \| eventual` (new; eventual unless `ConsistentRead: true`) |
| `QueryCommand`, `ScanCommand` (and their paginators, or the `LastEvaluatedKey` loop) | `read_many`, eventual on a GSI. The pagination loop is a recognized `for_each`, not a `while` (which is `havoc` in v1). On a GSI, or on an index whose sort key the loop changes, an element may be the tracked row in more than one iteration (rule 8). |
| `PutCommand` | create-or-write of every attribute. With `attribute_not_exists(pk)` it is a `create` that throws `ConditionalCheckFailedException` when the item exists. |
| `UpdateCommand` | create-or-write. With `attribute_exists(pk)` it is a plain `write`. `ConditionExpression` gives `where` and `match`; `UpdateExpression` (`SET`, `ADD`, `REMOVE`) gives `to` and `set`. |
| `DeleteCommand` | `delete` (new), guarded by its condition |
| `TransactWriteCommand` | a `transaction` of kind `batch` (new): its writes and condition checks, one atomic step that may be cancelled, with no code between them |
| `TransactGetCommand` | reads in one atomic step |
| `BatchWriteCommand`, `BatchGetCommand` | one step per item, unordered, with no conditions |
| `catch (e) { if (e instanceof ConditionalCheckFailedException) … }` | the "did not match" branch of the write, or the "exists" branch of the create (new; v1 turns every `try`/`catch` into `havoc`) |
| `ExecuteStatementCommand` (PartiQL), expressions built at run time | `havoc` |
| DynamoDB Streams consumers | a process (a framework adapter) |
| TTL on the table, global tables | declared in `anabasis.toml`. TTL is a process that deletes the row at any time. MREC is outside the first adapter: under it, neither "`ConsistentRead` is strong" nor "a condition is a guard" is sound, so a table declared MREC is refused and an undeclared one is checked as one-Region, with the assumption printed. |

`ExpressionAttributeNames` and `ExpressionAttributeValues` have to be
resolved before a condition means anything: `#s = :paid` is a guard only
once `#s` is `status` and `:paid` is `'PAID'`. A placeholder the extractor
cannot resolve makes the condition `"any"`. A dropped condition only matches
more, and on `UpdateItem` it also allows the create, so it stays sound.

### New model rules

1. **One request, one step** *(no change)*. Every request is one step: no
   locks, no interactive transactions, nothing waits. The Postgres lock rules
   do not apply. A standard write that collides with a transaction fails
   ([D-txn]), which is a stopped run.
2. **Batch transactions** *(nothing new on one row)*. A
   `TransactWriteItems` is one atomic step. It can hold at most one action
   on the tracked row ([D-txn]), so on that row it is one conditional write
   that may also be cancelled. Conditions on other items are opaque. What
   removes behaviours is the guard of its condition, the same as for a
   single conditional write (D1, D2). The atomicity across items cannot be
   seen with one row, and the model gains nothing from it.
3. **Create-or-write** *(adds behaviours compared with a write that throws
   on a missing row)*. A write on an absent row creates it, with only the
   attributes the write sets. That is the case a deleted or never-created
   item comes back from.
4. **Stale reads** *(adds behaviours)*, from the shared list, for every
   eventual read and every GSI read. A read's version may be older than the
   run's own last write.
5. **Retry ambiguity** *(adds behaviours)*. A write the SDK may retry
   lands from one to max-attempts times ([SDK-retry]). Each landing is a
   step of its own that tests the condition again, with other runs in
   between. The run's last attempt decides what the code sees: success, a
   `ConditionalCheckFailedException` for a write that landed before, or
   another error once the attempts or the retry budget run out ("When the
   available tokens are exhausted, the SDK returns the error without
   retrying", [SDK-retry]). `TransactWriteItems` is exempt from landing twice
   while the SDK fills its token ([D-txn], [D-twi]), but it can still land and
   end in an error. Uncaught, the error is a run that stopped after its
   write. Caught by name, it is a new branch: "matched" and "the code thinks
   it did not".
6. **TTL deletes** *(adds behaviours)*, when the table has TTL. The row may
   become absent at any time ([D-ttl]).
7. **Missing attribute** *(adds behaviours)*. A comparison on a missing
   attribute takes both outcomes until a scenario pins it ([D-ops]).
8. **Pages repeat rows** *(adds behaviours)*. A paginated `Query` or `Scan`
   on a GSI, or on an index whose sort key the loop changes, may return the
   tracked row in more than one iteration ([D-gsi], [D-txn]) *(derived)*. This
   is MongoDB's cursor rule.

### Where a false pass is most likely

1. **`UpdateItem` mapped as Prisma's `update`.** Missing rows would throw in
   the model and be created in DynamoDB ([D-update]). A late webhook then
   brings back an item that was deleted or never existed, in a status with
   no other attributes.
2. **Reads taken as strongly consistent.** Eventual is the default
   ([D-read]). A run that writes CONFIRMED and then reads PENDING through a
   helper takes a branch the model cannot reach.
3. **A retried write taken to land once.** It can land again after another
   run's write (the refund above), and a caught
   `ConditionalCheckFailedException` can mean "your write landed"
   ([D-items], [SDK-retry]) *(derived)*.
4. **A conditional `PutItem` that cannot throw.** In v1 a create always
   succeeds, so the code's "already exists" branch would be unreachable.
5. **Conditions misread.** Unresolved placeholders, `<>` against a missing
   attribute ([D-ops], [D-put]), or `attribute_exists` on the wrong path.
   Each could make a guard look tighter than it is.
6. **`BatchWriteItem` taken as atomic.** It is not ([D-batch]), and the code
   usually retries `UnprocessedItems` in a loop.
7. **A paginated index read taken as holding a row once.** See rule 8.
8. **TTL and MREC global tables ignored.** TTL deletes at any time
   ([D-ttl]). Under MREC, conditions are checked in one Region and the last
   writer wins ([D-global]). Both are deployment settings the code does not
   show.

### Corpus cases that would prove it

| Case | Planted bug | Breaks | Rule it proves |
|---|---|---|---|
| D1, port of 01 | `UpdateCommand` whose condition `NOT #s IN (...)` misses REFUNDED | terminal-is-final | conditions as guards; placeholders |
| D2, port of 02 | eventual `GetCommand`, test, then an `UpdateCommand` with no condition; fixed adds `#s = :paid` | terminal-is-final, no-stale-transition | rule 1 |
| D3, resurrection | an order archived by `DeleteCommand`; a late carrier event's `UpdateCommand` without `attribute_exists(pk)` recreates it as SHIPPED; fixed adds the condition | a user promise (an existing order has an amount) | rule 3; `delete` |
| D4, read your own write | `confirm` writes CONFIRMED, then a helper's eventual `GetCommand` sees PENDING and expires it; fixed reads with `ConsistentRead: true` | terminal-is-final | rule 4 |
| D5, a batch transaction | the booking's guard sits in a `ConditionCheck` on the room item while the booking's own write is unconditional, so a cancel lands; fixed puts the condition on the booking's write | no-stale-transition | rule 2: only the condition on the tracked item guards it |
| D6, a retry | a webhook's conditional write is retried by the SDK after its response is dropped; the code catches `ConditionalCheckFailedException` as "someone else shipped it" and writes a compensation | a user promise on a counter | rule 5 |
| D7, a page loop | a cron pages a GSI on `status = DUE` sorted by `nextRunAt` and moves `nextRunAt` forward, charging an item twice; fixed charges with a condition on the period it read | a user promise on a charge counter | rule 8 |

### Scenarios on the real database

- **Required:** D1, D2, D3, D5, D6 and D7 on DynamoDB Local in Docker. Forcing
  interleavings works as on Postgres, with an SDK middleware that holds a
  caller after its command returns. D6 needs a middleware that lets the
  request reach DynamoDB Local and then fails the response once, so the SDK
  retries.
- **Not possible locally:** DynamoDB Local says "Read operations are
  eventually consistent. However, due to the speed of DynamoDB local…, most
  reads appear to be strongly consistent", and "`TransactionConflictExceptions`
  aren't thrown" ([D-local]). D4 and the GSI lag cannot be forced. Neither
  can a transaction conflict.
  - Rules 4 and 7 add behaviours, so they keep the contract without a
    scenario. D4 runs in `check` and `conform` only, with the scenario
    noting it cannot reproduce on Local.
  - Running it on real AWS would cost money. It is a decision for the
    maintainer, not part of this adapter.
- **Conformance:** the SDK middleware records each command when it returns.
  A trace from DynamoDB Local never shows a stale read, so `conform` cannot
  test rule 4 on it.

### Verdict for DynamoDB

Build it, first. The model needs rules 3 to 8, which only add behaviours.
The rule that removes behaviours is the one v1 already has: a condition is
a guard. Its proof (D1, D2, D5) runs on DynamoDB Local. The work is the data-access adapter: parsing
the command objects and the expression grammar, the declared entities, and
the recognized catch.

## Order, and why DynamoDB first

**DynamoDB first.** Its model is the smaller change. No new rule removes
behaviours, and DynamoDB Local can check the one it keeps from v1 (a
condition is a guard). Its false passes come
from mapping mistakes (create-or-write, conditions, the catch), which
hand-written `expected-ir.json` files catch.

**MongoDB second.** It is more common under NestJS. But its guarantees
depend on concerns the code often does not state, and Jepsen found its
transactions weaker than documented. Its cheapest path, Prisma, hides a
read-then-write. Its first step without transactions is still worth doing
early, and could run alongside DynamoDB if someone needs it.

This ordering is a product decision, recorded on
[#33](https://github.com/IsraelAraujo70/anabasis/issues/33) with the
alternative. Building MongoDB first through Mongoose, for reach, is the
alternative.

## Open points for the first spike

- MongoDB: with the native driver (Mongoose answers it, [MG-txn]), does an
  operation without the session inside `withTransaction` block on the
  transaction's document lock? (M3)
- MongoDB: does an outside write wait for a transaction's write or get a
  write conflict? The docs say both ([M-txn-prod]). The model allows both,
  but the scenario should record which one happens.
- MongoDB: can a test fail point delay the server between Prisma's `find`
  and its `update_many`? (M6)
- Mongoose: do creates always set the status (defaults), and do updates
  validate the enum (update validators)? The answer decides how often
  `missing` and values outside the enum come up.
- DynamoDB: what does `a = :v` and `a <> :v` give on a missing attribute?
  One DynamoDB Local call answers it.
- DynamoDB: does the AWS SDK v3 fill `ClientRequestToken` for
  `TransactWriteItems`? The developer guide implies it ([D-txn]); the SDK
  source settles it.

## Sources

MongoDB manual (version 9.0, read 2026-11-30):

- [M-atom] Atomicity and transactions: <https://www.mongodb.com/docs/manual/core/write-operations-atomicity/>
- [M-iso] Read isolation, consistency, and recency: <https://www.mongodb.com/docs/manual/core/read-isolation-consistency-recency/>
- [M-txn] Transactions: <https://www.mongodb.com/docs/manual/core/transactions/>
- [M-txn-prod] Production considerations (transactions): <https://www.mongodb.com/docs/manual/core/transactions-production-consideration/>
- [M-txn-app] Drivers API (transactions in applications): <https://www.mongodb.com/docs/manual/core/transactions-in-applications/>
- [M-rc] Read concern: <https://www.mongodb.com/docs/manual/reference/read-concern/>
- [M-wc] Write concern: <https://www.mongodb.com/docs/manual/reference/write-concern/>
- [M-rollback] Rollbacks during replica set failover: <https://www.mongodb.com/docs/manual/core/replica-set-rollbacks/>
- [M-causal] Causal consistency and read and write concerns: <https://www.mongodb.com/docs/manual/core/causal-consistency-read-write-concerns/>
- [M-retry] Retryable writes: <https://www.mongodb.com/docs/manual/core/retryable-writes/>
- [M-upsert] `db.collection.updateOne()`: <https://www.mongodb.com/docs/manual/reference/method/db.collection.updateOne/>
- [M-fau] `db.collection.findOneAndUpdate()`: <https://www.mongodb.com/docs/manual/reference/method/db.collection.findOneAndUpdate/>
- [M-ne] `$ne`: <https://www.mongodb.com/docs/manual/reference/operator/query/ne/>
- [M-nin] `$nin`: <https://www.mongodb.com/docs/manual/reference/operator/query/nin/>

Mongoose:

- [MG-txn] Transactions in Mongoose: <https://mongoosejs.com/docs/transactions.html>
- [MG-guide] Schemas (`versionKey`, `optimisticConcurrency`): <https://mongoosejs.com/docs/guide.html>

Jepsen:

- [J-index] Analyses: <https://jepsen.io/analyses>
- [J-426] MongoDB 4.2.6 (Kingsbury, 2020): <https://jepsen.io/analyses/mongodb-4.2.6>
- [J-364] MongoDB 3.6.4 (Patella, 2018): <https://jepsen.io/analyses/mongodb-3-6-4>
- [J-340] MongoDB 3.4.0-rc3 (Kingsbury, 2017): <https://jepsen.io/analyses/mongodb-3-4-0-rc3>

Prisma (engines at tag `6.19.0`):

- [P-mongo] MongoDB database connector: <https://www.prisma.io/docs/orm/v7/core-concepts/supported-databases/mongodb>
- [P-rel] Prisma releases (8.0 release candidates with MongoDB): <https://github.com/prisma/prisma/releases>
- [P-update-read] single `update` reads the id with the filter first: <https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/query_graph_builder/write/update.rs#L42-L47>
- [P-write] `update_records`, find the ids then `update_many` by id: <https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/connectors/mongodb-query-connector/src/root_queries/write.rs#L143-L183>
- [P-update] `update` flags its graph transactional without `UpdateReturning`: <https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/query_graph_builder/write/update.rs#L84-L86>, and `updateMany` always: <https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/query_graph_builder/write/update.rs#L110-L117>
- [P-exec] transactional graphs run in a transaction, retried on transient errors: <https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/executor/execute_operation.rs#L183-L252>
- [P-caps] the MongoDB connector's capabilities (no `UpdateReturning`): <https://github.com/prisma/prisma-engines/blob/6.19.0/psl/psl-core/src/builtin_connectors/mongodb.rs#L20-L40>

Amazon DynamoDB developer guide and API reference (read 2026-11-30):

- [D-read] Read consistency: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/HowItWorks.ReadConsistency.html>
- [D-items] Working with items (conditional writes, atomic counters, idempotency): <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/WorkingWithItems.html>
- [D-ops] Comparison operator and function reference: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/Expressions.OperatorsAndFunctions.html>
- [D-txn] Transactions (isolation levels, conflicts, tokens): <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/transaction-apis.html>
- [D-update] `UpdateItem`: <https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_UpdateItem.html>
- [D-put] `PutItem`: <https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_PutItem.html>
- [D-twi] `TransactWriteItems`: <https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_TransactWriteItems.html>
- [D-batch] `BatchWriteItem`: <https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_BatchWriteItem.html>
- [D-gsi] Global secondary indexes: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/GSI.html>
- [D-ttl] Time to Live: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/howitworks-ttl.html>
- [D-ttl-exp] Working with expired items: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/ttl-expired-items.html>
- [D-global] How global tables work: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/V2globaltables_HowItWorks.html>
- [D-local] DynamoDB Local usage notes: <https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.UsageNotes.html>
- [SDK-retry] AWS SDKs and Tools reference, retry behavior: <https://docs.aws.amazon.com/sdkref/latest/guide/feature-retry-behavior.html>

Papers by the vendors' engineers:

- [A-ATC22] Elhemali et al., "Amazon DynamoDB: A Scalable, Predictably Performant, and Fully Managed NoSQL Database Service", USENIX ATC 2022: <https://www.usenix.org/conference/atc22/presentation/elhemali>. "Only the leader replica can serve write and strongly consistent read requests." "Any replica of the replication group can serve eventually consistent reads."
- [A-ATC23] Idziorek et al., "Distributed Transactions at Scale in Amazon DynamoDB", USENIX ATC 2023: <https://www.usenix.org/conference/atc23/presentation/idziorek>. "DynamoDB transactions comprise a set of operations that are submitted as a single request and either succeed or fail without blocking." "TransactGetItems and TransactWriteItems are executed in a serializable order with respect to other DynamoDB operations."
- [A-TC19] Schultz, Avitabile, Cabral, "Tunable Consistency in MongoDB", PVLDB 12(12), 2019: <http://www.vldb.org/pvldb/vol12/p2071-schultz.pdf>. Section 8.2 measures w:1 write loss under failure: in their one-hour simulation, 1,297 to 22,174 of about 4 million acknowledged writes were lost, depending on network latency.
- [A-XM20] Davis, Hirschhorn, Schvimer, "eXtreme Modelling in Practice", PVLDB 13(9), 2020: <https://www.vldb.org/pvldb/vol13/p1346-davis.pdf>. MongoDB tried model-based trace-checking of its replication protocol against TLA+ and "decided MBTC was impractical for the MongoDB Server".

[M-atom]: https://www.mongodb.com/docs/manual/core/write-operations-atomicity/
[M-iso]: https://www.mongodb.com/docs/manual/core/read-isolation-consistency-recency/
[M-txn]: https://www.mongodb.com/docs/manual/core/transactions/
[M-txn-prod]: https://www.mongodb.com/docs/manual/core/transactions-production-consideration/
[M-txn-app]: https://www.mongodb.com/docs/manual/core/transactions-in-applications/
[M-rc]: https://www.mongodb.com/docs/manual/reference/read-concern/
[M-wc]: https://www.mongodb.com/docs/manual/reference/write-concern/
[M-rollback]: https://www.mongodb.com/docs/manual/core/replica-set-rollbacks/
[M-causal]: https://www.mongodb.com/docs/manual/core/causal-consistency-read-write-concerns/
[M-retry]: https://www.mongodb.com/docs/manual/core/retryable-writes/
[M-upsert]: https://www.mongodb.com/docs/manual/reference/method/db.collection.updateOne/
[M-fau]: https://www.mongodb.com/docs/manual/reference/method/db.collection.findOneAndUpdate/
[M-ne]: https://www.mongodb.com/docs/manual/reference/operator/query/ne/
[M-nin]: https://www.mongodb.com/docs/manual/reference/operator/query/nin/
[MG-txn]: https://mongoosejs.com/docs/transactions.html
[MG-guide]: https://mongoosejs.com/docs/guide.html
[J-index]: https://jepsen.io/analyses
[J-426]: https://jepsen.io/analyses/mongodb-4.2.6
[J-364]: https://jepsen.io/analyses/mongodb-3-6-4
[J-340]: https://jepsen.io/analyses/mongodb-3-4-0-rc3
[P-mongo]: https://www.prisma.io/docs/orm/v7/core-concepts/supported-databases/mongodb
[P-rel]: https://github.com/prisma/prisma/releases
[P-update-read]: https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/query_graph_builder/write/update.rs#L42-L47
[P-write]: https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/connectors/mongodb-query-connector/src/root_queries/write.rs#L143-L183
[P-update]: https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/query_graph_builder/write/update.rs#L84-L86
[P-exec]: https://github.com/prisma/prisma-engines/blob/6.19.0/query-engine/core/src/executor/execute_operation.rs#L183-L252
[P-caps]: https://github.com/prisma/prisma-engines/blob/6.19.0/psl/psl-core/src/builtin_connectors/mongodb.rs#L20-L40
[D-read]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/HowItWorks.ReadConsistency.html
[D-items]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/WorkingWithItems.html
[D-ops]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/Expressions.OperatorsAndFunctions.html
[D-txn]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/transaction-apis.html
[D-update]: https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_UpdateItem.html
[D-put]: https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_PutItem.html
[D-twi]: https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_TransactWriteItems.html
[D-batch]: https://docs.aws.amazon.com/amazondynamodb/latest/APIReference/API_BatchWriteItem.html
[D-gsi]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/GSI.html
[D-ttl]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/howitworks-ttl.html
[D-ttl-exp]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/ttl-expired-items.html
[D-global]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/V2globaltables_HowItWorks.html
[D-local]: https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.UsageNotes.html
[SDK-retry]: https://docs.aws.amazon.com/sdkref/latest/guide/feature-retry-behavior.html
[A-ATC22]: https://www.usenix.org/conference/atc22/presentation/elhemali
[A-ATC23]: https://www.usenix.org/conference/atc23/presentation/idziorek
[A-TC19]: http://www.vldb.org/pvldb/vol12/p2071-schultz.pdf
[A-XM20]: https://www.vldb.org/pvldb/vol13/p1346-davis.pdf
