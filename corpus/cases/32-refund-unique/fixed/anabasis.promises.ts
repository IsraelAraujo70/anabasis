import type { Credit, Refund } from './src/generated/prisma/client.js';
import { promise, sum } from './anabasis.js';

// Provisional form of a sum over related rows: #40 settles the syntax.
promise<Refund & { credits: Credit[] }>('credits-within-refund', (r) => sum(r.credits, (c) => c.amount) <= r.amount);
