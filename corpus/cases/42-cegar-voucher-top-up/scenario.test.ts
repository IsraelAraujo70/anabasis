import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  Interleaver,
  isQuery,
  outcome,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { VouchersModule as BuggyVouchersModule } from './buggy/src/vouchers/vouchers.module.js';
import { VouchersService as BuggyVouchersService } from './buggy/src/vouchers/vouchers.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { VouchersModule as FixedVouchersModule } from './fixed/src/vouchers/vouchers.module.js';
import { VouchersService as FixedVouchersService } from './fixed/src/vouchers/vouchers.service.js';

const CASE = '42-cegar-voucher-top-up';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyVouchersModule] }, BuggyPrismaService, prisma);
    return { app, vouchers: app.get(BuggyVouchersService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedVouchersModule] }, FixedPrismaService, prisma);
  return { app, vouchers: app.get(FixedVouchersService) };
}

// Interleaving: a top-up that goes over the limit is held right after its
// increment; meanwhile another session reads the voucher; then the top-up
// resumes, finds the excess and gives up.
describe('a top-up over the limit is seen before it is undone', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The increment commits on its own: everyone sees 7, over the limit of
      // 5, until the compensating decrement lands.
      seenWhileHeld: 7,
      topUp: 'BadRequestException',
      balance: 3,
      withinLimit: 'ok',
      after: 5,
    },
    {
      variant: 'fixed' as const,
      // The increment is uncommitted: others still see 3, and the rollback
      // means nobody ever sees 7.
      seenWhileHeld: 3,
      topUp: 'BadRequestException',
      balance: 3,
      withinLimit: 'ok',
      after: 5,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, vouchers } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    const balanceOf = async (id: string) => {
      const [row] = await sql<{ balance: number }>`SELECT balance FROM "Voucher" WHERE id = ${id}`;
      return row.balance;
    };
    try {
      const voucher = await traceRun(() => vouchers.issue('GIFT-1', 3));

      const incremented = interleaver.pauseAfter(isQuery('Voucher', 'update'));
      const topUp = outcome<unknown>(traceRun(() => vouchers.topUp(voucher.id, 4)));
      await untilHeld(incremented, topUp);
      const seenWhileHeld = await balanceOf(voucher.id);
      incremented.release();
      const toppedUp = await topUp;
      const balance = await balanceOf(voucher.id);

      // A top-up that stays within the limit goes through.
      const within = await outcome<unknown>(traceRun(() => vouchers.topUp(voucher.id, 2)));

      expect({
        seenWhileHeld,
        topUp: toppedUp.ok ? 'ok' : toppedUp.error,
        balance,
        withinLimit: within.ok ? 'ok' : within.error,
        after: await balanceOf(voucher.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it at line 27: there the buggy run's
// compensating decrement left 3, where the fixed twin reads the uncommitted 7.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
