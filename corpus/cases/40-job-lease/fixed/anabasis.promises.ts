import type { Job } from './src/generated/prisma/client.js';
import { lease } from './anabasis.js';
import { LEASE_MS } from './src/jobs/lease.js';

lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS);
