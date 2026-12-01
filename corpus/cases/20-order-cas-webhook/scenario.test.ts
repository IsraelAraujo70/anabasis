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
import { OrdersController as BuggyOrders } from './buggy/src/orders/orders.controller.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { WebhooksController as BuggyWebhooks } from './buggy/src/webhooks/webhooks.controller.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersController as FixedOrders } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { WebhooksController as FixedWebhooks } from './fixed/src/webhooks/webhooks.controller.js';

const CASE = '20-order-cas-webhook';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, orders: app.get(BuggyOrders), webhooks: app.get(BuggyWebhooks) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, orders: app.get(FixedOrders), webhooks: app.get(FixedWebhooks) };
}

// Interleaving: the carrier's `parcel.shipped` reads a PAID order, passes the
// table check and is held right there; the customer cancels; then the
// webhook resumes and writes.
describe('a shipping webhook and a cancel race on a paid order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // No lock anywhere: the cancel never waits.
      cancelWhileWebhookHeld: 'settled',
      webhook: 'ok',
      cancel: 'ok',
      // The cancelled order ships anyway.
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      cancelWhileWebhookHeld: 'settled',
      // The compare-and-set asks for PAID, finds CANCELLED, matches nothing.
      webhook: 'ConflictException',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders, webhooks } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create({ customerId: 'customer-1', totalCents: 4200 }));
      await traceRun(() => webhooks.handle({ type: 'payment.succeeded', orderId: order.id }));

      const webhookHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const webhook = outcome(traceRun(() => webhooks.handle({ type: 'parcel.shipped', orderId: order.id })));
      await untilHeld(webhookHasRead, webhook);

      const cancel = outcome(traceRun(() => orders.cancel(order.id)));
      const cancelWhileWebhookHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      webhookHasRead.release();

      const [shipped, cancelled] = await Promise.all([webhook, cancel]);
      expect({
        cancelWhileWebhookHeld,
        webhook: shipped.ok ? 'ok' : shipped.error,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Order', order.id),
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
