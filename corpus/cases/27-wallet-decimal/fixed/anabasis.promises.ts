import type { Wallet } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Wallet>('balance-never-negative', (w) => w.balance.gte(0));
