import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseName,
  databaseUrl,
  expectConformance,
  history,
  Interleaver,
  isQuery,
  outcome,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { JobsController as BuggyJobs } from './buggy/src/jobs/jobs.controller.js';
import { JobsModule as BuggyJobsModule } from './buggy/src/jobs/jobs.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { JobsController as FixedJobs } from './fixed/src/jobs/jobs.controller.js';
import { JobsModule as FixedJobsModule } from './fixed/src/jobs/jobs.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '45-job-callback';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyJobsModule] }, BuggyPrismaService, prisma);
    return { app, jobs: app.get(BuggyJobs) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedJobsModule] }, FixedPrismaService, prisma);
  return { app, jobs: app.get(FixedJobs) };
}

// Interleaving: completing an export job reads the job inside `runOnRunning`,
// passes the RUNNING check, and is held right there; a concurrent cancel moves
// the job to CANCELLED; completion then resumes and runs the export callback.
describe('a completion callback and a cancel race on a running export job', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelWhileCompleteHeld: 'settled',
      complete: 'ok',
      cancel: 'ok',
      // The cancelled job is marked DONE by the unguarded export callback.
      history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> CANCELLED', 'CANCELLED -> DONE'],
    },
    {
      variant: 'fixed' as const,
      cancelWhileCompleteHeld: 'settled',
      // The export callback guards on RUNNING, finds CANCELLED, matches nothing.
      complete: 'ConflictException',
      cancel: 'ok',
      history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, jobs } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const job = await traceRun(() => jobs.create({ kind: 'EXPORT' }));
      await traceRun(() => jobs.start(job.id));

      const completeHasRead = interleaver.pauseAfter(isQuery('Job', 'findUniqueOrThrow'));
      const completing = outcome(traceRun(() => jobs.complete(job.id, { kind: 'EXPORT' })));
      await untilHeld(completeHasRead, completing);

      const cancelling = outcome(traceRun(() => jobs.cancel(job.id)));
      const cancelWhileCompleteHeld = await settledOrBlocked(cancelling, databaseName(CASE, variant));
      completeHasRead.release();

      const [completed, cancelled] = await Promise.all([completing, cancelling]);
      expect({
        cancelWhileCompleteHeld,
        complete: completed.ok ? 'ok' : completed.error,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Job', job.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run leaves
// the fixed twin's model when it writes CANCELLED -> DONE.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
