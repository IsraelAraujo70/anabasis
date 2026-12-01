// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Whether `held` was true of the row at some moment of its past, as the
 * database stored it, the present moment included:
 * `ever(j => j.status === JobStatus.CANCELLED)`. An `ever` inside `held` is
 * about the moments up to the one `held` looks at.
 */
export type Ever<Row> = (held: (row: Row) => boolean) => boolean;

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status, enum and `Int` fields with each other
 * or with literals (an enum field with one of its values), and what a
 * provider did with the row (`gateway(p) === 'PAID'`) with its outcomes,
 * joined by `&&`, `||` and `!`, and ask `ever` about the row's past.
 */
export declare function promise<Row>(name: string, holds: (row: Row, ever: Ever<Row>) => boolean): void;

/**
 * Something that must hold for every step that changes what it names of a
 * row of `Row`, as the database stores it: `before` is the row before the
 * step, `after` the row after it, and `ever` asks about the moments up to
 * `before`. Creating the row is not a step. It must hold when `before` and
 * `after` are the same row, since a step that changes nothing it names is
 * not checked. The same expressions as `promise`, on both rows:
 * `step<Job>('runs-from-the-queue', (b, a) => b.status === a.status || a.status !== JobStatus.RUNNING || b.status === JobStatus.QUEUED)`.
 */
export declare function step<Row>(
  name: string,
  holds: (before: Row, after: Row, ever: Ever<Row>) => boolean,
): void;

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
