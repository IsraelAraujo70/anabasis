import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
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
import { claim as buggyClaim, JobRunner as BuggyRunner } from './buggy/src/jobs.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { claim as fixedClaim, JobRunner as FixedRunner } from './fixed/src/jobs.js';

const CASE = '150e-job-overload-field-alias';

function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as BuggyClient;
    const runner = new BuggyRunner();
    return {
      prisma,
      enqueue: (name: string) => runner.enqueue(db, name),
      claim: (id: string, worker: string) => buggyClaim(db, id, worker),
      finish: (id: string) => runner.finish(db, id),
      cancel: (id: string) => runner.cancel(db, id),
    };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as FixedClient;
  const runner = new FixedRunner();
  return {
    prisma,
    enqueue: (name: string) => runner.enqueue(db, name),
    claim: (id: string, worker: string) => fixedClaim(db, id, worker),
    finish: (id: string) => runner.finish(db, id),
    cancel: (id: string) => runner.cancel(db, id),
  };
}

describe('JobRunner.cancel races finish on a running job', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelled: 1,
      history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> DONE', 'DONE -> CANCELLED'],
    },
    {
      variant: 'fixed' as const,
      cancelled: 0,
      history: ['(new) -> QUEUED', 'QUEUED -> RUNNING', 'RUNNING -> DONE'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { prisma, enqueue, claim, finish, cancel } = boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const job = await traceRun(() => enqueue('send-receipt'));
      await traceRun(() => claim(job.id, 'worker-1'));

      const read = interleaver.pauseAfter(isQuery('Job', 'findUnique'));
      const cancelling = outcome(traceRun(() => cancel(job.id)));
      await untilHeld(read, cancelling);

      await traceRun(() => finish(job.id));
      read.release();

      const res = await cancelling;
      expect({
        cancelled: res.ok ? res.value : res.error,
        history: await history(sql, 'Job', job.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
