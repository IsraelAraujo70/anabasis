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

const CASE = '23-order-mapper';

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

// Interleaving: `ship` reads a PAID order and is held right there, before it
// maps and tests it; `cancel` runs; then `ship` resumes.
describe('ship and cancel race on a paid order, both testing the mapped order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelWhileShipHeld: 'settled',
      ship: 'ok',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      // cancel waits on ship's row lock, then reads SHIPPED and refuses.
      cancelWhileShipHeld: 'blocked',
      ship: 'ok',
      cancel: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create({ customerId: 'customer-1', totalCents: 4200 }));
      await traceRun(() => orders.pay(order.id));

      const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const ship = outcome(traceRun(() => orders.ship(order.id)));
      await untilHeld(shipHasRead, ship);

      const cancel = outcome(traceRun(() => orders.cancel(order.id)));
      const cancelWhileShipHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      shipHasRead.release();

      const [shipped, cancelled] = await Promise.all([ship, cancel]);
      expect({
        cancelWhileShipHeld,
        ship: shipped.ok ? 'ok' : shipped.error,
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
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
