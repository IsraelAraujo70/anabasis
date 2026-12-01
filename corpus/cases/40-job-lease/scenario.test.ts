import { PrismaPg } from '@prisma/adapter-pg';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  Interleaver,
  isQuery,
  outcome,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { JobRunner as BuggyJobRunner } from './buggy/src/jobs/job-runner.js';
import { JobsModule as BuggyJobsModule } from './buggy/src/jobs/jobs.module.js';
import { JobsService as BuggyJobsService } from './buggy/src/jobs/jobs.service.js';
import { JobsWorker as BuggyJobsWorker } from './buggy/src/jobs/jobs.worker.js';
import { LEASE_MS } from './buggy/src/jobs/lease.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { JobRunner as FixedJobRunner } from './fixed/src/jobs/job-runner.js';
import { JobsModule as FixedJobsModule } from './fixed/src/jobs/jobs.module.js';
import { JobsService as FixedJobsService } from './fixed/src/jobs/jobs.service.js';
import { JobsWorker as FixedJobsWorker } from './fixed/src/jobs/jobs.worker.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '40-job-lease';
const T0 = new Date('2026-01-05T09:00:00.000Z');

/** The work outside the database: each run says which call it was, so the stored result names the worker that wrote it. */
function countingRunner() {
  let calls = 0;
  return { run: async () => `run ${++calls}` };
}

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyJobsModule] }, BuggyPrismaService, prisma, [
      [BuggyJobRunner, countingRunner()],
    ]);
    return { app, jobs: app.get(BuggyJobsService), worker: app.get(BuggyJobsWorker) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedJobsModule] }, FixedPrismaService, prisma, [
    [FixedJobRunner, countingRunner()],
  ]);
  return { app, jobs: app.get(FixedJobsService), worker: app.get(FixedJobsWorker) };
}

/** The clock the code reads (`new Date()`, `Date.now()`), moved by hand; timers stay real, so the database driver works. */
beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(T0);
});
afterEach(() => {
  vi.useRealTimers();
});

function after(ms: number): Date {
  return new Date(T0.getTime() + ms);
}

interface Row {
  status: string;
  leaseToken: number;
  result: string | null;
}

async function run(
  variant: 'buggy' | 'fixed',
  script: (ctx: {
    worker: { onReady(message: { jobId: string; attempt: number }): Promise<void> };
    interleaver: Interleaver;
    jobId: string;
  }) => Promise<Record<string, string>>,
) {
  const interleaver = new Interleaver();
  const { app, jobs, worker } = await boot(variant, interleaver);
  const sql = await connectSql(CASE, variant);
  try {
    const job = await traceRun(() => jobs.enqueue('nightly-report'));
    const outcomes = await script({ worker, interleaver, jobId: job.id });
    const [row] = await sql<Row>`
      SELECT status::text AS status, "leaseToken", result FROM "Job" WHERE id = ${job.id}`;
    return { ...outcomes, job: row, history: await history(sql, 'Job', job.id) };
  } finally {
    await sql.end();
    await app.close();
  }
}

const said = (o: { ok: true } | { ok: false; error: string }) => (o.ok ? 'ok' : o.error);

// Interleaving: worker A (delivery 1) takes the job and is held while it
// runs it; the broker redelivers the job (delivery 2) one second later, well
// inside A's lease; then A resumes and finishes.
describe('a job is redelivered while its lease still runs', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // B takes the job over from a worker that is still running it, and
      // finishes first (the result is B's run); A's finish then finds no
      // RUNNING job.
      redelivery: 'ok',
      first: 'PrismaClientKnownRequestError',
      job: { status: 'DONE', leaseToken: 2, result: 'run 1' },
    },
    {
      variant: 'fixed' as const,
      // B sees the lease still running and leaves the job to A.
      redelivery: 'ConflictException',
      first: 'ok',
      job: { status: 'DONE', leaseToken: 1, result: 'run 1' },
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const got = await run(variant, async ({ worker, interleaver, jobId }) => {
      const firstTook = interleaver.pauseAfter(isQuery('Job', 'update'));
      const first = outcome(traceRun(() => worker.onReady({ jobId, attempt: 1 })));
      await untilHeld(firstTook, first);

      vi.setSystemTime(after(1_000));
      const redelivery = await outcome(traceRun(() => worker.onReady({ jobId, attempt: 2 })));
      firstTook.release();
      return { redelivery: said(redelivery), first: said(await first) };
    });
    expect(got).toEqual({ ...expected, history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> DONE'] });
  });
});

// Interleaving: worker A takes the job and is held past the end of its lease;
// a redelivery takes the job over and is held while it runs it; then A comes
// back and finishes, and then B does.
describe('a worker comes back after its lease was taken over', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // A's finish asks only for a RUNNING job: the worker that lost the job
      // writes its result over B's run, and B's finish finds no RUNNING job.
      first: 'ok',
      redelivery: 'PrismaClientKnownRequestError',
      job: { status: 'DONE', leaseToken: 2, result: 'run 1' },
    },
    {
      variant: 'fixed' as const,
      // A's finish carries token 1; the job is on token 2, so A refuses and B
      // records its own result.
      first: 'ConflictException',
      redelivery: 'ok',
      job: { status: 'DONE', leaseToken: 2, result: 'run 2' },
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const got = await run(variant, async ({ worker, interleaver, jobId }) => {
      const firstTook = interleaver.pauseAfter(isQuery('Job', 'update'));
      const first = outcome(traceRun(() => worker.onReady({ jobId, attempt: 1 })));
      await untilHeld(firstTook, first);

      vi.setSystemTime(after(LEASE_MS + 1_000));
      const redeliveryTook = interleaver.pauseAfter(isQuery('Job', 'update'));
      const redelivery = outcome(traceRun(() => worker.onReady({ jobId, attempt: 2 })));
      await untilHeld(redeliveryTook, redelivery);

      firstTook.release();
      const firstDone = await first;
      redeliveryTook.release();
      return { first: said(firstDone), redelivery: said(await redelivery) };
    });
    expect(got).toEqual({ ...expected, history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> DONE'] });
  });
});

// Both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement
// for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
