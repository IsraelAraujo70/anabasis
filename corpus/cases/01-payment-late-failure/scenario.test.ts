import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  traced,
  traceRun,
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

const CASE = '01-payment-late-failure';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, traced(CASE, variant, new BuggyClient({ adapter })));
    return { app, payments: app.get(BuggyPaymentsService), webhook: app.get(BuggyWebhook) };
  }
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, traced(CASE, variant, new FixedClient({ adapter })));
  return { app, payments: app.get(FixedPaymentsService), webhook: app.get(FixedWebhook) };
}

// No race needed: the provider retries a `payment.failed` from an earlier
// attempt, and the retry lands after the payment was captured and refunded.
describe('a late payment.failed arrives after the refund', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The terminal REFUNDED is overwritten: the books now say the payment
      // failed, while the customer was in fact charged and refunded.
      history: [
        '(new) -> PENDING',
        'PENDING -> AUTHORIZED',
        'AUTHORIZED -> CAPTURED',
        'CAPTURED -> REFUNDED',
        'REFUNDED -> FAILED',
      ],
    },
    {
      variant: 'fixed' as const,
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> CAPTURED', 'CAPTURED -> REFUNDED'],
    },
  ])('$variant', async ({ variant, history: expected }) => {
    const { app, payments, webhook } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const providerRef = `pi_${crypto.randomUUID()}`;
      const payment = await traceRun(() => payments.create('order-1', 4200, providerRef));
      await traceRun(() => webhook.handle({ type: 'payment.authorized', providerRef }));
      await traceRun(() => webhook.handle({ type: 'payment.captured', providerRef }));
      await traceRun(() => payments.refund(payment.id));
      await traceRun(() => webhook.handle({ type: 'payment.failed', providerRef }));

      expect(await history(sql, 'Payment', payment.id)).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves the fixed model at the step the fix changed.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
