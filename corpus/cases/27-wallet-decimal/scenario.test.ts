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
import { WalletsModule as BuggyWalletsModule } from './buggy/src/wallets/wallets.module.js';
import { WalletsService as BuggyWalletsService } from './buggy/src/wallets/wallets.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { WalletsModule as FixedWalletsModule } from './fixed/src/wallets/wallets.module.js';
import { WalletsService as FixedWalletsService } from './fixed/src/wallets/wallets.service.js';

const CASE = '27-wallet-decimal';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyWalletsModule] }, BuggyPrismaService, prisma);
    return { app, wallets: app.get(BuggyWalletsService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedWalletsModule] }, FixedPrismaService, prisma);
  return { app, wallets: app.get(FixedWalletsService) };
}

// Interleaving: one withdrawal of the whole balance reads the wallet and is
// held right there; a second withdrawal of the whole balance runs; then the
// first resumes. Amounts carry cents, so the case exercises the column's
// scale, not just whole numbers.
describe('two withdrawals of the whole balance', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The read is a statement of its own and takes no lock; the debit, in
      // another transaction, does not test the balance again.
      secondWhileFirstHeld: 'settled',
      first: 'ok',
      second: 'ok',
      balance: '-10.5000',
      entries: ['-10.5000', '-10.5000', '10.5000'],
    },
    {
      variant: 'fixed' as const,
      // The first holds the row lock from before its read to its commit: the
      // second waits on `FOR UPDATE`, then reads the emptied balance.
      secondWhileFirstHeld: 'blocked',
      first: 'ok',
      second: 'ConflictException',
      balance: '0.0000',
      entries: ['-10.5000', '10.5000'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, wallets } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const wallet = await traceRun(() => wallets.open('owner-1'));
      await traceRun(() => wallets.deposit(wallet.id, '10.50'));

      const firstHasRead = interleaver.pauseAfter(isQuery('Wallet', 'findUniqueOrThrow'));
      const first = outcome<unknown>(traceRun(() => wallets.withdraw(wallet.id, '10.50')));
      await untilHeld(firstHasRead, first);

      const second = outcome<unknown>(traceRun(() => wallets.withdraw(wallet.id, '10.50')));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasRead.release();

      const [a, b] = await Promise.all([first, second]);
      // `numeric` comes back as text, at the column's scale.
      const [row] = await sql<{ balance: string }>`SELECT balance::text AS balance FROM "Wallet" WHERE id = ${wallet.id}`;
      const entries = await sql<{ amount: string }>`
        SELECT amount::text AS amount FROM "LedgerEntry" WHERE "walletId" = ${wallet.id} ORDER BY amount`;
      expect({
        secondWhileFirstHeld,
        first: a.ok ? 'ok' : a.error,
        second: b.ok ? 'ok' : b.error,
        balance: row?.balance,
        entries: entries.map((e) => e.amount),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has statements the fixed IR files elsewhere
// (the read moved into the transaction, behind the lock).
// TODO(#38, phase B): enable once the extractor reads Decimal fields; until
// then `anabasis.promises.ts` names a field v1 rejects and conform cannot run.
it.skip('the traces conform to the models', () => expectConformance(CASE, 'outside'));
