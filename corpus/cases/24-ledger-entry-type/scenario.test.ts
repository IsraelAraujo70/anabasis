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
import { LedgerController as BuggyLedger } from './buggy/src/ledger/ledger.controller.js';
import { LedgerModule as BuggyLedgerModule } from './buggy/src/ledger/ledger.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { LedgerController as FixedLedger } from './fixed/src/ledger/ledger.controller.js';
import { LedgerModule as FixedLedgerModule } from './fixed/src/ledger/ledger.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '24-ledger-entry-type';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyLedgerModule] }, BuggyPrismaService, prisma);
    return { app, ledger: app.get(BuggyLedger) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedLedgerModule] }, FixedPrismaService, prisma);
  return { app, ledger: app.get(FixedLedger) };
}

// Interleaving: the settlement worker books the fee of a debit, times out
// and calls again. The first call reads the debit and is held right there;
// the retry runs to the end; then the first call resumes.
describe('the fee of one debit is booked by a call and its retry at once', () => {
  it.each([
    {
      variant: 'buggy' as const,
      retryWhileFirstHeld: 'settled',
      first: { booked: true },
      retry: { booked: true },
      // Charged twice.
      debit: { type: 'DEBIT', feesBooked: 2 },
      lines: ['DEBIT -4200', 'FEE -35', 'FEE -35'],
    },
    {
      variant: 'fixed' as const,
      retryWhileFirstHeld: 'settled',
      // The compare-and-set asks for no fee booked yet, and misses.
      first: { booked: false },
      retry: { booked: true },
      debit: { type: 'DEBIT', feesBooked: 1 },
      lines: ['DEBIT -4200', 'FEE -35'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, ledger } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const debit = await traceRun(() => ledger.debit('account-1', { amountCents: 4200 }));

      const firstHasRead = interleaver.pauseAfter(isQuery('LedgerEntry', 'findUniqueOrThrow'));
      const first = outcome(traceRun(() => ledger.bookFee(debit.id)));
      await untilHeld(firstHasRead, first);

      const retry = outcome(traceRun(() => ledger.bookFee(debit.id)));
      const retryWhileFirstHeld = await settledOrBlocked(retry, databaseName(CASE, variant));
      firstHasRead.release();

      const [firstDone, retryDone] = await Promise.all([first, retry]);
      if (!firstDone.ok || !retryDone.ok) throw new Error(JSON.stringify({ firstDone, retryDone }));
      const [row] = await sql<{ type: string; feesBooked: number }>`
        SELECT type::text AS type, "feesBooked" FROM "LedgerEntry" WHERE id = ${debit.id}`;
      const lines = await sql<{ line: string }>`
        SELECT type::text || ' ' || "amountCents" AS line FROM "LedgerEntry"
        WHERE "accountId" = 'account-1' ORDER BY "createdAt", type`;
      expect({
        retryWhileFirstHeld,
        first: firstDone.value,
        retry: retryDone.value,
        debit: row,
        lines: lines.map((l) => l.line),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it where the retry books a second
// fee (feesBooked 2), which the fix's compare-and-set cannot.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
