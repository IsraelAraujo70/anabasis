import type { Payout, Transfer } from './src/generated/prisma/client.js';
import { promise, rows } from './anabasis.js';

promise<Transfer>('payouts-within-amount', (t) =>
  rows<Payout>((o) => o.transferId === t.id).sum((o) => o.amount) <= t.amount,
);
