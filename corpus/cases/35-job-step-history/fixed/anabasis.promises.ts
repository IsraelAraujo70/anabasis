import type { Job } from './src/generated/prisma/client.js';
import { JobStatus } from './src/generated/prisma/enums.js';
import { ever, promise, step } from './anabasis.js';

// A step: a job moves to RUNNING only from the queue (QUEUED or RETRY), and
// only when it was never cancelled before.
step<Job>(
  'starts-only-from-the-queue',
  (before, after) =>
    before.status === after.status ||
    after.status !== JobStatus.RUNNING ||
    ((before.status === JobStatus.QUEUED || before.status === JobStatus.RETRY) &&
      !ever(before, (j) => j.status === JobStatus.CANCELLED)),
);

// History: a job that was ever cancelled never reaches DONE.
promise<Job>('cancelled-never-done', (j) => j.status !== JobStatus.DONE || !ever(j, (past) => past.status === JobStatus.CANCELLED));
