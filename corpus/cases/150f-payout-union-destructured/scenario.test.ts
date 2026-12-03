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
import * as buggyPayouts from './buggy/src/payouts.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import * as fixedPayouts from './fixed/src/payouts.js';

const CASE = '150f-payout-union-destructured';

function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as BuggyClient;
    const repos = buggyPayouts.buildRepos(db);
    return {
      prisma,
      create: (accountId: string) => buggyPayouts.createPayout({ repo: repos.instant, accountId }),
      dispatch: (id: string) => buggyPayouts.dispatchPayout({ repo: repos.instant, id }),
      settleBatch: (id: string) => buggyPayouts.settlePayout(repos.batch, id),
      markReturned: (id: string) => buggyPayouts.returnPayout({ repo: repos.instant, id }),
    };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as FixedClient;
  const repos = fixedPayouts.buildRepos(db);
  return {
    prisma,
    create: (accountId: string) => fixedPayouts.createPayout({ repo: repos.instant, accountId }),
    dispatch: (id: string) => fixedPayouts.dispatchPayout({ repo: repos.instant, id }),
    settleBatch: (id: string) => fixedPayouts.settlePayout(repos.batch, id),
    markReturned: (id: string) => fixedPayouts.returnPayout({ repo: repos.instant, id }),
  };
}

describe('batch settle races return on a sent payout', () => {
  it.each([
    {
      variant: 'buggy' as const,
      settled: 1,
      history: ['(new) -> PENDING', 'PENDING -> SENT', 'SENT -> RETURNED', 'RETURNED -> SETTLED'],
    },
    {
      variant: 'fixed' as const,
      settled: 0,
      history: ['(new) -> PENDING', 'PENDING -> SENT', 'SENT -> RETURNED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { prisma, create, dispatch, settleBatch, markReturned } = boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payout = await traceRun(() => create('acct-1'));
      await traceRun(() => dispatch(payout.id));

      const read = interleaver.pauseAfter(isQuery('Payout', 'findUnique'));
      const settling = outcome(traceRun(() => settleBatch(payout.id)));
      await untilHeld(read, settling);

      await traceRun(() => markReturned(payout.id));
      read.release();

      const res = await settling;
      expect({
        settled: res.ok ? res.value : res.error,
        history: await history(sql, 'Payout', payout.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
