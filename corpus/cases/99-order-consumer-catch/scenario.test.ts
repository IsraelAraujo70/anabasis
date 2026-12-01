import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  outcome,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { OrdersController as BuggyOrdersController } from './buggy/src/orders/orders.controller.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { CarrierClient as BuggyCarrier } from './buggy/src/shipping/carrier.client.js';
import { NotificationsClient as BuggyNotifications } from './buggy/src/shipping/notifications.client.js';
import { ShipmentConsumer as BuggyConsumer } from './buggy/src/shipping/shipment.consumer.js';
import { ShippingModule as BuggyShippingModule } from './buggy/src/shipping/shipping.module.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersController as FixedOrdersController } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { CarrierClient as FixedCarrier } from './fixed/src/shipping/carrier.client.js';
import { NotificationsClient as FixedNotifications } from './fixed/src/shipping/notifications.client.js';
import { ShipmentConsumer as FixedConsumer } from './fixed/src/shipping/shipment.consumer.js';
import { ShippingModule as FixedShippingModule } from './fixed/src/shipping/shipping.module.js';

const CASE = '99-order-consumer-catch';

/** The carrier, replaced: every booking succeeds. */
class FakeCarrier {
  async book(orderId: string): Promise<{ trackingCode: string }> {
    return { trackingCode: `trk-${orderId}` };
  }
}

/** The notifications service, replaced: it answers 503 while `down`. */
class FakeNotifications {
  down = false;

  async orderShipped(): Promise<void> {
    if (this.down) throw new Error('notifications answered 503');
  }
}

// The scenario delivers `order.paid` by calling the consumer's handler, as
// the Kafka transport does; the base class's try/catch is the code under test.
async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  const notifications = new FakeNotifications();
  const carrier = new FakeCarrier();
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }));
    const app = await compile({ imports: [BuggyOrdersModule, BuggyShippingModule] }, BuggyPrismaService, prisma, [
      [BuggyCarrier, carrier],
      [BuggyNotifications, notifications],
    ]);
    return { app, notifications, orders: app.get(BuggyOrdersController), consumer: app.get(BuggyConsumer) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }));
  const app = await compile({ imports: [FixedOrdersModule, FixedShippingModule] }, FixedPrismaService, prisma, [
    [FixedCarrier, carrier],
    [FixedNotifications, notifications],
  ]);
  return { app, notifications, orders: app.get(FixedOrdersController), consumer: app.get(FixedConsumer) };
}

// The order ships and commits; telling the customer fails afterwards. The
// base class catches the error after the commit: the buggy `onFailure`
// holds an order that already shipped.
describe('the notification fails after the order shipped', () => {
  it.each([
    {
      variant: 'buggy' as const,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED', 'SHIPPED -> ON_HOLD'],
    },
    {
      variant: 'fixed' as const,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, notifications, orders, consumer } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 4200 }));
      await traceRun(() => orders.pay(order.id));
      notifications.down = true;
      // The base class swallows the error: the offset is committed.
      const consumed = await outcome(traceRun(() => consumer.onOrderPaid({ orderId: order.id })));
      expect({ consumed: consumed.ok, history: await history(sql, 'Order', order.id) }).toEqual({
        consumed: true,
        ...expected,
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Kafka delivers at least once. A redelivered `order.paid` for an order
// cancelled meanwhile fails in the handler's transaction (the update finds
// no PAID order and throws); the transaction rolls back and the catch runs.
// The buggy catch takes the cancelled order to ON_HOLD, and releasing it
// ships it.
describe('order.paid arrives for a cancelled order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      released: 'ok',
      history: [
        '(new) -> PENDING',
        'PENDING -> PAID',
        'PAID -> CANCELLED',
        'CANCELLED -> ON_HOLD',
        'ON_HOLD -> PAID',
        'PAID -> SHIPPED',
      ],
    },
    {
      variant: 'fixed' as const,
      released: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, orders, consumer } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 1500 }));
      await traceRun(() => orders.pay(order.id));
      await traceRun(() => orders.cancel(order.id));
      await traceRun(() => consumer.onOrderPaid({ orderId: order.id }));
      const released = await outcome(traceRun(() => orders.release(order.id)));
      await traceRun(() => consumer.onOrderPaid({ orderId: order.id }));
      expect({
        released: released.ok ? 'ok' : released.error,
        history: await history(sql, 'Order', order.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it: releasing the cancelled order
// the buggy catch held finds it ON_HOLD, which the fixed model cannot reach.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
