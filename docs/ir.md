# IR, version 0 (proposal for review)

The IR is the boundary between the extractor (TypeScript + Prisma schema in) and
the generator (TLA+ out). It is JSON. The extractor is tested up to the IR, the
generator from the IR, so both halves can be wrong independently and caught
independently.

This document proposes the shape, writes it out by hand for two corpus
projects, and lists the decisions the corpus forced. Nothing here is
implemented yet.

## What the corpus changed

Building the corpus against a real Postgres turned up places where the original
pattern table would have broken the contract (the model must contain every
behaviour the code can have).

1. **A transaction is not one atomic step.** Prisma's `$transaction(fn)` runs at
   the database default, `READ COMMITTED`. Each statement sees the latest
   committed data and a plain read takes no lock, so another transaction can
   commit between a read and the write that depends on it. Case
   `02-order-ship-cancel` reproduces it: `ship` reads PAID inside its
   transaction, `cancel` commits CANCELLED, `ship` writes SHIPPED. Modeling the
   transaction as one step would remove that interleaving and pass the buggy
   twin. The rule instead:
   - every database statement is one atomic step, inside a transaction or not;
   - a transaction contributes only its locks (held until it ends) and its
     rollback on `throw`;
   - `Serializable` is the exception: one atomic step that may also abort.
2. **The unit of interleaving is the database statement, not `await`.** Other
   requests run between any two awaited queries. An `await` on something that
   is not the database (an HTTP call to a provider) adds no interleaving the
   model does not already have, so it is not in the IR.
3. **One row per entity.** All five v1 promises speak about one record at a
   time, and the recognized operations never let one row's status decide
   another's. So the model holds one row per entity and every operation
   targets it or does nothing. The IR still records the row expression of every
   operation (`"row": "id"`, or `"*"` for a bulk `updateMany` whose `where`
   names no row), because lock keys are compared through it. When the id comes
   from `@default(uuid())` (every corpus model), no execution can hold the id
   before the `create` that makes it, so a `FOR UPDATE` always finds the row and
   the model takes its row lock unconditionally. A client-supplied id would
   break that: `FOR UPDATE` on a row that does not exist yet locks nothing.
4. **Locks are modeled only when recognized.** A lock only removes
   interleavings, so dropping one keeps the model sound (it can cause a false
   alarm, never a false pass). `SELECT ... FOR UPDATE` excludes every write to
   the row. An advisory lock excludes only holders of the same key, and two keys
   are the same only when the extractor can show it: `hashtext('account:' || id)`
   and `hashtext(id)` are different locks (case `03-account-lock-keys`).
5. **Types are not runtime guarantees.** A `data` object the extractor cannot
   see into (`data: dto`, `data: body`) may carry any `status` at run time,
   whatever its TypeScript type says, unless a validation pipe strips it.
   Opaque `data` therefore means "any status" and goes to `uncovered`.
6. **Raw SQL that writes a tracked table means "any status".** v1 does not
   read SQL beyond the lock patterns. Such a statement becomes a write of any
   status, unguarded, and is listed in `uncovered` (case `06`).
7. **Advisory locks come through `$executeRaw`.** `SELECT pg_advisory_xact_lock(...)`
   through `$queryRaw` fails at run time in Prisma 7 (it cannot deserialize
   `void`), so real code uses `$executeRaw`. Both are recognized.

The promises, stated so that the model checker can decide them, are in
[`corpus/README.md`](../corpus/README.md#the-promises).

## Shape

```text
{ ir, entities[], processes[], transition_tables[], uncovered[] }
```

**Entity**: a Prisma model with a `status` field typed by an enum.
`states` in enum order with their schema location, `default` (from
`@default`), and `terminal` (from `anabasis.toml`).

**Process**: an entry point that can run at any time, any number of times, with
any input, with up to N instances at once (N = 2 by default). `trigger` says
what it is (`http`, `kafka`, `bullmq`, `cron`) for the report; the model treats
them all alike, which covers duplicate and out-of-order delivery. `body` is the
code that runs, with helpers and services inlined; an operation that came from
a helper says so in `via`.

**Operations** (`body` items):

| `op` | Fields | From |
|---|---|---|
| `create` | `entity`, `status`: `{ "default": true }` or a literal or `"unknown"` | `create`, `upsert` (its `create` part) |
| `read` | `entity`, `row`, `bind`, `on_no_match` | `findUnique(OrThrow)`, `findFirst(OrThrow)` |
| `read_many` | `entity`, `where` | `findMany`; used as the source of `for_each` |
| `write` | `entity`, `row`, `where`, `to`, `on_no_match`, optional `bind` | `update`, `updateMany`, `upsert` (its `update` part), raw SQL |
| `lock` | `kind`: `row` (with `entity`, `row`) or `advisory` (with `key`) | `FOR UPDATE`, `pg_advisory_xact_lock` |
| `transaction` | `isolation`, `via`, `body` | `$transaction(fn)`, configured wrappers |
| `if` | `cond`, `then`, `else` | `if` / `?:` / `switch` arms |
| `for_each` | `source`, `body` | `for ... of` over a `read_many` result |
| `return`, `throw` | | |

- `where` is what the statement's WHERE says about the status: `"any"`,
  `{ "in": [...] }` or `{ "not_in": [...] }` (Prisma's literal, `in`, `notIn`
  and `not` all map onto these).
- `to` is a status literal or `"unknown"`.
- `on_no_match` is `"throw"` (`findUniqueOrThrow`, `update`) or `"noop"`
  (`updateMany`, `findUnique`).
- Writes that do not touch `status` are not in the IR.
- `cond` is `{ "status": <bind>, "in" | "not_in": [...] }`,
  `{ "matched": <bind of a write> }`, `"opaque"` (depends on data outside the
  model, so both branches are possible), or `and` / `or` / `not` of those.
- An advisory `key` is `{ "fn", "parts" }`, where a part is a string or
  `{ "row": <entity> }` (the id of the row this process works on), or
  `"unknown"`, which conflicts with nothing.
- `at` is `file:line:column`, relative to the project root, 1-based. Every
  operation has one; traces are translated through it.

## Example: `02-order-ship-cancel/buggy`

```json
{
  "ir": 0,
  "entities": [
    {
      "name": "Order",
      "status": { "field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:22:3" },
      "states": [
        { "name": "PENDING", "at": "prisma/schema.prisma:11:3" },
        { "name": "PAID", "at": "prisma/schema.prisma:12:3" },
        { "name": "SHIPPED", "at": "prisma/schema.prisma:13:3" },
        { "name": "DELIVERED", "at": "prisma/schema.prisma:14:3" },
        { "name": "CANCELLED", "at": "prisma/schema.prisma:15:3" }
      ],
      "default": "PENDING",
      "terminal": ["DELIVERED", "CANCELLED"]
    }
  ],
  "processes": [
    {
      "id": "OrdersController.create",
      "trigger": { "kind": "http", "route": "POST /orders" },
      "at": "src/orders/orders.controller.ts:14:3",
      "body": [
        { "op": "create", "entity": "Order", "status": { "default": true }, "at": "src/orders/orders.service.ts:11:12" }
      ]
    },
    {
      "id": "OrdersController.ship",
      "trigger": { "kind": "http", "route": "POST /orders/:id/ship" },
      "at": "src/orders/orders.controller.ts:19:3",
      "body": [
        {
          "op": "transaction", "isolation": "ReadCommitted", "via": "runTransaction",
          "at": "src/orders/orders.service.ts:16:12",
          "body": [
            { "op": "read", "entity": "Order", "row": "id", "bind": "order", "on_no_match": "throw",
              "at": "src/orders/orders.service.ts:17:27" },
            { "op": "if", "cond": { "status": "order", "not_in": ["PAID"] },
              "then": [{ "op": "throw", "at": "src/orders/orders.service.ts:19:9" }], "else": [],
              "at": "src/orders/orders.service.ts:18:7" },
            { "op": "write", "entity": "Order", "row": "id", "where": "any", "to": "SHIPPED", "on_no_match": "throw",
              "at": "src/orders/orders.service.ts:21:14" }
          ]
        }
      ]
    },
    {
      "id": "OrdersController.cancel",
      "trigger": { "kind": "http", "route": "POST /orders/:id/cancel" },
      "at": "src/orders/orders.controller.ts:24:3",
      "body": [
        {
          "op": "transaction", "isolation": "ReadCommitted", "via": "runTransaction",
          "at": "src/orders/orders.service.ts:27:12",
          "body": [
            { "op": "read", "entity": "Order", "row": "id", "bind": "order", "on_no_match": "throw",
              "at": "src/orders/orders.service.ts:28:27" },
            { "op": "if", "cond": { "status": "order", "not_in": ["PENDING", "PAID"] },
              "then": [{ "op": "throw", "at": "src/orders/orders.service.ts:30:9" }], "else": [],
              "at": "src/orders/orders.service.ts:29:7" },
            { "op": "write", "entity": "Order", "row": "id", "where": "any", "to": "CANCELLED", "on_no_match": "throw",
              "at": "src/orders/orders.service.ts:32:14" }
          ]
        }
      ]
    },
    {
      "id": "WebhooksController.payment",
      "trigger": { "kind": "http", "route": "POST /webhooks/payments" },
      "at": "src/webhooks/webhooks.controller.ts:22:3",
      "body": [
        { "op": "if", "cond": "opaque", "else": [], "at": "src/webhooks/webhooks.controller.ts:23:5",
          "then": [
            { "op": "write", "entity": "Order", "row": "event.orderId", "where": { "in": ["PENDING"] }, "to": "PAID",
              "on_no_match": "noop", "at": "src/webhooks/webhooks.controller.ts:24:13" }
          ] }
      ]
    },
    {
      "id": "WebhooksController.carrier",
      "trigger": { "kind": "http", "route": "POST /webhooks/carrier" },
      "at": "src/webhooks/webhooks.controller.ts:34:3",
      "body": [
        { "op": "if", "cond": "opaque", "else": [], "at": "src/webhooks/webhooks.controller.ts:35:5",
          "then": [
            { "op": "write", "entity": "Order", "row": "event.orderId", "where": { "in": ["SHIPPED"] }, "to": "DELIVERED",
              "on_no_match": "noop", "at": "src/webhooks/webhooks.controller.ts:36:13" }
          ] }
      ]
    }
  ],
  "transition_tables": [],
  "uncovered": []
}
```

The fixed twin differs by one operation at the top of each transaction (at
lines 17 and 29; the locations after it move down one line), which is what
makes the read and the write one exclusive section:

```json
{ "op": "lock", "kind": "row", "entity": "Order", "row": "id", "at": "src/orders/orders.service.ts:17:13" }
```

What the checker should find on the buggy twin, as a trace: `create`,
`payment` (PAID), `ship` reads PAID, `cancel` reads PAID, `cancel` writes
CANCELLED, `ship` writes SHIPPED at `orders.service.ts:21`. That breaks
`terminal-is-final` and `no-stale-transition`; `transition-is-guarded` fails
without the checker, on the IR alone, at lines 21 and 32.

## Example: `03-account-lock-keys/buggy`

The `if` arms that only write `failedLogins` are not in the IR.

```json
{
  "ir": 0,
  "entities": [
    {
      "name": "Account",
      "status": { "field": "status", "enum": "AccountStatus", "at": "prisma/schema.prisma:19:3" },
      "states": [
        { "name": "ACTIVE", "at": "prisma/schema.prisma:11:3" },
        { "name": "LOCKED", "at": "prisma/schema.prisma:12:3" },
        { "name": "SUSPENDED", "at": "prisma/schema.prisma:13:3" }
      ],
      "default": "ACTIVE",
      "terminal": []
    }
  ],
  "processes": [
    {
      "id": "AccountsController.create",
      "trigger": { "kind": "http", "route": "POST /accounts" },
      "at": "src/accounts/accounts.controller.ts:9:3",
      "body": [
        { "op": "create", "entity": "Account", "status": { "default": true }, "at": "src/accounts/accounts.service.ts:14:12" }
      ]
    },
    {
      "id": "AccountsController.failedLogin",
      "trigger": { "kind": "http", "route": "POST /accounts/:id/failed-logins" },
      "at": "src/accounts/accounts.controller.ts:15:3",
      "body": [
        {
          "op": "transaction", "isolation": "ReadCommitted", "at": "src/accounts/accounts.service.ts:19:12",
          "body": [
            { "op": "lock", "kind": "advisory", "key": { "fn": "hashtext", "parts": ["account:", { "row": "Account" }] },
              "via": ["src/accounts/accounts.service.ts:20:13"], "at": "src/accounts/account-lock.ts:8:9" },
            { "op": "read", "entity": "Account", "row": "id", "bind": "account", "on_no_match": "throw",
              "at": "src/accounts/accounts.service.ts:21:29" },
            { "op": "if", "cond": { "and": [{ "status": "account", "in": ["ACTIVE"] }, "opaque"] }, "else": [],
              "at": "src/accounts/accounts.service.ts:23:7",
              "then": [
                { "op": "write", "entity": "Account", "row": "id", "where": "any", "to": "LOCKED", "on_no_match": "throw",
                  "at": "src/accounts/accounts.service.ts:24:16" }
              ] }
          ]
        }
      ]
    },
    {
      "id": "AccountsController.reinstate",
      "trigger": { "kind": "http", "route": "POST /accounts/:id/reinstate" },
      "at": "src/accounts/accounts.controller.ts:20:3",
      "body": [
        {
          "op": "transaction", "isolation": "ReadCommitted", "at": "src/accounts/accounts.service.ts:55:12",
          "body": [
            { "op": "lock", "kind": "advisory", "key": { "fn": "hashtext", "parts": ["account:", { "row": "Account" }] },
              "via": ["src/accounts/accounts.service.ts:56:13"], "at": "src/accounts/account-lock.ts:8:9" },
            { "op": "read", "entity": "Account", "row": "id", "bind": "account", "on_no_match": "throw",
              "at": "src/accounts/accounts.service.ts:57:29" },
            { "op": "if", "cond": { "status": "account", "not_in": ["SUSPENDED"] }, "else": [],
              "then": [{ "op": "throw", "at": "src/accounts/accounts.service.ts:59:9" }],
              "at": "src/accounts/accounts.service.ts:58:7" },
            { "op": "write", "entity": "Account", "row": "id", "where": "any", "to": "ACTIVE", "on_no_match": "throw",
              "at": "src/accounts/accounts.service.ts:61:14" }
          ]
        }
      ]
    },
    {
      "id": "UnlockCron.unlockExpired",
      "trigger": { "kind": "cron", "schedule": "EVERY_MINUTE" },
      "at": "src/accounts/unlock.cron.ts:15:3",
      "body": [
        {
          "op": "for_each", "at": "src/accounts/unlock.cron.ts:21:5",
          "source": { "op": "read_many", "entity": "Account", "where": { "in": ["LOCKED"] }, "at": "src/accounts/unlock.cron.ts:17:23" },
          "body": [
            {
              "op": "transaction", "isolation": "ReadCommitted", "at": "src/accounts/accounts.service.ts:39:12",
              "via": ["src/accounts/unlock.cron.ts:22:13"],
              "body": [
                { "op": "lock", "kind": "advisory", "key": { "fn": "hashtext", "parts": ["account:", { "row": "Account" }] },
                  "via": ["src/accounts/accounts.service.ts:40:13"], "at": "src/accounts/account-lock.ts:8:9" },
                { "op": "read", "entity": "Account", "row": "id", "bind": "account", "on_no_match": "throw",
                  "at": "src/accounts/accounts.service.ts:41:29" },
                { "op": "if", "cond": { "or": [{ "status": "account", "not_in": ["LOCKED"] }, "opaque"] }, "else": [],
                  "then": [{ "op": "return", "at": "src/accounts/accounts.service.ts:43:9" }],
                  "at": "src/accounts/accounts.service.ts:42:7" },
                { "op": "write", "entity": "Account", "row": "id", "where": "any", "to": "ACTIVE", "on_no_match": "throw",
                  "at": "src/accounts/accounts.service.ts:45:13" }
              ]
            }
          ]
        }
      ]
    },
    {
      "id": "RiskDecisionsConsumer.onDecision",
      "trigger": { "kind": "kafka", "topic": "risk.decisions" },
      "at": "src/risk/risk-decisions.consumer.ts:18:3",
      "body": [
        { "op": "if", "cond": "opaque", "then": [{ "op": "return", "at": "src/risk/risk-decisions.consumer.ts:19:39" }], "else": [],
          "at": "src/risk/risk-decisions.consumer.ts:19:5" },
        {
          "op": "transaction", "isolation": "ReadCommitted", "at": "src/risk/risk-decisions.consumer.ts:20:11",
          "body": [
            { "op": "lock", "kind": "advisory", "key": { "fn": "hashtext", "parts": [{ "row": "Account" }] },
              "at": "src/risk/risk-decisions.consumer.ts:21:13" },
            { "op": "read", "entity": "Account", "row": "decision.accountId", "bind": "account", "on_no_match": "throw",
              "at": "src/risk/risk-decisions.consumer.ts:22:29" },
            { "op": "if", "cond": { "status": "account", "in": ["SUSPENDED"] }, "else": [],
              "then": [{ "op": "return", "at": "src/risk/risk-decisions.consumer.ts:23:55" }],
              "at": "src/risk/risk-decisions.consumer.ts:23:7" },
            { "op": "write", "entity": "Account", "row": "decision.accountId", "where": "any", "to": "SUSPENDED",
              "on_no_match": "throw", "at": "src/risk/risk-decisions.consumer.ts:24:13" }
          ]
        }
      ]
    }
  ],
  "transition_tables": [],
  "uncovered": []
}
```

The fixed twin differs only in the consumer's lock, which now goes through
`lockAccount` and so has the same key as everyone else:

```json
{ "op": "lock", "kind": "advisory", "key": { "fn": "hashtext", "parts": ["account:", { "row": "Account" }] },
  "via": ["src/risk/risk-decisions.consumer.ts:22:13"], "at": "src/accounts/account-lock.ts:8:9" }
```

`transition-is-guarded` holds on both twins (every status write is in a
transaction that locks before it reads). Only the checker tells them apart:
with different keys, the trace is `unlockExpired` reads LOCKED, `onDecision`
reads LOCKED and writes SUSPENDED, `unlockExpired` writes ACTIVE at
`accounts.service.ts:45`, on a status its condition no longer accepts.

## How the generator reads it (sketch for M2)

One TLA+ module per entity. Variables: `status` (the states plus `"absent"`
before the first `create`), a program counter and bound reads per process
instance, the holder of each lock, and the last transition. Every `create`,
`read`, `read_many`, `write` and `lock` is one action named after its `at`;
`if` on `"opaque"` is a choice; leaving a `transaction` releases its locks, and
a `throw` inside it after a write restores the status written. Promises:

- `terminal-is-final`, `follows-transition-table`: properties of each step's
  transition.
- `no-stale-transition`: an invariant on every write step, built from the
  status conditions on the path to it.
- `transition-is-guarded`: computed from the IR, no checker needed.
- `no-dead-state`: from the set of transitions the checker reaches.

## Open decisions

1. **The transaction rule above.** It replaces "a transaction is one atomic
   step" from the original pattern table. Recommendation: adopt it; the corpus
   shows the original rule passes a real bug.
2. **Prisma schema parser.** `psl` on crates.io is an unrelated crate (the
   Public Suffix List). Prisma's own parser lives only inside the
   `prisma-engines` monorepo, so reusing it means a git dependency on that
   repository. Recommendation: write a small parser for `enum`, `model`, fields
   and `@default`, which is all v1 reads.
3. **Single-row model.** Enough for the five v1 promises. Promises over many
   rows (M4 counters and sums) will need more than one row; that is a change to
   the generator, not to the IR.
