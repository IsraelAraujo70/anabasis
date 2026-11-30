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
 * `holds` may compare the row's status and `Int` fields with each other or
 * with literals, joined by `&&`, `||` and `!`, and ask `ever` about the
 * row's past.
 */
export declare function promise<Row>(name: string, holds: (row: Row, ever: Ever<Row>) => boolean): void;

/**
 * Something that must hold for every step that changes a row of `Row`, as
 * the database stores it: `before` is the row before the step, `after` the
 * row after it, and `ever` asks about the moments up to `before`. Creating
 * the row is not a step. The same expressions as `promise`, on both rows:
 * `step<Job>('runs-from-the-queue', (b, a) => a.status !== JobStatus.RUNNING || b.status === JobStatus.QUEUED)`.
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
