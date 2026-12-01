import type { Voucher } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Voucher>('balance-within-limit', (v) => v.balance <= 5);
