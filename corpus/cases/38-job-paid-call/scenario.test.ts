import { getQueueToken } from '@nestjs/bullmq';
import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseName,
  databaseUrl,
  expectConformance,
  Interleaver,
  isQuery,
  outcome,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { GeocodeProcessor as BuggyProcessor } from './buggy/src/jobs/geocode.processor.js';
import { GeocoderClient as BuggyGeocoder } from './buggy/src/jobs/geocoder.client.js';
import { JobsModule as BuggyJobsModule } from './buggy/src/jobs/jobs.module.js';
import { JobsService as BuggyJobsService } from './buggy/src/jobs/jobs.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { GeocodeProcessor as FixedProcessor } from './fixed/src/jobs/geocode.processor.js';
import { GeocoderClient as FixedGeocoder } from './fixed/src/jobs/geocoder.client.js';
import { JobsModule as FixedJobsModule } from './fixed/src/jobs/jobs.module.js';
import { JobsService as FixedJobsService } from './fixed/src/jobs/jobs.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import type { GeocodeRequest, GeocodeResult } from './fixed/src/jobs/geocoder.client.js';
import { GEOCODE_QUEUE } from './fixed/src/jobs/jobs.queue.js';

const CASE = '38-job-paid-call';

/** The billed provider, replaced: it records every call and answers from a script. */
class FakeGeocoder {
  readonly calls: { jobId: string; attempt: number }[] = [];
  constructor(private readonly answers: GeocodeResult['ok'][] = []) {}
  async geocode(request: GeocodeRequest): Promise<GeocodeResult> {
    this.calls.push({ jobId: request.jobId, attempt: request.attempt });
    const ok = this.answers.shift() ?? true;
    return ok ? { ok: true, lat: 0, lng: 0 } : { ok: false };
  }
}

/** The Redis queue, replaced: it records what was added. Delivery is the scenario's. */
class FakeQueue {
  readonly added: unknown[] = [];
  async add(_name: string, data: unknown): Promise<void> {
    this.added.push(data);
  }
}

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver, geocoder: FakeGeocoder) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  const queue = new FakeQueue();
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyJobsModule] }, BuggyPrismaService, prisma, [
      [BuggyGeocoder, geocoder],
      [getQueueToken(GEOCODE_QUEUE), queue],
    ]);
    return { app, queue, jobs: app.get(BuggyJobsService), processor: app.get(BuggyProcessor) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedJobsModule] }, FixedPrismaService, prisma, [
    [FixedGeocoder, geocoder],
    [getQueueToken(GEOCODE_QUEUE), queue],
  ]);
  return { app, queue, jobs: app.get(FixedJobsService), processor: app.get(FixedProcessor) };
}

// Interleaving: a worker claims the job and is held right after the claim;
// BullMQ delivers the same job to a second worker (the first looked stalled);
// then the first resumes. Neither run holds a lock: only the claim's filter
// keeps the second out.
describe('a geocode job delivered twice', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The claim accepts RUNNING: both runs call the provider in attempt 0.
      calls: [0, 0],
    },
    {
      variant: 'fixed' as const,
      // The second claim finds the job RUNNING, changes nothing and returns.
      calls: [0],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const geocoder = new FakeGeocoder();
    const { app, jobs, processor } = await boot(variant, interleaver, geocoder);
    const sql = await connectSql(CASE, variant);
    try {
      const job = await traceRun(() => jobs.enqueue('1 Main Street'));

      const firstHasClaimed = interleaver.pauseAfter(isQuery('Job', 'updateMany'));
      const first = outcome(traceRun(() => processor.run(job.id)));
      await untilHeld(firstHasClaimed, first);

      const second = outcome(traceRun(() => processor.run(job.id)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasClaimed.release();

      const [a, b] = await Promise.all([first, second]);
      const [row] = await sql<{ status: string; attempts: number }>`
        SELECT status::text, attempts FROM "Job" WHERE id = ${job.id}`;
      expect({
        secondWhileFirstHeld,
        first: a.ok,
        second: b.ok,
        calls: geocoder.calls.map((c) => c.attempt),
        row,
      }).toEqual({ secondWhileFirstHeld: 'settled', first: true, second: true, ...expected, row: { status: 'DONE', attempts: 0 } });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Why the promise is per attempt and not per job: a failed call is retried,
// and the retry is a new billed call, on both twins.
describe('a failed call', () => {
  it.each(['buggy', 'fixed'] as const)('%s is retried as the next attempt', async (variant) => {
    const geocoder = new FakeGeocoder([false, true]);
    const { app, jobs, processor, queue } = await boot(variant, new Interleaver(), geocoder);
    const sql = await connectSql(CASE, variant);
    try {
      const job = await traceRun(() => jobs.enqueue('2 Side Road'));
      await traceRun(() => processor.run(job.id));
      await traceRun(() => processor.run(job.id));
      const [row] = await sql<{ status: string; attempts: number }>`
        SELECT status::text, attempts FROM "Job" WHERE id = ${job.id}`;
      expect({ calls: geocoder.calls.map((c) => c.attempt), row, enqueued: queue.added.length }).toEqual({
        calls: [0, 1],
        row: { status: 'DONE', attempts: 1 },
        enqueued: 2,
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models (the promise that
// counts is listed as not checked against traces); the buggy run claims a RUNNING job, which the fixed model's claim cannot match.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
