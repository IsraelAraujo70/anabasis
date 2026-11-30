import type { Prisma } from './src/generated/prisma/client.js';
import { JobStatus, QueueStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

type JobInQueue = Prisma.JobGetPayload<{ include: { queue: true } }>;

// No job runs in a paused queue: a pause waits for the running jobs to
// finish, and no job starts in a paused queue.
promise<JobInQueue>(
  'no-job-runs-in-a-paused-queue',
  (j) => j.status !== JobStatus.RUNNING || j.queue.status !== QueueStatus.PAUSED,
);
