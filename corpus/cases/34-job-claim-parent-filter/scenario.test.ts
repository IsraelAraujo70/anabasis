import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseName,
  databaseUrl,
  expectConformance,
  history,
  type Sql,
  Interleaver,
  isQuery,
  outcome,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { JobsModule as BuggyJobsModule } from './buggy/src/jobs/jobs.module.js';
import { JobsService as BuggyJobsService } from './buggy/src/jobs/jobs.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { JobsModule as FixedJobsModule } from './fixed/src/jobs/jobs.module.js';
import { JobsService as FixedJobsService } from './fixed/src/jobs/jobs.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '34-job-claim-parent-filter';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyJobsModule] }, BuggyPrismaService, prisma);
    return { app, jobs: app.get(BuggyJobsService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedJobsModule] }, FixedPrismaService, prisma);
  return { app, jobs: app.get(FixedJobsService) };
}

async function rows(sql: Sql, queueId: string, jobId: string) {
  const [queue] = await sql<{ status: string }>`SELECT status::text AS status FROM "Queue" WHERE id = ${queueId}`;
  const [job] = await sql<{ status: string }>`SELECT status::text AS status FROM "Job" WHERE id = ${jobId}`;
  return {
    queue,
    job,
    queueHistory: await history(sql, 'Queue', queueId),
    jobHistory: await history(sql, 'Job', jobId),
  };
}

// No race: a job waits in a queue that was paused (the pause read every job
// of the queue and found none running), and a worker tries to claim it.
describe('a worker claims a job of a paused queue', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The claim asks only for a PENDING job: a job runs in a paused queue.
      claim: 'ok',
      queue: { status: 'PAUSED' },
      job: { status: 'RUNNING' },
      queueHistory: ['(new) -> ACTIVE', 'ACTIVE -> PAUSED'],
      jobHistory: ['(new) -> PENDING', 'PENDING -> RUNNING'],
    },
    {
      variant: 'fixed' as const,
      // The claim's `where` asks for an ACTIVE queue and matches nothing.
      claim: 'ConflictException',
      queue: { status: 'PAUSED' },
      job: { status: 'PENDING' },
      queueHistory: ['(new) -> ACTIVE', 'ACTIVE -> PAUSED'],
      jobHistory: ['(new) -> PENDING'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, jobs } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const queue = await traceRun(() => jobs.createQueue('emails'));
      const job = await traceRun(() => jobs.enqueue(queue.id, 'welcome'));
      await traceRun(() => jobs.pause(queue.id));

      const claimed = await outcome(traceRun(() => jobs.claim(queue.id, job.id)));
      expect({
        claim: claimed.ok ? 'ok' : claimed.error,
        ...(await rows(sql, queue.id, job.id)),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Interleaving: a claim has stamped the queue (and holds its row) and is held
// there; a pause runs. Both twins agree: the pause waits for the claim, then
// its read of the queue's jobs, counted in memory, finds one running, and the
// pause rolls back. This is why the claim stamps the queue first.
describe('a pause arrives while a claim is in flight', () => {
  it.each([{ variant: 'buggy' as const }, { variant: 'fixed' as const }])('$variant', async ({ variant }) => {
    const interleaver = new Interleaver();
    const { app, jobs } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const queue = await traceRun(() => jobs.createQueue('emails'));
      const job = await traceRun(() => jobs.enqueue(queue.id, 'welcome'));

      const claimHasStamped = interleaver.pauseAfter(isQuery('Queue', 'update'));
      const claim = outcome(traceRun(() => jobs.claim(queue.id, job.id)));
      await untilHeld(claimHasStamped, claim);

      const pause = outcome(traceRun(() => jobs.pause(queue.id)));
      const pauseWhileClaimHeld = await settledOrBlocked(pause, databaseName(CASE, variant));
      claimHasStamped.release();

      const [claimed, paused] = await Promise.all([claim, pause]);
      expect({
        pauseWhileClaimHeld,
        claim: claimed.ok ? 'ok' : claimed.error,
        pause: paused.ok ? 'ok' : paused.error,
        ...(await rows(sql, queue.id, job.id)),
      }).toEqual({
        pauseWhileClaimHeld: 'blocked',
        claim: 'ok',
        pause: 'ConflictException',
        queue: { status: 'ACTIVE' },
        job: { status: 'RUNNING' },
        queueHistory: ['(new) -> ACTIVE'],
        jobHistory: ['(new) -> PENDING', 'PENDING -> RUNNING'],
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models. The promise reads a
// job and its queue, two rows, which conform does not pair up (it lists the
// promise as not checked); the models it does check, one row each, see the
// buggy run as a run of the fixed twin too.
it('the traces conform to the models', () => expectConformance(CASE, 'conforms'));
