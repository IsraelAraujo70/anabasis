import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  Interleaver,
  outcome,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { JobsModule as BuggyJobsModule } from './buggy/src/jobs/jobs.module.js';
import { JobsService as BuggyJobsService } from './buggy/src/jobs/jobs.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { JobsModule as FixedJobsModule } from './fixed/src/jobs/jobs.module.js';
import { JobsService as FixedJobsService } from './fixed/src/jobs/jobs.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '35-job-step-history';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  // No race here: the interleaver only gives the client the same shape as
  // every other case's.
  const interleaver = new Interleaver();
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyJobsModule] }, BuggyPrismaService, prisma);
    return { app, jobs: app.get(BuggyJobsService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedJobsModule] }, FixedPrismaService, prisma);
  return { app, jobs: app.get(FixedJobsService) };
}

// No interleaving needed: one call after another. A running job is
// cancelled, its worker reports the stopped attempt (CANCELLED -> FAILED, the
// status forgets the cancel), an operator retries it, and a worker claims it
// and finishes it. Each step on its own looks at the status it starts from;
// only the history says the job was cancelled.
describe('a cancelled job is retried after its worker reports the stopped attempt', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // `retry` asks only for FAILED.
      retry: 'ok',
      start: 'ok',
      finish: 'ok',
      job: { status: 'DONE', attempts: 1, cancellations: 1 },
      history: [
        '(new) -> QUEUED',
        'QUEUED -> RUNNING',
        'RUNNING -> CANCELLED',
        'CANCELLED -> FAILED',
        'FAILED -> RETRY',
        'RETRY -> RUNNING',
        'RUNNING -> DONE',
      ],
    },
    {
      variant: 'fixed' as const,
      // `retry` also asks for no cancel; the job stays stopped.
      retry: 'ConflictException',
      start: 'ConflictException',
      finish: 'ConflictException',
      job: { status: 'FAILED', attempts: 1, cancellations: 1 },
      history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> CANCELLED', 'CANCELLED -> FAILED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, jobs } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const job = await traceRun(() => jobs.enqueue('report'));
      await traceRun(() => jobs.start(job.id));
      await traceRun(() => jobs.cancel(job.id));
      await traceRun(() => jobs.fail(job.id));

      const retried = await outcome<unknown>(traceRun(() => jobs.retry(job.id)));
      const started = await outcome<unknown>(traceRun(() => jobs.start(job.id)));
      const finished = await outcome<unknown>(traceRun(() => jobs.finish(job.id)));

      const [row] = await sql<{ status: string; attempts: number; cancellations: number }>`
        SELECT status::text AS status, attempts, cancellations FROM "Job" WHERE id = ${job.id}`;
      expect({
        retry: retried.ok ? 'ok' : retried.error,
        start: started.ok ? 'ok' : started.error,
        finish: finished.ok ? 'ok' : finished.error,
        job: row,
        history: await history(sql, 'Job', job.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models. The buggy run, read
// against the fixed twin's model, leaves it: its retry write is not in the
// fixed IR (the fix moved it), and the fixed model cannot then start the job,
// which is still FAILED there, with one cancel counted.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
