import type { Meter } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Meter>('reading-floor', (m) => m.reading >= 0);
