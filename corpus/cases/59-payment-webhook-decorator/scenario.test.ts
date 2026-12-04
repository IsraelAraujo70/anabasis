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
import { PaymentWebhookHandler as BuggyWebhook } from './buggy/src/payments/payment-webhook.handler.js';
import { PaymentsController as BuggyPayments } from './buggy/src/payments/payments.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentWebhookHandler as FixedWebhook } from './fixed/src/payments/payment-webhook.handler.js';
import { PaymentsController as FixedPayments } from './fixed/src/payments/payments.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '59-payment-webhook-decorator';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma);
    return { app, payments: app.get(BuggyPayments), webhook: app.get(BuggyWebhook) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma);
  return { app, payments: app.get(FixedPayments), webhook: app.get(FixedWebhook) };
}

// Interleaving: the `@WebhookHandler('payment.settled')` handler reads an
// AUTHORIZED payment and is held right after its read; an HTTP refund commits
// AUTHORIZED -> REFUNDED; then the webhook resumes and writes SETTLED.
describe('a custom-decorator settlement webhook and a refund route race on an authorized payment', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // No lock: refund completes while the webhook is held.
      refundWhileWebhookHeld: 'settled',
      webhook: 'ok',
      refund: 'ok',
      // The terminal REFUNDED payment is overwritten back to SETTLED.
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> REFUNDED', 'REFUNDED -> SETTLED'],
    },
    {
      variant: 'fixed' as const,
      refundWhileWebhookHeld: 'settled',
      // Compare-and-set requires AUTHORIZED, finds REFUNDED, matches 0 rows.
      webhook: 'ConflictException',
      refund: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> REFUNDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments, webhook } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.create({ orderId: 'order-1', amountCents: 4200 }));
      await traceRun(() => payments.authorize(payment.id));

      const webhookHasRead = interleaver.pauseAfter(isQuery('Payment', 'findUniqueOrThrow'));
      const settled = outcome(traceRun(() => webhook.onSettled({ paymentId: payment.id })));
      await untilHeld(webhookHasRead, settled);

      const refunded = outcome(traceRun(() => payments.refund(payment.id)));
      const refundWhileWebhookHeld = await settledOrBlocked(refunded, databaseName(CASE, variant));
      webhookHasRead.release();

      const [settledResult, refundedResult] = await Promise.all([settled, refunded]);
      expect({
        refundWhileWebhookHeld,
        webhook: settledResult.ok ? 'ok' : settledResult.error,
        refund: refundedResult.ok ? 'ok' : refundedResult.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it at the unguarded settlement write.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
