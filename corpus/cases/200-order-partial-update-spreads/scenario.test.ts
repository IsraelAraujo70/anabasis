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

const CASE = '200-order-partial-update-spreads';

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

// Interleaving: `confirm` reads a PENDING order, passes the check, and is held;
// a concurrent `cancel` moves it to CANCELLED; `confirm` then writes its
// partial-update conditional-spread `data`.
describe('a partial-update confirm and a cancel race on a pending order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelWhileConfirmHeld: 'settled',
      confirm: 'ok',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> CANCELLED', 'CANCELLED -> PAID'],
    },
    {
      variant: 'fixed' as const,
      cancelWhileConfirmHeld: 'settled',
      confirm: 'ConflictException',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create({ customerId: 'cust-1', amountCents: 4200 }));
      await traceRun(() =>
        orders.patchDetails(order.id, {
          externalRef: `ext-${variant}-1`,
          amountCents: 4500,
          meta: { region: 'sa-east' },
        }),
      );

      const shipment = await traceRun(() => orders.createShipment(order.id));
      await traceRun(() => orders.dispatchShipment(shipment.id));
      await traceRun(() => orders.deliverShipment(shipment.id));

      const confirmHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const confirming = outcome(
        traceRun(() =>
          orders.confirm(order.id, {
            invoiceCode: `inv-${variant}-1`,
            settledAt: new Date('2026-12-01T12:00:00Z'),
            meta: { source: 'checkout' },
          }),
        ),
      );
      await untilHeld(confirmHasRead, confirming);

      const cancelling = outcome(traceRun(() => orders.cancel(order.id)));
      const cancelWhileConfirmHeld = await settledOrBlocked(cancelling, databaseName(CASE, variant));
      confirmHasRead.release();

      const [confirmed, cancelled] = await Promise.all([confirming, cancelling]);
      expect({
        cancelWhileConfirmHeld,
        confirm: confirmed.ok ? 'ok' : confirmed.error,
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
