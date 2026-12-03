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
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersController as FixedOrders } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '100c-order-sync-row-helper';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, orders: app.get(BuggyOrders) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, orders: app.get(FixedOrders) };
}

// Interleaving: `shipBatch` reads a batch of PAID orders and is held right
// after `findMany`; a concurrent `cancel` moves one order to CANCELLED;
// `shipBatch` runs its synchronous validation helpers over the stale rows and
// writes SHIPPED.
describe('a batch ship validated by sync row helpers races a cancel', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelWhileShipHeld: 'settled',
      shipBatch: { ok: true, shipped: 1 },
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      cancelWhileShipHeld: 'settled',
      shipBatch: { ok: true, shipped: 0 },
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create({ batchId: 'batch-1', totalCents: 3100 }));
      await traceRun(() => orders.pay(order.id));

      const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findMany'));
      const shipping = outcome(traceRun(() => orders.shipBatch('batch-1')));
      await untilHeld(shipHasRead, shipping);

      const cancelling = outcome(traceRun(() => orders.cancel(order.id)));
      const cancelWhileShipHeld = await settledOrBlocked(cancelling, databaseName(CASE, variant));
      shipHasRead.release();

      const [shipped, cancelled] = await Promise.all([shipping, cancelling]);
      expect({
        cancelWhileShipHeld,
        shipBatch: shipped.ok ? { ok: true, shipped: shipped.value.shipped } : { ok: false, error: shipped.error },
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Order', order.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
