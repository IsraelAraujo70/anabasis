// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status and `Int` fields with each other or
 * with literals, and use `rows(...)` of another model, joined by `&&`, `||`
 * and `!`.
 */
export declare function promise<Row>(name: string, holds: (row: Row) => boolean): void;

/**
 * Inside a promise, the rows of another model tied to the promise's row:
 * `rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === EntryKind.REVERSAL)`.
 * `where` must compare one field of `Row` with the promise row's `id` with
 * `===`; it may also test enum fields of `Row` against enum members with
 * `===` and `!==`, joined by `&&`, `||` and `!`.
 */
export declare function rows<Row>(where: (row: Row) => boolean): Rows<Row>;

/** The rows `rows(...)` selected, as the database has them committed. */
export interface Rows<Row> {
  /** How many there are. Compare it with an integer literal or an `Int` field of the promise's row. */
  count(): number;
  /** The total of one `Int` field over them, 0 when there are none: `.sum((e) => e.amount)`. */
  sum(field: (row: Row) => number): number;
  /** Each of them passes `test`, a test of their enum fields; true when there are none. */
  every(test: (row: Row) => boolean): boolean;
  /** One of them at least passes `test`, a test of their enum fields; false when there are none. */
  some(test: (row: Row) => boolean): boolean;
}

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;
