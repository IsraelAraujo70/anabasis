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
import { PaymentsController as BuggyPayments } from './buggy/src/payments/payments.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { WebhooksController as BuggyWebhooks } from './buggy/src/webhooks/webhooks.controller.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentsController as FixedPayments } from './fixed/src/payments/payments.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { WebhooksController as FixedWebhooks } from './fixed/src/webhooks/webhooks.controller.js';

const CASE = '124-payment-logged-cas';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma);
    return { app, payments: app.get(BuggyPayments), webhooks: app.get(BuggyWebhooks) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma);
  return { app, payments: app.get(FixedPayments), webhooks: app.get(FixedWebhooks) };
}

// Interleaving: the provider's `payment.captured` logs the event, reads an
// AUTHORIZED payment, passes the table check and is held right there; the
// customer voids it; then the webhook resumes and writes.
describe('a capture webhook and a void race on an authorized payment', () => {
  it.each([
    {
      variant: 'buggy' as const,
      voidWhileWebhookHeld: 'settled',
      webhook: 'ok',
      void: 'ok',
      // The voided payment is captured anyway.
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED', 'VOIDED -> CAPTURED'],
    },
    {
      variant: 'fixed' as const,
      voidWhileWebhookHeld: 'settled',
      // The compare-and-set asks for AUTHORIZED, finds VOIDED, matches nothing.
      webhook: 'ConflictException',
      void: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments, webhooks } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.create({ orderRef: 'order-1', amountCents: 4200 }));
      await traceRun(() => webhooks.handle({ type: 'payment.authorized', paymentId: payment.id }));

      const webhookHasRead = interleaver.pauseAfter(isQuery('Payment', 'findUniqueOrThrow'));
      const webhook = outcome(traceRun(() => webhooks.handle({ type: 'payment.captured', paymentId: payment.id })));
      await untilHeld(webhookHasRead, webhook);

      const voiding = outcome(traceRun(() => payments.void(payment.id)));
      const voidWhileWebhookHeld = await settledOrBlocked(voiding, databaseName(CASE, variant));
      webhookHasRead.release();

      const [captured, voided] = await Promise.all([webhook, voiding]);
      expect({
        voidWhileWebhookHeld,
        webhook: captured.ok ? 'ok' : captured.error,
        void: voided.ok ? 'ok' : voided.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it at the write the fix guards.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
