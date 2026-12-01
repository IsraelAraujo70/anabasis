import type { LedgerEntry, Payment } from './src/generated/prisma/client.js';
import { EntryKind } from './src/generated/prisma/enums.js';
import { promise, rows } from './anabasis.js';

promise<Payment>('at-most-one-reversal', (p) =>
  rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === EntryKind.REVERSAL).count() <= 1,
);
promise<Payment>('reversals-within-amount', (p) =>
  rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === EntryKind.REVERSAL).sum((e) => e.amount) <= p.amount,
);
