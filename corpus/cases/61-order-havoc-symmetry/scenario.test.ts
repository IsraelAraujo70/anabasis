import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseName,
  databaseUrl,
  expectConformance,
  Interleaver,
  isQuery,
  outcome,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { OrdersService as BuggyOrdersService } from './buggy/src/orders/orders.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { OrdersService as FixedOrdersService } from './fixed/src/orders/orders.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '61-order-havoc-symmetry';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, orders: app.get(BuggyOrdersService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, orders: app.get(FixedOrdersService) };
}

// Interleaving: two concurrent allocations of the last remaining unit both read
// remaining = 1 before either decrements. In the buggy twin, the unguarded
// decrement oversells remaining to -1 alongside six equivalent in-transaction
// havoc-only cleanup handlers; in the fixed twin, the conditional updateMany
// rejects the second allocation and leaves remaining = 0.
describe('two allocations of the last remaining unit', () => {
  it.each([
    {
      variant: 'buggy' as const,
      secondWhileFirstHeld: 'settled',
      first: 'ok',
      second: 'ok',
      remaining: -1,
    },
    {
      variant: 'fixed' as const,
      secondWhileFirstHeld: 'settled',
      first: 'ConflictException',
      second: 'ok',
      remaining: 0,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create(`ord-${crypto.randomUUID()}`, 1));

      const firstHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const first = outcome<unknown>(traceRun(() => orders.allocate(order.id, 1)));
      await untilHeld(firstHasRead, first);

      const second = outcome<unknown>(traceRun(() => orders.allocate(order.id, 1)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasRead.release();

      const [a, b] = await Promise.all([first, second]);
      const [row] = await sql<{ remaining: number }>`SELECT remaining FROM "Order" WHERE id = ${order.id}`;
      expect({
        secondWhileFirstHeld,
        first: a.ok ? 'ok' : a.error,
        second: b.ok ? 'ok' : b.error,
        remaining: row?.remaining,
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy trace fails
// conformance against the fixed model because the unguarded update has no
// matching statement in the fixed IR.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
