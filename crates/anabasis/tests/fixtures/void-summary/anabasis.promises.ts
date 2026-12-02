import type { Acct } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Acct>('bal-floor', (a) => a.bal >= 0);
