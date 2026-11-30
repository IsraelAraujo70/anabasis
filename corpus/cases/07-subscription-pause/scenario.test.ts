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
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { BillingCron as BuggyBillingCron } from './buggy/src/subscriptions/billing.cron.js';
import { SubscriptionsModule as BuggySubscriptionsModule } from './buggy/src/subscriptions/subscriptions.module.js';
import { SubscriptionsService as BuggySubscriptionsService } from './buggy/src/subscriptions/subscriptions.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { BillingCron as FixedBillingCron } from './fixed/src/subscriptions/billing.cron.js';
import { SubscriptionsModule as FixedSubscriptionsModule } from './fixed/src/subscriptions/subscriptions.module.js';
import { SubscriptionsService as FixedSubscriptionsService } from './fixed/src/subscriptions/subscriptions.service.js';

const CASE = '07-subscription-pause';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile(
      { imports: [BuggySubscriptionsModule] },
      BuggyPrismaService,
      traced(CASE, variant, new BuggyClient({ adapter })),
    );
    return { app, subscriptions: app.get(BuggySubscriptionsService), billing: app.get(BuggyBillingCron) };
  }
  const app = await compile({ imports: [FixedSubscriptionsModule] }, FixedPrismaService, traced(CASE, variant, new FixedClient({ adapter })));
  return { app, subscriptions: app.get(FixedSubscriptionsService), billing: app.get(FixedBillingCron) };
}

// No race needed: the customer pauses, then the billing cron runs. Pausing
// only stamps `pausedAt`, so on the buggy twin PAUSED is never reached and
// the paused customer is invoiced anyway.
describe('a paused subscription reaches the end of its period', () => {
  it.each([
    { variant: 'buggy' as const, history: ['(new) -> ACTIVE'], invoices: 1 },
    { variant: 'fixed' as const, history: ['(new) -> ACTIVE', 'ACTIVE -> PAUSED'], invoices: 0 },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, subscriptions, billing } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const [subscription] = await sql<{ id: string }>`
        INSERT INTO "Subscription" (id, "customerId", "priceCents", status, "currentPeriodEnd", "updatedAt")
        VALUES (gen_random_uuid(), 'cus-1', 1500, 'ACTIVE', now() - interval '1 hour', now())
        RETURNING id`;
      const id = subscription?.id ?? '';

      await traceRun(() => subscriptions.pause(id));
      await traceRun(() => billing.invoiceDueSubscriptions());

      const [invoices] = await sql<{ n: number }>`
        SELECT count(*)::int AS n FROM "Invoice" WHERE "subscriptionId" = ${id}`;
      expect({ history: await history(sql, 'Subscription', id), invoices: invoices?.n }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves the fixed model at the step the fix changed.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
