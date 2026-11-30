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
 * Something that must hold for every row of `Row` whenever no run is in
 * progress: every request, job and message handler that started has ended,
 * or died between two statements. For what a run restores only at its end:
 * `quiescent<Payment>('failed-payment-is-refunded', p => p.status !== PaymentStatus.FAILED || exists<Refund>(r => r.paymentId === p.id))`.
 */
export declare function quiescent<Row>(name: string, holds: (row: Row) => boolean): void;

/**
 * Whenever `when` holds for a row, `then` holds for it at once or later, as
 * long as every run that started keeps taking steps until it ends or dies
 * (a run may die, but not stall forever; nothing has to start a new run):
 * `eventually<Payment>('failed-payment-gets-refunded', p => p.status === PaymentStatus.FAILED, p => exists<Refund>(r => r.paymentId === p.id))`.
 */
export declare function eventually<Row>(name: string, when: (row: Row) => boolean, then: (row: Row) => boolean): void;

/**
 * Inside a promise: some row of `Other` matches `where`, which relates its
 * fields to the promise's row: `exists<Refund>(r => r.paymentId === p.id)`.
 */
export declare function exists<Other>(where: (other: Other) => boolean): boolean;
