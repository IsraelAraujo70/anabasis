import type { Queue } from './src/generated/prisma/client.js';
import { QueueStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

// A paused queue runs nothing: a pause waits for the running jobs to finish,
// and no job starts in a paused queue.
promise<Queue>('paused-queue-runs-nothing', (q) => q.status !== QueueStatus.PAUSED || q.running === 0);
