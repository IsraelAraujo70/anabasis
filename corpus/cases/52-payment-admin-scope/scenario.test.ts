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
// Out of the declared scope, by design: support staff reopen a refunded
// payment from the back office, on both twins; without `[scope]` that is
// what breaks terminal-is-final on the fixed twin. Both payments are
// created first: `conform` cannot place a write by `providerRef` that a
// trace shows before the row it may find was created.
describe('a late charge.failed, and a back-office override', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The terminal REFUNDED is overwritten: the books say the payment
      // failed, while the customer was charged and refunded.
      late: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> REFUNDED', 'REFUNDED -> FAILED'],
    },
    {
      variant: 'fixed' as const,
      late: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> REFUNDED'],
    },
  ])('$variant', async ({ variant, late }) => {
    const { app, payments, webhook, admin } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const lateRef = `ch_${crypto.randomUUID()}`;
      const overriddenRef = `ch_${crypto.randomUUID()}`;
      const retried = await traceRun(() => payments.create('order-1', 4200, lateRef));
      const overridden = await traceRun(() => payments.create('order-2', 1500, overriddenRef));

      await traceRun(() => webhook.handle({ type: 'charge.succeeded', providerRef: lateRef }));
      await traceRun(() => payments.refund(retried.id));
      await traceRun(() => webhook.handle({ type: 'charge.failed', providerRef: lateRef }));
      expect(await history(sql, 'Payment', retried.id)).toEqual(late);

      await traceRun(() => webhook.handle({ type: 'charge.succeeded', providerRef: overriddenRef }));
      await traceRun(() => payments.refund(overridden.id));
      await traceRun(() =>
        admin.overrideStatus(overridden.id, { status: 'PAID', note: 'refund reversed by the bank' }),
      );
      expect(await history(sql, 'Payment', overridden.id)).toEqual([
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
// twin's model, has a write the fixed IR does not (the fix moved the late
// failure's write a line down).
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
