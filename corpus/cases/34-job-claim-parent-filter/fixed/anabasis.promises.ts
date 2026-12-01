import type { Job, Queue } from './src/generated/prisma/client.js';
import { JobStatus, QueueStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

// No job runs in a paused queue: a pause waits for the running jobs to
// finish, and no job starts in a paused queue.
promise<Job & { queue: Queue }>(
  'no-job-runs-in-a-paused-queue',
  (j) => j.status !== JobStatus.RUNNING || j.queue.status !== QueueStatus.PAUSED,
);
