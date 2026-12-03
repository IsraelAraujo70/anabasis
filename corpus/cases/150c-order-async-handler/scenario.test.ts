import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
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
import * as buggyOrders from './buggy/src/handlers/orders.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import * as fixedOrders from './fixed/src/handlers/orders.js';

const CASE = '150c-order-async-handler';

function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as BuggyClient;
    return { prisma, db, orders: buggyOrders };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as FixedClient;
  return { prisma, db, orders: fixedOrders };
}

describe('shipOrder races cancelOrder on a paid order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      shipped: 1,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      shipped: 0,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { prisma, db, orders } = boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.placeOrder(db as never, 'customer-1'));
      await traceRun(() => orders.payOrder(db as never, order.id));

      const read = interleaver.pauseAfter(isQuery('Order', 'findUnique'));
      const shipping = outcome(traceRun(() => orders.shipOrder(db as never, order.id)));
      await untilHeld(read, shipping);

      await traceRun(() => orders.cancelOrder(db as never, order.id));
      read.release();

      const res = await shipping;
      expect({
        shipped: res.ok ? res.value : res.error,
        history: await history(sql, 'Order', order.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
