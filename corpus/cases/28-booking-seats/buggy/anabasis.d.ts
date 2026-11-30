// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status and `Int` fields with each other or
 * with literals, joined by `&&`, `||` and `!`. With a second parameter it
 * must hold for every two different rows, and may also compare their ids and
 * foreign keys: `promise<SeatHold>('one-active-hold-per-seat', (a, b) =>
 * a.seatId !== b.seatId || a.status !== 'ACTIVE' || b.status !== 'ACTIVE')`.
 */
export declare function promise<Row>(name: string, holds: (row: Row, other: Row) => boolean): void;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;
