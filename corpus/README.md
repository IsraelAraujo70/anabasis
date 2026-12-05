# Corpus

Small NestJS + Prisma + Postgres backends (one plain Express app, case 136), written from scratch, each with one
planted bug (`buggy/`) and the same code with the bug fixed (`fixed/`). It is
the acceptance test for the whole project: every milestone is judged by what
anabasis reports on these projects.

Each project holds:

- the backend (`prisma/schema.prisma`, `src/`), a normal NestJS app (or Express, wired by hand);
- `anabasis.toml`, what anabasis needs that the code does not say (which
  statuses are terminal, which functions wrap `$transaction`);
- `expected.toml`, the verdict anabasis must give for each promise, with the
  file and line a counterexample may end at, what it must list as not covered,
  and real problems the v1 abstraction knows it cannot see;
- `expected-ir.json`, the [IR](../docs/ir.md) `anabasis extract` must produce,
  written and reviewed by hand (never copied from the extractor's output);
- for the cases whose bug only a promise of the user's sees,
  `anabasis.promises.ts` (the same in both twins) and the `anabasis.d.ts`
  `anabasis init` writes; `expected.toml` gives each of those promises a
  verdict under `[user.<name>]`, with every step that can break it.

Each case has `scenario.test.ts`, which runs both twins against a real
Postgres and shows the bug happening in `buggy/` and not in `fixed/`.

## The promises

v1 checks these on every entity with a `status` enum, without the user writing
anything. A *transition* is a write that changes the status of an existing
row; a write that leaves the status as it was is not one, and neither is a
`create` (it sets the initial status, which `no-dead-state` uses).

| Promise | Holds when |
|---|---|
| `terminal-is-final` | No transition leaves a terminal status. |
| `transition-is-guarded` | Each status write, on its own, enforces where it starts from: its `where` constrains `status`, or it runs in a transaction that took a lock (`FOR UPDATE`, an advisory lock: a `row` or `key` lock in the IR) before the read whose status the code tested. Checked on the code alone, write by write: it asks whether a guard is there, not whether other writers respect the same lock. That second question belongs to `no-stale-transition`. |
| `no-stale-transition` | When a transition lands, the status still satisfies every condition on it that the code tested on the way there. A write that reads PENDING, tests "PENDING or PAID" and lands on PAID is fine; one that lands on SHIPPED is stale. This is how "two concurrent executions do not take the same record to different states" is decided. Checked over every interleaving. |
| `no-dead-state` | Every status is reachable, and every non-terminal status has a transition out. |
| `follows-transition-table` | When the code declares a `*_PREDECESSORS` table, every transition it can make is in it. |

`n/a` means the promise does not apply: the entity has no terminal status, no
table is declared, or the project has no entity with a status.

Promises a user writes (`anabasis.promises.ts`) hold when no step leaves a
committed row breaking them ([how they are checked](../docs/model.md#user-promises)).

## Cases

| Case | Domain | Planted bug | Breaks | Shown by |
|---|---|---|---|---|
| `01-payment-late-failure` | payment provider webhook | `payment.failed` guarded by `notIn` a list that misses REFUNDED | terminal-is-final | a late retry turns a refunded payment into FAILED |
| `02-order-ship-cancel` | order fulfilment | read-then-write in a READ COMMITTED transaction, no lock | terminal-is-final, transition-is-guarded, no-stale-transition | `ship` held after its read while `cancel` commits: a cancelled order ships |
| `03-account-lock-keys` | login lockout, Kafka fraud verdicts | the consumer's advisory lock key differs from everyone else's | no-stale-transition | the unlock cron held after its read while a fraud suspension commits: the suspension is lifted |
| `04-booking-awaiting-payment` | hotel booking | new AWAITING_PAYMENT status, webhook still expects PENDING | no-dead-state | a paid booking never confirms or completes |
| `05-shipment-transition-table` | carrier scans on a BullMQ queue | one handler writes its own guard instead of using the table | follows-transition-table | IN_TRANSIT -> DELIVERED, which the table forbids |
| `06-ticket-raw-autoclose` | support tickets | cron closes idle tickets with raw SQL and no status filter | terminal-is-final, transition-is-guarded | spam and unanswered tickets get closed |
| `07-subscription-pause` | subscription billing | `pause()` stamps `pausedAt` but never sets PAUSED | no-dead-state | a paused customer is invoiced |
| `08-stock-oversell` | inventory, on a model with no status | `reserve` reads the stock, tests it and decrements in three statements | `stock-never-negative` (user) | two reservations of the last unit leave the stock at -1 |
| `09-wallet-close-deposit` | wallet | `close` tests a zero balance on a read and writes CLOSED in another statement | `closed-wallet-is-empty` (user), transition-is-guarded | a deposit lands in between: a closed wallet keeps the money |
| `20-order-cas-webhook` | order fulfilment webhooks | the webhook writes by `id` alone after testing the status it read; the fix is a compare-and-set on that status | terminal-is-final, transition-is-guarded, no-stale-transition, follows-transition-table | a cancel commits while the shipping webhook is held after its read: a cancelled order ships |
| `21-payment-provider-ref` | payment provider webhook | the webhook finds the payment by our id, not by `providerRef`, which only the request's last write sets | terminal-is-final, no-stale-transition | `charge.succeeded` beats the answer to `charge`: the late PROCESSING write lands on PAID |
| `22-order-uuidv7` | order fulfilment, ids made with `uuidv7()` | read-then-write with no lock, as case 02 | terminal-is-final, transition-is-guarded, no-stale-transition | a cancelled order ships; the fixed twin's lock needs the app-made id to count as generated |
| `23-order-mapper` | order fulfilment through a domain mapper | the same race, with every guard on `OrderMapper.toDomain(row)` | terminal-is-final, transition-is-guarded, no-stale-transition | a cancelled order ships; the fixed twin needs the mapper followed |
| `24-ledger-entry-type` | ledger lines with a `type` enum, on a model with no status | `bookFee` reads, tests and increments in three statements | `fee-booked-at-most-once` (user, over `type`) | a call and its retry book the fee of one debit twice |
| `123-reservation-mirror-table` | hotel reservations, an enum mirroring the database's keying a `Partial` transition table | the front desk's cancel writes its own "anything but COMPLETED" guard instead of going through the table | terminal-is-final, follows-transition-table | a reservation marked NO_SHOW is cancelled afterwards |
| `48-payout-parent-lock` | payouts of a transfer, serialized by the transfer's row lock | `cancel` forgets to lock the payout's transfer before its read | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel lands between a send's read and its write: a cancelled payout is sent |
| `25-order-ambient-tx` | orders through repositories on an ambient client | the stock is read and tested before `runInTx` opens the transaction that locks the row | `stock-never-negative` (user) | two orders for the last unit leave the stock at -1 |
| `26-payment-provider-catch` | payment provider call in a `try` | the catch writes FAILED by id, with no status in the `where` | terminal-is-final, transition-is-guarded, no-stale-transition | the webhook settles PAID while the call times out; the catch overwrites it and voids a paid charge |
| `27-wallet-decimal` | wallet, `Decimal(19,4)` balance | `withdraw` tests `balance.lt(amount)` in one transaction and decrements in another | `balance-never-negative` (user) | two withdrawals of the whole balance leave it at -10.5000 |
| `28-booking-seats` | seat holds for a show, several rows per entity | `hold` looks for an active hold of the seat and creates one in two statements, with no lock | `one-active-hold-per-seat` (user, over two rows) | two holds of one seat both find none: the seat has two active holds |
| `35-job-step-history` | job queue with attempts | `retry` revives a FAILED job without asking whether it was cancelled (the worker's stop report took it CANCELLED -> FAILED) | `starts-only-from-the-queue` (user, a step), `cancelled-never-done` (user, history) | a cancelled job runs again and finishes DONE |
| `36-workflow-plan` | workflow plan | `finish` creates the steps of `NEXT_STEPS[type]` whatever the outcome | `no-dependents-before-done` (user) | a failed or retried step leaves a dependent step a worker can claim |
| `37-order-outbox-ship` | order paid, outbox, Kafka shipping consumer | the consumer books a parcel on every delivery, with no processed-message marker | `order-ships-once` (user) | the connector delivers the one `order.paid` row twice: two parcels. A message the outbox did not write ships the order again on both twins, so only the outbox link makes the fix correct |
| `38-job-paid-call` | BullMQ job calling a billed geocoding API | the claim also accepts RUNNING jobs, to pick up stalled ones | `one-paid-call-per-attempt` (user) | BullMQ hands the job to a second worker while the first is on it: two billed calls in attempt 0 |
| `39-payment-honest-provider` | card gateway with store credit, declared provider | `checkout` takes a charge with no answer (a timeout) for a decline and gives the store credit back | `no-credit-back-for-a-charged-card` (user, under `assume(gateway, 'honest')`) | the gateway charged the card and lost its answer: the customer paid and keeps the credit |
| `40-job-lease` | job queue with redelivery | `take` takes a running job over without reading the clock, `finish` writes without the delivery's fencing token | `job-lease/after-expiry`, `job-lease/fenced` (user, a `lease`) | a redelivery inside the lease takes the job over; a worker that lost its lease overwrites the result |
| `42-cegar-voucher-top-up` | gift voucher with a balance limit | `topUp` commits the increment, then tests the limit and undoes the excess with a second write | `balance-within-limit` (user) | another session reads 7 on a voucher limited to 5; the fixed twin, which tests inside the transaction and rolls back, was a false alarm before refinement (#24) |
| `43-order-di-tokens` | order fulfilment wired through `@Inject(ORDER_STORE)` (`Symbol` token via `useExisting` + `useFactory` in a re-exported module, `@Global()` Prisma) and an abstract `OrderFulfillment` bound via `useClass` | `PrismaOrderFulfillment.ship` reads through the injected store, tests PAID, and updates by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `ship` is held after its read: a cancelled order ships. Before #66 both injected calls were havoc on both twins |
| `44-payment-strategy-map` | captures through a constant map of strategy objects picked by the payment's method | the wallet strategy writes CAPTURED by id alone; the card and transfer ones from AUTHORIZED | terminal-is-final, transition-is-guarded, no-stale-transition | a void commits while the capture is held after its read: a voided payment is captured. Before #66 the call on the strategy was a havoc and the fixed twin broke there too |
| `45-job-callback` | background jobs completed through callbacks (runtime-chosen factory closures and an inline arrow) passed to a worker helper that runs them inside `$transaction` | the export completion callback writes DONE by id alone after the worker helper tested RUNNING | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `complete` is held after its read: a cancelled job is marked DONE |
| `29-ledger-double-post` | payment ledger, provider webhook | `payment.failed` matches a payment already FAILED and writes a reversal on every delivery that matched | `at-most-one-reversal`, `reversals-within-amount` (user, over related rows) | a redelivered failure gives the money back twice |
| `30-job-batch-complete` | job batches | the settle counts the jobs and completes the batch in another statement, while adding a job reads the batch with a plain read | `completed-batch-has-only-done-jobs` (user, over related rows) | a job joins a batch that is being completed: a COMPLETED batch with a PENDING job |
| `31-transfer-lock-parent` | transfer split into payouts | a payout credits itself, sums the transfer's payouts and rolls back when over, with no lock on the transfer | `payouts-within-amount` (user, over related rows) | two payouts both sum before either commits: more paid out than received |
| `32-refund-unique` | refund webhooks credit a customer | a credit has no unique key: the "already credited?" check is the only guard | `credits-within-refund` (user, over related rows) | two deliveries of one `refund.succeeded` both pass the check: the refund is credited twice |
| `33-job-queue-paused` | job queue with a pause | the claim's `where` does not ask the job's queue to be ACTIVE | `paused-queue-runs-nothing` (user) | a job enqueued into a paused queue is claimed and runs |
| `34-job-claim-parent-filter` | job queue with a pause | the same claim; the pause counts the running jobs from a `findMany` in memory | `no-job-runs-in-a-paused-queue` (user, `promise<Job & { queue: Queue }>`) | a job runs in a paused queue |
| `41-payment-failed-refunded` | payment declined by the provider | FAILED and its refund written in two autocommit statements | `failed-payment-is-refunded` (user) | the run dies between the writes: a failed payment never gets its credit back, even when the provider redelivers |
| `99-order-consumer-catch` | Kafka shipping consumer on a generic base class that catches its handler's error | `onFailure` puts the order ON_HOLD by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | the notification fails after the order shipped, or `order.paid` comes again for a cancelled order: the catch holds it, and releasing it ships a cancelled order |
| `98-payment-client-subclass-tx` | card payments through `runTransaction`, a method of the service's `PrismaClient` subclass with an after-commit queue | `void` queues its VOIDED write to run after the commit, outside the row lock | terminal-is-final, transition-is-guarded, no-stale-transition | a capture lands while the void is at the gateway: the money is taken and the payment says VOIDED |
| `125-order-after-commit-notify` | orders whose every change tells the customer from an after-commit hook with `void`, through a notification row, a mailer, and a retry the delivery's own hook starts again | `cancel` reads and tests the order before taking its row lock | terminal-is-final, transition-is-guarded, no-stale-transition | a ship commits while the cancel is between its read and its write: a shipped order is cancelled. Before write summaries the hook was a havoc of every entity and the fixed twin broke there too |
| `52-payment-admin-scope` | payment webhook and a back office, with `[scope]` excluding the back office | `charge.failed` filters by `providerRef` alone | terminal-is-final, transition-is-guarded | a slow retry of `charge.failed` lands after the refund: REFUNDED -> FAILED. The back-office override sets any status on both twins, by design; only the declared scope makes the fixed twin pass, and the report names the override as an excluded writer |
| `121-booking-static-tx-store` | room bookings through `runTransaction`, whose store is a static field of a helper class re-exported by a barrel | `cancel` reads and tests the booking before the transaction that locks it | terminal-is-final, transition-is-guarded, no-stale-transition | a check-in commits while the cancel is held after its read: a checked-in guest's booking is cancelled |
| `122-order-domain-save` | orders saved back as domain objects (`const { id, lines, ...rest } = order; update(id, { ...rest })`) | `ship` reads, tests and saves with no transaction and no lock | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while the ship is held after its read: a cancelled order ships |
| `120-booking-unrelated-writes` | room bookings, a transaction opened by a method of the `PrismaClient` subclass; unrelated files swap array items, group by a computed key, `Object.assign(this, init)` and `bind(this)` | `confirm` reads the booking before locking its row | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while the deposit webhook is held after its read: a cancelled booking is confirmed. The writes elsewhere made every status test opaque and the subclass's method lost before #120 |
| `124-payment-logged-cas` | card payment webhooks that log two fields of the event first | `advance` writes by id alone after testing the status it read; the fix is a compare-and-set | terminal-is-final, transition-is-guarded, no-stale-transition, follows-transition-table | a void commits while the capture webhook is held after its read: a voided payment is captured. The log made the whole event unknown before #124, so the fixed twin's compare-and-set named no row |
| `126-payout-rail-choice` | payouts sent through one of three rails, the rail picked at run time by a factory (a registry's `switch`), a ternary on the amount and a `??` fallback, around a transaction in a wrapper with a `try/catch` | the instant rail's `settle` writes SETTLED by id alone after its caller tested SENT | terminal-is-final, transition-is-guarded, no-stale-transition | a return commits while the settle (webhook or nightly statement) is held after its read: a returned payout is settled. Before #66 each call on a picked rail was a havoc and the fixed twin broke there too |
| `127-order-nested-lines` | orders created with nested `lines: { create: body.lines }` from the request body and bulk-appended via `orderLine.createMany` | `ship` reads PAID and updates SHIPPED by id alone with no transaction and no lock | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `ship` is held after its read: a cancelled order ships. Before #127 the opaque nested `lines` create and `orderLine.createMany` both havocked `Order` and broke the fixed twin |
| `131-order-hook-summary` | orders whose every transition starts a fire-and-forget `void` hook that calls `fetch`, parses `response.json()` and `response.text()`, logs via NestJS `Logger`, and writes only untracked `AuditLog` and `Order.syncedAt` through a statically known handler | `ship` reads PAID inside `$transaction` and writes SHIPPED by id alone without taking `FOR UPDATE` first | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `ship` is held after its read: a cancelled order ships. Before #131 calling `response.json()`, `response.text()`, or an injected library logger inside a `void` hook collapsed its write summary to havoc of every entity and broke the fixed twin |
| `136-order-express-expiry` | orders in a plain Express app (routes, a `setInterval` worker, services and a repository wired by hand), checked in generic mode with the services in scope | the expiry worker lists the unpaid orders, then cancels each by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a payment and a shipment land while the worker is held after its list: a shipped order is cancelled. With no framework adapter only generic mode finds the entry points, and only the scope keeps the repository's `setStatus` out of the fixed twin |
| `97-payment-monorepo-capture` | card payments in an Nx-style monorepo (`apps/api`, `libs/*`, `paths` aliases in a base tsconfig, solution-style root; `/** */` doc comments in the schema) | `capture` reads AUTHORIZED and writes CAPTURED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a void commits while the warehouse's capture is held after its read: a voided payment is captured |
| `150a-booking-object-shorthand` | room bookings in generic mode through method shorthands on an exported object (`export const bookingHandlers = { async confirm(...) {} }`) | `confirm` reads PENDING and updates CONFIRMED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `confirm` is held after its read: a cancelled booking is confirmed |
| `150b-ticket-nested-handlers` | support tickets in generic mode through nested exported handler objects (`api.tickets.lifecycle.*`) | `resolve` reads IN_PROGRESS and updates RESOLVED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a close commits while `resolve` is held after its read: a closed ticket is resolved |
| `150c-order-async-handler` | orders in generic mode through functions handed to an `asyncHandler` wrapper in exports | `shipOrder` reads PAID and updates SHIPPED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `shipOrder` is held after its read: a cancelled order ships |
| `150d-payment-class-expr` | card payments in generic mode through an exported class expression and an aliased class expression | `PaymentWebhook.handleFailure` omits REFUNDED from its `notIn` guard | terminal-is-final | a late failure overwrites a refunded payment: REFUNDED -> FAILED |
| `150e-job-overload-field-alias` | background jobs in generic mode through an alias of an overloaded function (`claim = claimJob`) and public class fields holding functions (`cancel = doCancel`) | `JobRunner.cancel` reads the job and writes CANCELLED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | `finish` marks the job DONE while `cancel` is held after its read: a done job is cancelled |
| `150f-payout-union-destructured` | payouts in generic mode through union-typed (`InstantPayoutRepo \| BatchPayoutRepo`) and destructured object parameters holding unexported repository classes | `BatchPayoutRepo.settle` reads SENT and writes SETTLED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a return commits while `settlePayout` on the batch rail is held after its read: a returned payout is settled |
| `100a-order-conditional-spread` | order fulfilment whose `updateMany` builds `data` with conditional spreads (`...(markShipped ? { status: OrderStatus.SHIPPED } : {})`, `...(trackingCode && { trackingCode })`) | `fulfill` reads PAID and writes by id alone | terminal-is-final, transition-is-guarded, no-stale-transition, follows-transition-table | a cancel commits while `fulfill` is held after its read: a cancelled order ships. Before #100 the conditional spread collapsed `data` to unknown and broke `follows-transition-table` on both twins |
| `100b-payment-cast-where` | card payments whose capture writes its compare-and-set and parent-account status filter through TypeScript casts (`as`, `satisfies`, `<T>`, `!`) inside `AND` with a conditional spread in `where` | `capture` reads an active account and authorized payment, then writes CAPTURED without the parent-account status filter | `no-capture-on-frozen-account` (user, `promise<Payment & { account: Account }>`) | the account is frozen while `capture` is held after its read: a payment is captured on a frozen account. Before #100 the casts and `AND` wrapper dropped the fixed twin's filters |
| `100c-order-sync-row-helper` | order batch shipping that validates fetched `findMany` rows through synchronous helper methods called without `await` (`hasCancelled`, `assertAllPaid`) | `shipBatch` loops over the fetched rows and writes SHIPPED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `shipBatch` is held after `findMany`: a cancelled order ships. Before #100 calling the synchronous row-loop helpers without `await` turned both twins into unawaited-DB havoc |
| `200-order-partial-update-spreads` | order partial-update (`patchDetails`, `confirm`) linked to `Shipment` whose `data` carries >5 conditional spreads (overflowing `MAX_COND_LEAVES`) plus a helper-computed mutable JSON field (`this.serializeMeta`) | `confirm` reads PENDING and writes PAID by id alone | terminal-is-final, transition-is-guarded, no-stale-transition, follows-transition-table | a cancel commits while `confirm` is held after its read: a cancelled order becomes PAID. Before #200 overflowing `CondObj` and the mutable helper spread made `data` opaque with empty `absent`, havocing `Shipment` and wiping `Order.status` to unknown on both twins |
| `59-payment-webhook-decorator` | payment settlement webhook declared via a custom library decorator (`@WebhookHandler('payment.settled')`) configured under `[entry_points] decorators`, racing an HTTP refund route | `onSettled` reads AUTHORIZED and writes SETTLED by id alone | terminal-is-final, transition-is-guarded, no-stale-transition | a refund commits while the settlement webhook is held after its read: a refunded payment becomes SETTLED. Without `[entry_points] decorators` the webhook is omitted from the model and listed in `uncovered` |
| `65-order-filter-status-write` | order fulfilment whose `findAll` builds a local Prisma filter (`where.status = status`), copies into `new OrderResponseDto()`, tags a mapper result with `Object.assign(target, { exported: true })`, accumulates into `summary.byCustomer[k]`, and writes a `Buffer` header | `ship` reads PAID and writes SHIPPED by id alone with no transaction and no lock | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `ship` is held after its read: a cancelled order ships. Before #65 the unrelated writes turned `order.status` tests opaque project-wide, hiding `no-stale-transition` and breaking the fixed twin |
| `61-order-havoc-symmetry` | order unit allocation (`allocate`) alongside six equivalent in-transaction cleanup handlers (`OrderCleanupController.purge*`) that each havoc `Order` via `deleteMany` inside `$transaction` | `allocate` reads `remaining`, tests it, and decrements by id alone; the six cleanup routes havoc `Order` inside `$transaction` | `remaining-never-negative` (user) | two concurrent allocations of the last unit oversell `remaining` to -1; the six equivalent in-transaction havoc-only processes collapse to one representative without losing any violation place or exploding the state space |
| `60-order-readonly-batch-promise-all` | order fulfilment whose `findAll` runs a read-only batch `$transaction([findMany, count])`, `summary` runs read-only `Promise.all([findUnique, count])` inside `try`/`catch`, and `ship` loads `[order, customer]` via read-only `Promise.all` before shipping | `ship` reads `[order, customer]` via `Promise.all`, checks `order.status !== PAID`, and updates SHIPPED by id alone with no status filter in `where` | terminal-is-final, transition-is-guarded, no-stale-transition | a cancel commits while `ship` is held after `Promise.all`'s read: a cancelled order ships. Before #60 the read-only batch `$transaction([...])` and `Promise.all([...])` havocked `Order` and broke the fixed twin |
| `57-order-dto-nested-write` | order creation and confirmation spreading `@Body()` NestJS DTOs under `ValidationPipe({ whitelist: true })` (plus an internal scalar `OrderItemDraft` domain model) into nested `OrderItem` writes alongside `Inventory` | `CreateOrderItemDto` and `UpdateOrderItemPatchDto` declare an optional `inventory` field, so a request carrying a nested `inventory` write passes `ValidationPipe` and mutates `Inventory.available` | `stock-never-negative` (user) | a request carrying an extra nested `inventory` write creates/updates `Inventory` to `available = -1` in `buggy`, while `ValidationPipe({ whitelist: true })` strips the undeclared key in `fixed` (leaving zero nested-write havoc on `Inventory` for both DTO spreads and the internal `OrderItemDraft` model) |
| `213-order-ambient-context-wrapper` | orders through a Proxy-backed `PrismaClient` subclass (`DbService` returning `new Proxy(this, { get })`, declared in `[transactions] ambient`) whose `runTransaction` opens transactions via private `openTransaction` -> `super.$transaction`, manages `{ tx, afterCommit }` through static `TxContext`, accepts both `(tx)` and `()` callbacks, and replays snapshotted `afterCommit` hooks alongside an unrelated dynamic write (`headers[key] = value`) | `cancel` reads the order and writes CANCELLED by id alone without a compare-and-set `where.status` or row lock | terminal-is-final, transition-is-guarded | `ship` commits `PAID -> SHIPPED` while `cancel` is held after its read: a shipped order is cancelled. Before #213 the constructor `Proxy`, unrelated dynamic write, private `openTransaction` helper, `TxContext` static helper class, snapshot queue, and `(tx)` callback all turned `runTransaction` into havoc |

Between them the cases use every pattern of the v1 table: `update`,
`updateMany` and `upsert` with `status` literals, `in`, `notIn` and `not`;
interactive transactions directly and through a wrapper; `FOR UPDATE` and
advisory locks; helpers that write status or take locks; controllers,
webhooks, a Kafka consumer, a BullMQ processor and crons; and one raw SQL write
that v1 does not model exactly. Cases 08 and 09 add counters: `increment` and
`decrement`, a numeric filter in a write's `where`, tests of a read's field
and of inputs, a model with no status, and a promise over the status and a
number together. Case 36 adds constant lookup tables indexed by an input and
by a field of a read, and a loop over the array one of them returns.
number together. Case 40 adds time: a lease (`lease<Job>(...)`), `new Date()`
and `Date.now()` as reads of a clock, a wait tested against a stamp a read
saw, and a scenario that moves the clock the code reads by hand.

## How the scenarios work

- One database per project, recreated and pushed from its schema at the start
  of every run (`harness/src/global-setup.ts`).
- A trigger on every table with a `status` column records each committed
  status change. Scenarios assert on that history, so what they check is what
  Postgres stored.
- Races are forced, not hoped for. The scenario boots the project's real Nest
  module with a Prisma client extended to hold a chosen query's caller after
  the query returns (`harness/src/interleave.ts`). It holds execution A right
  after its read, runs B, and records whether B finished or waited on a lock
  (from `pg_stat_activity`), then releases A. That is the counterexample a
  model checker prints, replayed on the real database.
- Outside services (payment provider, Redis queue) are replaced; the code under
  test is not.
- Every scenario records the trace of both twins with the file `anabasis
  init` writes (`harness/src/trace.ts` imports it from
  `crates/anabasis/assets`), into `traces/<case>/<variant>.jsonl`, and ends
  with `anabasis conform` (M5): both traces conform to their own twin's
  models, and the buggy trace, moved to the fixed twin's paths, reads against
  the fixed model as the scenario says (it leaves the model, it has writes
  the fixed IR does not, or it also conforms).

## Running

```sh
docker compose up -d --wait   # Postgres 18 on localhost:5432
pnpm install
cargo build                   # at the repository root: the conformance gate runs target/debug/anabasis
npm install -g everystate@0.4.4
pnpm test                     # generates the Prisma clients, then runs every scenario
```

`CORPUS_DATABASE_URL` points the scenarios at another server, `ANABASIS_BIN`
at another anabasis binary. `cargo test`
at the repository root checks `expected.toml` against the code (every line it
cites contains its snippet, every status exists, every promise is broken by
some case), checks that the extractor produces every `expected-ir.json` and
lists exactly the `uncovered` of `expected.toml`, and that `anabasis check`,
run on every `expected-ir.json`, gives every verdict of `expected.toml` at
exactly its locations and with exactly its transitions, on everystate and on
TLC, without a database.

```sh
anabasis check cases/02-order-ship-cancel/buggy   # what the checker finds, and how
```

## Adding a case

A new pattern enters v1 only with a case here. A case needs both twins, a
scenario whose expected outcome differs between them (so it fails if either
twin is swapped for the other), an `expected.toml` whose every location is
checked by `cargo test`, and an `expected-ir.json` per twin, written by hand
first; when the extractor disagrees, decide against the code which one is
wrong. Domains stay generic (orders, payments, bookings,
tickets).
