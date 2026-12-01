import type { Batch, Job } from './src/generated/prisma/client.js';
import { BatchStatus, JobStatus } from './src/generated/prisma/enums.js';
import { promise, rows } from './anabasis.js';

promise<Batch>('completed-batch-has-only-done-jobs', (b) =>
  b.status !== BatchStatus.COMPLETED || rows<Job>((j) => j.batchId === b.id).every((j) => j.status === JobStatus.DONE),
);
promise<Batch>('failed-batch-has-a-failed-job', (b) =>
  b.status !== BatchStatus.FAILED || rows<Job>((j) => j.batchId === b.id).some((j) => j.status === JobStatus.FAILED),
);
