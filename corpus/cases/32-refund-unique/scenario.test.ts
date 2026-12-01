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
import { RefundsModule as BuggyRefundsModule } from './buggy/src/refunds/refunds.module.js';
import { RefundsService as BuggyRefundsService } from './buggy/src/refunds/refunds.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { RefundsModule as FixedRefundsModule } from './fixed/src/refunds/refunds.module.js';
import { RefundsService as FixedRefundsService } from './fixed/src/refunds/refunds.service.js';

const CASE = '32-refund-unique';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyRefundsModule] }, BuggyPrismaService, prisma);
    return { app, refunds: app.get(BuggyRefundsService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedRefundsModule] }, FixedPrismaService, prisma);
  return { app, refunds: app.get(FixedRefundsService) };
}

// Interleaving: the provider delivers `refund.succeeded` twice at once. The
// first delivery checks for a credit, finds none and is held right there; the
// second runs to the end; then the first resumes and inserts.
describe('two deliveries of one refund.succeeded at once', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Nothing in the database stops a second credit of the same refund.
      secondWhileFirstHeld: 'settled',
      first: { credited: 1 },
      second: { credited: 1 },
      credits: 2,
      credited: 4,
    },
    {
      variant: 'fixed' as const,
      // The second inserts the credit; the first's insert meets the unique
      // key and skips the row.
      secondWhileFirstHeld: 'settled',
      first: { credited: 0 },
      second: { credited: 1 },
      credits: 1,
      credited: 2,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, refunds } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const providerRefundId = `re_${crypto.randomUUID()}`;
      const refund = await traceRun(() => refunds.created(providerRefundId, `pay_${crypto.randomUUID()}`, 2));

      const firstHasChecked = interleaver.pauseAfter(isQuery('Credit', 'findFirst'));
      const first = outcome(traceRun(() => refunds.succeeded(providerRefundId)));
      await untilHeld(firstHasChecked, first);

      const second = outcome(traceRun(() => refunds.succeeded(providerRefundId)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasChecked.release();

      const [a, b] = await Promise.all([first, second]);
      const [row] = await sql<{ credits: number; credited: number }>`
        SELECT count(*)::int AS credits, coalesce(sum(amount), 0)::int AS credited
        FROM "Credit" WHERE "refundId" = ${refund.id}`;
      expect({
        secondWhileFirstHeld,
        first: a.ok ? a.value : a.error,
        second: b.ok ? b.value : b.error,
        credits: row?.credits,
        credited: row?.credited,
      }).toEqual(expected);
      // The promise `credits-within-refund`: what was credited stays within
      // the refund's amount.
      expect((row?.credited ?? 0) <= refund.amount).toBe(variant === 'fixed');
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// A create that meets a unique key fails, and the run stops there: both
// twins keep one refund row per provider refund.
describe('a refund.created delivered twice', () => {
  it.each(['buggy' as const, 'fixed' as const])('%s', async (variant) => {
    const { app, refunds } = await boot(variant, new Interleaver());
    const sql = await connectSql(CASE, variant);
    try {
      const providerRefundId = `re_${crypto.randomUUID()}`;
      const paymentId = `pay_${crypto.randomUUID()}`;
      const first = await outcome(traceRun(() => refunds.created(providerRefundId, paymentId, 2)));
      const replay = await outcome(traceRun(() => refunds.created(providerRefundId, paymentId, 2)));
      const [row] = await sql<{ refunds: number }>`
        SELECT count(*)::int AS refunds FROM "Refund" WHERE "providerRefundId" = ${providerRefundId}`;
      expect({
        first: first.ok,
        replay: replay.ok ? 'ok' : replay.error,
        unique: !replay.ok && replay.message.includes('Unique constraint'),
        refunds: row?.refunds,
      }).toEqual({ first: true, replay: 'PrismaClientKnownRequestError', unique: true, refunds: 1 });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has a credit insert the fixed IR has no
// statement for: the fix moved it.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
