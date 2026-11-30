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
 * PROVISIONAL until #40 lands: the sum of `value` over related rows, as in
 * `promise<Refund & { credits: Credit[] }>('...', r => sum(r.credits, c => c.amount) <= r.amount)`.
 */
export declare function sum<Row>(rows: Row[], value: (row: Row) => number): number;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;
