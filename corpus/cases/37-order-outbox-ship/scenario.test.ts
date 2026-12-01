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
  type Sql,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { OrdersService as BuggyOrdersService } from './buggy/src/orders/orders.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { OrderPaidConsumer as BuggyConsumer } from './buggy/src/shipping/order-paid.consumer.js';
import { ShippingModule as BuggyShippingModule } from './buggy/src/shipping/shipping.module.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { OrdersService as FixedOrdersService } from './fixed/src/orders/orders.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { OrderPaidConsumer as FixedConsumer } from './fixed/src/shipping/order-paid.consumer.js';
import { ShippingModule as FixedShippingModule } from './fixed/src/shipping/shipping.module.js';

const CASE = '37-order-outbox-ship';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule, BuggyShippingModule] }, BuggyPrismaService, prisma);
    return { app, orders: app.get(BuggyOrdersService), consumer: app.get(BuggyConsumer) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule, FixedShippingModule] }, FixedPrismaService, prisma);
  return { app, orders: app.get(FixedOrdersService), consumer: app.get(FixedConsumer) };
}

/** The `order.paid` rows the outbox holds for an order, as the connector would publish them. */
async function published(sql: Sql, orderId: string) {
  return sql<{ id: string; orderId: string }>`
    SELECT id, "orderId" FROM "OutboxMessage" WHERE topic = 'order.paid' AND "orderId" = ${orderId}`;
}

async function shipments(sql: Sql, orderId: string): Promise<number> {
  const [row] = await sql<{ n: number }>`SELECT count(*)::int AS n FROM "Shipment" WHERE "orderId" = ${orderId}`;
  return row?.n ?? 0;
}

// Interleaving: the connector delivers the order's one `order.paid` row; the
// consumer creates the parcel and is held there, before its transaction (if
// any) commits; the connector delivers the same row again (a rebalance before
// the offset was committed); then the first delivery resumes.
describe('the paid-order message delivered twice', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Nothing records the message: the redelivery books a second parcel.
      secondWhileFirstHeld: 'settled',
      shipments: 2,
    },
    {
      variant: 'fixed' as const,
      // The redelivery waits on the uncommitted marker's unique index, then
      // inserts no marker and books nothing.
      secondWhileFirstHeld: 'blocked',
      shipments: 1,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders, consumer } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create());
      await traceRun(() => orders.markPaid(order.id));
      const [message, ...more] = await published(sql, order.id);
      expect(more).toEqual([]);
      if (!message) throw new Error('markPaid wrote no outbox row');

      const firstHasShipped = interleaver.pauseAfter(isQuery('Shipment', 'create'));
      const first = outcome(traceRun(() => consumer.onOrderPaid(message)));
      await untilHeld(firstHasShipped, first);

      const second = outcome(traceRun(() => consumer.onOrderPaid(message)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasShipped.release();

      const [a, b] = await Promise.all([first, second]);
      expect({ first: a.ok, second: b.ok }).toEqual({ first: true, second: true });
      expect({ secondWhileFirstHeld, shipments: await shipments(sql, order.id) }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// The causality the fix relies on: paying an order twice writes one message.
describe('paying an order twice', () => {
  it.each(['buggy', 'fixed'] as const)('%s writes one outbox row', async (variant) => {
    const { app, orders } = await boot(variant, new Interleaver());
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create());
      await traceRun(() => orders.markPaid(order.id));
      const again = await outcome(traceRun(() => orders.markPaid(order.id)));
      expect(again.ok ? 'ok' : again.error).toBe('ConflictException');
      expect((await published(sql, order.id)).length).toBe(1);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// A free consumer (any message, any id) breaks the promise on both twins: the
// marker dedupes a message, not an order. Only the outbox link, one message
// per order, makes the fixed twin correct; a model without it must report a
// violation on both.
describe('a message the outbox did not write', () => {
  it.each(['buggy', 'fixed'] as const)('%s ships the order again', async (variant) => {
    const { app, orders, consumer } = await boot(variant, new Interleaver());
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create());
      await traceRun(() => orders.markPaid(order.id));
      const [message] = await published(sql, order.id);
      if (!message) throw new Error('markPaid wrote no outbox row');
      await traceRun(() => consumer.onOrderPaid(message));
      await traceRun(() => consumer.onOrderPaid({ id: crypto.randomUUID(), orderId: order.id }));
      expect(await shipments(sql, order.id)).toBe(2);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models (the promise that
// counts is listed as not checked against traces); the buggy run's parcel create is at a line the fixed IR has no statement for: the fix moved it into the transaction.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
