// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status and `Int` fields with each other or
 * with literals, joined by `&&`, `||` and `!`.
 */
export declare function promise<Row>(name: string, holds: (row: Row) => boolean): void;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;

/**
 * A lease on `Row`: a run that writes the time it took the row into `takenAt`
 * owns it for `ms` milliseconds, or until another run takes it:
 * `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)`. Two promises follow,
 * `<name>/after-expiry` (a run takes a row another run holds only once that
 * lease ran out) and `<name>/fenced` (a run whose lease another run took
 * writes the row no more). `ms` is a literal or an imported constant.
 */
export declare function lease<Row>(name: string, takenAt: (row: Row) => Date | null, ms: number): void;
