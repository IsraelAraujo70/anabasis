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
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { TransfersModule as BuggyTransfersModule } from './buggy/src/transfers/transfers.module.js';
import { TransfersService as BuggyTransfersService } from './buggy/src/transfers/transfers.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { TransfersModule as FixedTransfersModule } from './fixed/src/transfers/transfers.module.js';
import { TransfersService as FixedTransfersService } from './fixed/src/transfers/transfers.service.js';

const CASE = '31-transfer-lock-parent';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyTransfersModule] }, BuggyPrismaService, prisma);
    return { app, transfers: app.get(BuggyTransfersService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedTransfersModule] }, FixedPrismaService, prisma);
  return { app, transfers: app.get(FixedTransfersService) };
}

// Interleaving: a payout of 60 out of a transfer of 100 credits itself, sums
// the payouts (its own 60) and is held right there, before it commits;
// another payout of 60 runs; then the first resumes.
describe('two payouts of the same transfer race for what is left', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Nothing in the first payout locks anything the second one needs, and
      // each sums its own payout only: the other's is not committed yet.
      secondWhileFirstHeld: 'settled',
      first: 'ok',
      second: 'ok',
      // 120 paid out of a transfer of 100.
      paidOut: 120,
    },
    {
      variant: 'fixed' as const,
      // The first payout holds the transfer's lock, which the second asks for.
      secondWhileFirstHeld: 'blocked',
      first: 'ok',
      // Once it has the lock, its sum holds the first payout too: 120.
      second: 'ConflictException',
      paidOut: 60,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, transfers } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const transfer = await traceRun(() => transfers.receive(100));

      const firstHasSummed = interleaver.pauseAfter(isQuery('Payout', 'aggregate'));
      const first = outcome(traceRun(() => transfers.payOut(transfer.id, 'recipient-1', 60)));
      await untilHeld(firstHasSummed, first);

      const second = outcome(traceRun(() => transfers.payOut(transfer.id, 'recipient-2', 60)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasSummed.release();

      const [firstDone, secondDone] = await Promise.all([first, second]);
      const [{ paidOut }] = await sql<{ paidOut: number }>`
        SELECT coalesce(sum(amount), 0)::int AS "paidOut" FROM "Payout" WHERE "transferId" = ${transfer.id}`;
      expect({
        secondWhileFirstHeld,
        first: firstDone.ok ? 'ok' : firstDone.error,
        second: secondDone.ok ? 'ok' : secondDone.error,
        paidOut,
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models. The project's only
// promise is over related rows, which conform lists as not checked (it
// follows each row), and no entity has a status: no model reads the traces,
// so the buggy run also conforms to the fixed twin.
it('the traces conform to the models', () => expectConformance(CASE, 'conforms'));
