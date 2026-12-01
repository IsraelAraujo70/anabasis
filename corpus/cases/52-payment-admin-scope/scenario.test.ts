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
import { AdminModule as BuggyAdminModule } from './buggy/src/admin/admin.module.js';
import { AdminPaymentsService as BuggyAdmin } from './buggy/src/admin/admin-payments.service.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PaymentsService as BuggyPaymentsService } from './buggy/src/payments/payments.service.js';
import { ProviderWebhookController as BuggyWebhook } from './buggy/src/payments/provider-webhook.controller.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { AdminModule as FixedAdminModule } from './fixed/src/admin/admin.module.js';
import { AdminPaymentsService as FixedAdmin } from './fixed/src/admin/admin-payments.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PaymentsService as FixedPaymentsService } from './fixed/src/payments/payments.service.js';
import { ProviderWebhookController as FixedWebhook } from './fixed/src/payments/provider-webhook.controller.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '52-payment-admin-scope';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile(
      { imports: [BuggyPaymentsModule, BuggyAdminModule] },
      BuggyPrismaService,
      traced(CASE, variant, new BuggyClient({ adapter })),
    );
    return {
      app,
      payments: app.get(BuggyPaymentsService),
      webhook: app.get(BuggyWebhook),
      admin: app.get(BuggyAdmin),
    };
  }
  const app = await compile(
    { imports: [FixedPaymentsModule, FixedAdminModule] },
    FixedPrismaService,
    traced(CASE, variant, new FixedClient({ adapter })),
  );
  return {
    app,
    payments: app.get(FixedPaymentsService),
    webhook: app.get(FixedWebhook),
    admin: app.get(FixedAdmin),
  };
}

// No race needed: the provider retries a `charge.failed` from an earlier
// attempt, and the retry lands after the payment was paid and refunded.
describe('a late charge.failed arrives after the refund', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The terminal REFUNDED is overwritten: the books say the payment
      // failed, while the customer was charged and refunded.
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> REFUNDED', 'REFUNDED -> FAILED'],
    },
    {
      variant: 'fixed' as const,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> REFUNDED'],
    },
  ])('$variant', async ({ variant, history: expected }) => {
    const { app, payments, webhook } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const providerRef = `ch_${crypto.randomUUID()}`;
      const payment = await traceRun(() => payments.create('order-1', 4200, providerRef));
      await traceRun(() => webhook.handle({ type: 'charge.succeeded', providerRef }));
      await traceRun(() => payments.refund(payment.id));
      await traceRun(() => webhook.handle({ type: 'charge.failed', providerRef }));

      expect(await history(sql, 'Payment', payment.id)).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Out of the declared scope, by design: support staff reopen a refunded
// payment from the back office on both twins. Without `[scope]` this is
// what breaks terminal-is-final on the fixed twin.
describe('the back office sets any status', () => {
  it.each(['buggy' as const, 'fixed' as const])('%s', async (variant) => {
    const { app, payments, webhook, admin } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const providerRef = `ch_${crypto.randomUUID()}`;
      const payment = await traceRun(() => payments.create('order-2', 1500, providerRef));
      await traceRun(() => webhook.handle({ type: 'charge.succeeded', providerRef }));
      await traceRun(() => payments.refund(payment.id));
      await traceRun(() =>
        admin.overrideStatus(payment.id, { status: 'PAID', note: 'refund reversed by the bank' }),
      );

      expect(await history(sql, 'Payment', payment.id)).toEqual([
        '(new) -> PENDING',
        'PENDING -> PAID',
        'PAID -> REFUNDED',
        'REFUNDED -> PAID',
      ]);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models (`conform` reads every
// process, whatever the scope); the buggy run, read against the fixed
// twin's model, leaves it at the late failure.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
