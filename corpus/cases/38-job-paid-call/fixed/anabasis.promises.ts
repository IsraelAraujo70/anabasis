import type { Job } from './src/generated/prisma/client.js';
import { GeocoderClient } from './src/jobs/geocoder.client.js';
import { calls, promise } from './anabasis.js';

// Every call to the provider is billed: at most one per attempt of a job.
promise<Job>('one-paid-call-per-attempt', (j) =>
  calls(GeocoderClient.prototype.geocode, (c) => c.jobId === j.id && c.attempt === j.attempts) <= 1);
