// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Whether `held` was true of `row` at some moment of its past, as the
 * database stored it, up to the moment `row` is about (now, in a `promise`;
 * the row before the step, in a `step`):
 * `ever(j, (past) => past.status === JobStatus.CANCELLED)`. An `ever` inside
 * `held` names the row of `held`. Only in a promise over one row.
 */
export declare function ever<Row>(row: Row, held: (row: Row) => boolean): boolean;

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status, enum and `Int` fields with each other
 * or with literals (an enum field with one of its values), and what a
 * provider did with the row (`gateway(p) === 'PAID'`) with its outcomes,
 * joined by `&&`, `||` and `!`, and ask `ever` about the row's past. With a
 * second parameter it must hold for every two different rows, and may also
 * compare their ids and foreign keys:
 * `promise<SeatHold>('one-active-hold-per-seat', (a, b) =>
 * a.seatId !== b.seatId || a.status !== 'ACTIVE' || b.status !== 'ACTIVE')`.
 */
export declare function promise<Row>(name: string, holds: (row: Row, other: Row) => boolean): void;

/**
 * Something that must hold for every step that changes what it names of a
 * row of `Row`, as the database stores it: `before` is the row before the
 * step, `after` the row after it. Creating the row is not a step. It must
 * hold when `before` and `after` are the same row, since a step that changes
 * nothing it names is not checked. The same expressions as `promise`, on
 * both rows, and `ever(before, ...)`:
 * `step<Job>('runs-from-the-queue', (b, a) => b.status === a.status || a.status !== JobStatus.RUNNING || b.status === JobStatus.QUEUED)`.
 */
export declare function step<Row>(name: string, holds: (before: Row, after: Row) => boolean): void;

/**
 * A row of `Row` that breaks `holds` keeps it again later: a run that left
 * it broken, or died halfway (a crash, a lost connection), is repaired by
 * what runs after it. Every run in progress keeps taking steps until it
 * ends or dies, at most one run dies, and every cron keeps firing; nothing
 * else has to start (a request, a message): `eventually<Payment>(
 * 'failed-payment-gets-refunded', (p) => p.status !== PaymentStatus.FAILED ||
 * rows<Refund>((r) => r.paymentId === p.id).count() >= 1)`. The same
 * expressions as a `promise` over one row. A `promise` says the row never
 * breaks; this says it does not stay broken.
 */
export declare function eventually<Row>(name: string, holds: (row: Row) => boolean): void;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;

/**
 * What an outside system (a payment gateway, a carrier, a queue) has done
 * with a row: `undefined` while it has done nothing, then one of its outcomes,
 * decided once and never changed. The database does not hold it; only
 * promises read it, as `gateway(row)`.
 */
export interface Provider<Row, Outcome extends string> {
  (row: Row): Outcome | undefined;
}

/**
 * Declares an outside system that does one thing per row of `Row`, at any
 * moment, ending in one of `outcomes`:
 * `const gateway = provider<Payment, 'PAID' | 'FAILED'>('gateway', ['PAID', 'FAILED'])`.
 * `answers` and `callback` say where the code hears from it; `assume` says
 * what it can be trusted to say.
 */
export declare function provider<Row, Outcome extends string>(
  name: string,
  outcomes: readonly Outcome[],
): Provider<Row, Outcome>;

/**
 * `fn` asks the provider about one row and returns what it did, or nothing
 * (`undefined`, or a throw: a timeout, after which the provider may or may
 * not have acted). `row` names the row from `fn`'s arguments:
 * `answers(gateway, GatewayClient.prototype.charge, (paymentId) => ({ id: paymentId }))`.
 */
export declare function answers<Row, Outcome extends string, Args extends unknown[]>(
  provider: Provider<Row, Outcome>,
  fn: (...args: Args) => Promise<NoInfer<Outcome> | undefined> | NoInfer<Outcome> | undefined,
  row: (...args: Args) => Partial<Row>,
): void;

/**
 * `fn` is an entry point the provider calls to report what it did with a
 * row; `report` reads the row and the outcome from its arguments:
 * `callback(gateway, GatewayWebhookController.prototype.handle, (e) => ({ row: { id: e.paymentId }, outcome: e.status }))`.
 * A callback may arrive any number of times, late, and in any order.
 */
export declare function callback<Row, Outcome extends string, Args extends unknown[]>(
  provider: Provider<Row, Outcome>,
  fn: (...args: Args) => unknown,
  report: (...args: Args) => { row: Partial<Row>; outcome: NoInfer<Outcome> },
): void;

/**
 * What the provider can be trusted to do. Nothing assumed, it is
 * adversarial: an answer or a callback may say anything, whatever the
 * provider did. `'honest'`: it acts once per row, a callback comes after
 * that and carries what it did, and an answer says what it did or nothing
 * (a gateway sends FAILED only for a payment it never charges, and never
 * retries one it declined).
 */
export type Assumption = 'honest';

export declare function assume<Row, Outcome extends string>(
  provider: Provider<Row, Outcome>,
  ...assumptions: Assumption[]
): void;

/**
 * A lease on `Row`: a run that writes the time it took the row into `takenAt`
 * owns it for `ms` milliseconds, or until another run takes it:
 * `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)`. Two promises follow,
 * `<name>/after-expiry` (a run takes a row another run holds only once that
 * lease ran out) and `<name>/fenced` (a run whose lease another run took
 * writes the row no more). `ms` is a literal or an imported constant.
 */
export declare function lease<Row>(name: string, takenAt: (row: Row) => Date | null, ms: number): void;

/**
 * Inside a promise over one row, the rows of another model tied to it:
 * `rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === EntryKind.REVERSAL)`.
 * `where` compares one foreign key of `Row` to the promise's model with the
 * promise row's id, with `===`; it may also test the status and enum fields
 * of `Row` against their values, with `===` and `!==`, joined by `&&`, `||`
 * and `!`.
 */
export declare function rows<Row>(where: (row: Row) => boolean): Rows<Row>;

/** The rows `rows(...)` selected, as the database has them committed. */
export interface Rows<Row> {
  /** How many there are. Compare it with an integer or an `Int` field of the promise's row. */
  count(): number;
  /** The total of one required `Int` field over them, 0 when there are none: `.sum((e) => e.amount)`. */
  sum(field: (row: Row) => number): number;
  /** Each of them passes `test`, a test of their status and enum fields; true when there are none. */
  every(test: (row: Row) => boolean): boolean;
  /** One of them at least passes `test`, a test of their status and enum fields; false when there are none. */
  some(test: (row: Row) => boolean): boolean;
}

/**
 * Inside a promise, how many calls to `fn` (a function that leaves the
 * process: a paid API, an email) have named the promise's row so far: its
 * argument is an object, and `where` ties one of its fields to the row's id
 * and may tie others to `Int` fields of the row:
 * `calls(GeocoderClient.prototype.geocode, (c) => c.jobId === j.id && c.attempt === j.attempts) <= 1`.
 * No rollback undoes a call.
 */
export declare function calls<Arg>(fn: (arg: Arg) => unknown, where: (arg: Arg) => boolean): number;

/** The rows of an outbox: `outbox<OutboxMessage>((m) => m.topic === 'order.paid')`. */
export interface Outbox<Row> {
  readonly row: Row;
}

/**
 * The rows of `Row` a consumer is fed with; `where` compares text fields of
 * the row with literals, joined by `&&`.
 */
export declare function outbox<Row>(where: (row: Row) => boolean): Outbox<Row>;

/**
 * `handler` (an entry point) runs only for a row of the outbox that a
 * committed transaction wrote, with that row's fields as its argument, any
 * number of times (at least once):
 * `delivers(OrderPaidConsumer.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.topic === 'order.paid'))`.
 * A consumer with no `delivers` may run for any message.
 */
export declare function delivers<Row>(handler: (message: Row) => unknown, from: Outbox<Row>): void;
