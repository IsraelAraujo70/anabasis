import type { Order } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Order>('remaining-never-negative', (o) => o.remaining >= 0);
