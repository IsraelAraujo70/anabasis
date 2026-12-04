import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  Interleaver,
  isQuery,
  outcome,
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

const CASE = '60-order-readonly-batch-promise-all';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const raw = new BuggyClient({ adapter });
    const prisma = traced(CASE, variant, raw.$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, raw, orders: app.get(BuggyOrders), paid: BuggyOrderStatus.PAID };
  }
  const raw = new FixedClient({ adapter });
  const prisma = traced(CASE, variant, raw.$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, raw, orders: app.get(FixedOrders), paid: FixedOrderStatus.PAID };
}

// Interleaving: `findAll` runs a read-only batch `$transaction([findMany, count])`
// and `summary` runs a read-only `Promise.all([findUnique, count])` inside
// `try`/`catch`. Then `ship` loads `[order, customer]` via `Promise.all` and is
// held right after `Order.findUniqueOrThrow`; `cancel` commits PAID -> CANCELLED;
// then `ship` resumes. On `buggy`, `ship` updates by id alone and overwrites
// CANCELLED -> SHIPPED; on `fixed`, the compare-and-set matches 0 rows and
// throws `ConflictException`.
describe('ship and cancel race alongside read-only batch transaction and Promise.all', () => {
  it.each([
    {
      variant: 'buggy' as const,
      listedTotal: 1,
      summaryPaidCount: 1,
      ship: 'ok',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      listedTotal: 1,
      summaryPaidCount: 1,
      ship: 'ConflictException',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, raw, orders, paid } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const customer = await raw.customer.create({ data: { email: 'buyer@example.invalid' } });
      const created = await traceRun(() => orders.create({ customerId: customer.id, totalCents: 4200 }));
      await traceRun(() => orders.pay(created.id));

      const listed = await traceRun(() => orders.findAll(paid));
      const listedTotal = listed.total;
      const summary = await traceRun(() => orders.summary(created.id));
      const summaryPaidCount = summary.paidCount;

      const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const ship = outcome(traceRun(() => orders.ship(created.id, { customerId: customer.id })));
      await untilHeld(shipHasRead, ship);

      const cancel = await outcome(traceRun(() => orders.cancel(created.id)));
      shipHasRead.release();

      const shipped = await ship;
      expect({
        listedTotal,
        summaryPaidCount,
        ship: shipped.ok ? 'ok' : shipped.error,
        cancel: cancel.ok ? 'ok' : cancel.error,
        history: await history(sql, 'Order', created.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes outside the fixed twin's shifted
// statements.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
