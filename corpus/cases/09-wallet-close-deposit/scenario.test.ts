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
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { WalletsModule as BuggyWalletsModule } from './buggy/src/wallets/wallets.module.js';
import { WalletsService as BuggyWalletsService } from './buggy/src/wallets/wallets.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { WalletsModule as FixedWalletsModule } from './fixed/src/wallets/wallets.module.js';
import { WalletsService as FixedWalletsService } from './fixed/src/wallets/wallets.service.js';

const CASE = '09-wallet-close-deposit';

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

// Interleaving: `close` reads an empty wallet and is held right there; a
// deposit runs to the end (it only asks for an ACTIVE wallet, which it still
// is); then `close` resumes.
describe('a deposit lands while an empty wallet is being closed', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // A plain read in a READ COMMITTED transaction takes no lock.
      depositWhileCloseHeld: 'settled',
      close: 'ok',
      deposit: 'ok',
      // The money is in a closed wallet, which nothing can withdraw from.
      wallet: { status: 'CLOSED', balance: 5 },
      history: ['(new) -> ACTIVE', 'ACTIVE -> CLOSED'],
    },
    {
      variant: 'fixed' as const,
      // The close tests the balance again in its write, and refuses.
      depositWhileCloseHeld: 'settled',
      close: 'ConflictException',
      deposit: 'ok',
      wallet: { status: 'ACTIVE', balance: 5 },
      history: ['(new) -> ACTIVE'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, wallets } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const wallet = await traceRun(() => wallets.open('owner-1'));

      const closeHasRead = interleaver.pauseAfter(isQuery('Wallet', 'findUniqueOrThrow'));
      const close = outcome<unknown>(traceRun(() => wallets.close(wallet.id)));
      await untilHeld(closeHasRead, close);

      const deposit = outcome<unknown>(traceRun(() => wallets.deposit(wallet.id, 5)));
      const depositWhileCloseHeld = await settledOrBlocked(deposit, databaseName(CASE, variant));
      closeHasRead.release();

      const [closed, deposited] = await Promise.all([close, deposit]);
      const [row] = await sql<{ status: string; balance: number }>`
        SELECT status::text AS status, balance FROM "Wallet" WHERE id = ${wallet.id}`;
      expect({
        depositWhileCloseHeld,
        close: closed.ok ? 'ok' : closed.error,
        deposit: deposited.ok ? 'ok' : deposited.error,
        wallet: row,
        history: await history(sql, 'Wallet', wallet.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
