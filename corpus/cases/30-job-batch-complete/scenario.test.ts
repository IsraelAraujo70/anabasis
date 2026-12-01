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
  outcome,
  type QueryEvent,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { BatchesModule as BuggyBatchesModule } from './buggy/src/batches/batches.module.js';
import { BatchesService as BuggyBatchesService } from './buggy/src/batches/batches.service.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { BatchesModule as FixedBatchesModule } from './fixed/src/batches/batches.module.js';
import { BatchesService as FixedBatchesService } from './fixed/src/batches/batches.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '30-job-batch-complete';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyBatchesModule] }, BuggyPrismaService, prisma);
    return { app, batches: app.get(BuggyBatchesService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedBatchesModule] }, FixedPrismaService, prisma);
  return { app, batches: app.get(FixedBatchesService) };
}

/** The settle's count of jobs that are not DONE (the one after the count of FAILED jobs). */
function isNotDoneCount(event: QueryEvent): boolean {
  if (event.model !== 'Job' || event.operation !== 'count') return false;
  const where = (event.args as { where?: { status?: unknown } }).where;
  return typeof where?.status === 'object' && where.status !== null;
}

// Interleaving: the batch's only job finishes, and the settle that follows
// counts no job left to do and is held right there; a job is added to the
// batch, which still reads OPEN; then the settle resumes and writes COMPLETED.
describe('a job joins a batch while the batch is being completed', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Adding a job reads the batch with a plain read: nothing to wait for.
      addWhileSettleHeld: 'settled',
      finish: 'ok',
      add: 'ok',
      // A COMPLETED batch with a job nobody will run.
      jobs: ['DONE', 'PENDING'],
      history: ['(new) -> OPEN', 'OPEN -> COMPLETED'],
    },
    {
      variant: 'fixed' as const,
      // The settle holds the batch's lock, which adding a job asks for.
      addWhileSettleHeld: 'blocked',
      finish: 'ok',
      // Once it has the lock, the batch is COMPLETED: the job is refused.
      add: 'ConflictException',
      jobs: ['DONE'],
      history: ['(new) -> OPEN', 'OPEN -> COMPLETED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, batches } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const batch = await traceRun(() => batches.open());
      const job = await traceRun(() => batches.addJob(batch.id));

      const settleHasCounted = interleaver.pauseAfter(isNotDoneCount);
      const finish = outcome(traceRun(() => batches.complete(job.id)));
      await untilHeld(settleHasCounted, finish);

      const add = outcome(traceRun(() => batches.addJob(batch.id)));
      const addWhileSettleHeld = await settledOrBlocked(add, databaseName(CASE, variant));
      settleHasCounted.release();

      const [finished, added] = await Promise.all([finish, add]);
      const jobs = await sql<{ status: string }>`
        SELECT status::text AS status FROM "Job" WHERE "batchId" = ${batch.id} ORDER BY "createdAt"`;
      expect({
        addWhileSettleHeld,
        finish: finished.ok ? 'ok' : finished.error,
        add: added.ok ? 'ok' : added.error,
        jobs: jobs.map((j) => j.status),
        history: await history(sql, 'Batch', batch.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// A failed job fails its batch, in both twins: the promise about FAILED
// batches holds, and this run gives conform a FAILED batch to read.
describe('a failed job fails its batch', () => {
  it.each(['buggy' as const, 'fixed' as const])('%s', async (variant) => {
    const interleaver = new Interleaver();
    const { app, batches } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const batch = await traceRun(() => batches.open());
      const first = await traceRun(() => batches.addJob(batch.id));
      const second = await traceRun(() => batches.addJob(batch.id));
      await traceRun(() => batches.fail(first.id));
      const late = await outcome(traceRun(() => batches.complete(second.id)));
      expect({
        late: late.ok ? 'ok' : late.error,
        history: await history(sql, 'Batch', batch.id),
      }).toEqual({ late: 'ok', history: ['(new) -> OPEN', 'OPEN -> FAILED'] });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models (the promises over
// related rows are listed as not checked: conform follows each row); the
// buggy run, read against the fixed twin's model, leaves it: it reads the
// batch without the lock the fixed model takes first.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
