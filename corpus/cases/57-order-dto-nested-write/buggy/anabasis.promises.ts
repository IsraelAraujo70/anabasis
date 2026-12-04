import type { Inventory } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Inventory>('stock-never-negative', (inv) => inv.available >= 0);
