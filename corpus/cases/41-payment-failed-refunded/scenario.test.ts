import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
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
import { ProviderWebhookController as BuggyWebhook } from './buggy/src/payments/provider-webhook.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PaymentsService as BuggyPaymentsService } from './buggy/src/payments/payments.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { ProviderWebhookController as FixedWebhook } from './fixed/src/payments/provider-webhook.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PaymentsService as FixedPaymentsService } from './fixed/src/payments/payments.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '41-payment-failed-refunded';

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

// The run that handles `payment.declined` dies right after its FAILED write
// returns, before it creates the refund. Then nothing is running: that is the
// state a `quiescent` promise speaks of. The provider then delivers the same
// event again, as it does until it gets a 2xx.
describe('the run that declines a payment dies between its two writes', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The FAILED write committed on its own; the refund never ran.
      afterCrash: { status: 'FAILED', refunds: 0 },
      redelivery: 'ok',
      // The redelivered event finds no PENDING payment and does nothing: the
      // held credit never goes back.
      afterRedelivery: { status: 'FAILED', refunds: 0 },
      history: ['(new) -> PENDING', 'PENDING -> FAILED'],
    },
    {
      variant: 'fixed' as const,
      // The crash rolled the transaction back: the payment is still PENDING.
      afterCrash: { status: 'PENDING', refunds: 0 },
      redelivery: 'ok',
      afterRedelivery: { status: 'FAILED', refunds: 1 },
      history: ['(new) -> PENDING', 'PENDING -> FAILED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments, webhook } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    const row = async (id: string) => {
      const [payment] = await sql<{ status: string; refunds: number }>`
        SELECT p.status::text AS status, count(r.id)::int AS refunds
        FROM "Payment" p LEFT JOIN "Refund" r ON r."paymentId" = p.id
        WHERE p.id = ${id} GROUP BY p.id`;
      return payment;
    };
    try {
      const payment = await traceRun(() => payments.start('order-1', 1500));

      const failedWritten = interleaver.pauseAfter(isQuery('Payment', 'updateMany'));
      const declined = outcome<unknown>(
        traceRun(() => webhook.handle({ type: 'payment.declined', paymentId: payment.id })),
      );
      await untilHeld(failedWritten, declined);
      failedWritten.crash();
      const died = await declined;
      const afterCrash = await row(payment.id);

      const redelivered = await outcome<unknown>(
        traceRun(() => webhook.handle({ type: 'payment.declined', paymentId: payment.id })),
      );
      expect({
        died: died.ok ? 'ok' : died.error,
        afterCrash,
        redelivery: redelivered.ok ? 'ok' : redelivered.error,
        afterRedelivery: await row(payment.id),
        history: await history(sql, 'Payment', payment.id),
      }).toEqual({ died: 'Crash', ...expected });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models (the promise counts
// related rows, which conform does not check yet); the buggy run, read
// against the fixed twin's model, has writes the fixed IR files elsewhere
// (inside the transaction).
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
