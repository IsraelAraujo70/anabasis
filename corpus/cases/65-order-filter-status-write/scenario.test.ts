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
import { OrderStatus as BuggyOrderStatus } from './buggy/src/generated/prisma/enums.js';
import { OrdersController as BuggyOrders } from './buggy/src/orders/orders.controller.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrderStatus as FixedOrderStatus } from './fixed/src/generated/prisma/enums.js';
import { OrdersController as FixedOrders } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '65-order-filter-status-write';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, orders: app.get(BuggyOrders), paid: BuggyOrderStatus.PAID };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, orders: app.get(FixedOrders), paid: FixedOrderStatus.PAID };
}

// Interleaving: `findAll(PAID)` runs alongside `ship` and `cancel`. `ship` reads
// a PAID order and is held right after its read; `cancel` runs; then `ship`
// resumes. On the buggy twin `ship` holds no lock, so `cancel` commits
// PAID -> CANCELLED and `ship` overwrites CANCELLED -> SHIPPED. On the fixed
// twin `ship` locks the row with FOR UPDATE inside `$transaction`, so `cancel`
// waits and then rejects the already-shipped order.
describe('ship and cancel race while findAll builds a local status filter in memory', () => {
  it.each([
    {
      variant: 'buggy' as const,
      listedCount: 1,
      cancelWhileShipHeld: 'settled',
      ship: 'ok',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      listedCount: 1,
      cancelWhileShipHeld: 'blocked',
      ship: 'ok',
      cancel: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders, paid } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const created = await traceRun(() => orders.create({ customerId: 'cust-1', totalCents: 4200 }));
      await traceRun(() => orders.pay(created.id));

      const listed = await traceRun(() => orders.findAll(paid));
      const listedCount = listed.items.filter((item) => item.id === created.id && item.exported).length;

      const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const ship = outcome(traceRun(() => orders.ship(created.id)));
      await untilHeld(shipHasRead, ship);

      const cancel = outcome(traceRun(() => orders.cancel(created.id)));
      const cancelWhileShipHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      shipHasRead.release();

      const [shipped, cancelled] = await Promise.all([ship, cancel]);
      expect({
        listedCount,
        cancelWhileShipHeld,
        ship: shipped.ok ? 'ok' : shipped.error,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Order', created.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes outside the fixed twin's locked
// transaction.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
