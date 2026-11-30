import type { Stock } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Stock>('units-never-negative', (s) => s.units >= 0);
