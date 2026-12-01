import type { Credit, Refund } from './src/generated/prisma/client.js';
import { promise, rows } from './anabasis.js';

promise<Refund>('credits-within-refund', (r) =>
  rows<Credit>((c) => c.refundId === r.id).sum((c) => c.amount) <= r.amount,
);
