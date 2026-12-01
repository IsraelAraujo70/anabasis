import type { Meter, Till } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Meter>('reading-floor', (m) => m.reading >= 0);
promise<Till>('cash-floor', (t) => t.cash.gte(0));
