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
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PaymentsService as BuggyPaymentsService } from './buggy/src/payments/payments.service.js';
import { ProviderWebhookController as BuggyWebhook } from './buggy/src/payments/provider-webhook.controller.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PaymentsService as FixedPaymentsService } from './fixed/src/payments/payments.service.js';
import { ProviderWebhookController as FixedWebhook } from './fixed/src/payments/provider-webhook.controller.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '29-ledger-double-post';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma);
    return { app, payments: app.get(BuggyPaymentsService), webhook: app.get(BuggyWebhook) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma);
  return { app, payments: app.get(FixedPaymentsService), webhook: app.get(FixedWebhook) };
}

// Interleaving: the provider delivers `payment.failed` twice. The first
// delivery reads the payment and is held right there; the second one runs to
// the end (the payment is PENDING, it marks it FAILED and gives the money
// back); then the first resumes and writes.
describe('a failure event delivered twice gives the money back twice', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Only a read is held: nothing to wait for.
      secondWhileFirstHeld: 'settled',
      first: { ok: true, value: { received: true } },
      second: { ok: true, value: { received: true } },
      // The first delivery's write matched FAILED too, and wrote another
      // reversal: the payer gets the amount back twice.
      entries: [
        { kind: 'DEBIT', amount: 30 },
        { kind: 'REVERSAL', amount: 30 },
        { kind: 'REVERSAL', amount: 30 },
      ],
      reversed: 60,
      history: ['(new) -> PENDING', 'PENDING -> FAILED'],
    },
    {
      variant: 'fixed' as const,
      secondWhileFirstHeld: 'settled',
      // Acknowledged, and nothing written: the payment had left PENDING.
      first: { ok: true, value: { received: true } },
      second: { ok: true, value: { received: true } },
      entries: [
        { kind: 'DEBIT', amount: 30 },
        { kind: 'REVERSAL', amount: 30 },
      ],
      reversed: 30,
      history: ['(new) -> PENDING', 'PENDING -> FAILED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments, webhook } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.pay('payer-1', 30));
      const event = { type: 'payment.failed' as const, paymentId: payment.id };

      const firstHasRead = interleaver.pauseAfter(isQuery('Payment', 'findUniqueOrThrow'));
      const first = outcome(traceRun(() => webhook.handle(event)));
      await untilHeld(firstHasRead, first);

      const second = outcome(traceRun(() => webhook.handle(event)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasRead.release();

      const [firstDone, secondDone] = await Promise.all([first, second]);
      const entries = await sql<{ kind: string; amount: number }>`
        SELECT kind::text AS kind, amount FROM "LedgerEntry"
        WHERE "paymentId" = ${payment.id} ORDER BY kind, "createdAt"`;
      const [{ reversed }] = await sql<{ reversed: number }>`
        SELECT coalesce(sum(amount), 0)::int AS reversed FROM "LedgerEntry"
        WHERE "paymentId" = ${payment.id} AND kind = 'REVERSAL'`;
      expect({
        secondWhileFirstHeld,
        first: firstDone,
        second: secondDone,
        entries,
        reversed,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models (the promises over
// related rows are listed as not checked: conform follows each row); the
// buggy run, read against the fixed twin's model, leaves it: the held
// delivery's write matches a payment already FAILED, which the fixed write
// cannot.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
