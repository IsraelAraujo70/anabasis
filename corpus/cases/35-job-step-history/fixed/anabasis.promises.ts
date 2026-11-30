import type { Job } from './src/generated/prisma/client.js';
import { JobStatus } from './src/generated/prisma/enums.js';
import { promise, step } from './anabasis.js';

// A step: a job moves to RUNNING only from the queue (QUEUED or RETRY), and
// only when it was never cancelled before.
step<Job>(
  'starts-only-from-the-queue',
  (before, after, ever) =>
    before.status === after.status ||
    after.status !== JobStatus.RUNNING ||
    ((before.status === JobStatus.QUEUED || before.status === JobStatus.RETRY) &&
      !ever((j) => j.status === JobStatus.CANCELLED)),
);

// History: a job that was ever cancelled never reaches DONE.
promise<Job>('cancelled-never-done', (j, ever) => j.status !== JobStatus.DONE || !ever((past) => past.status === JobStatus.CANCELLED));
