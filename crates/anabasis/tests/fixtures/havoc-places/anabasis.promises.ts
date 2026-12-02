import type { Booking } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Booking>('amount-never-negative', (b) => b.amount >= 0);
