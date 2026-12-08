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
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { OrdersService as BuggyOrdersService } from './buggy/src/orders/orders.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { OrdersService as FixedOrdersService } from './fixed/src/orders/orders.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '228-order-typed-data-spread';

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

describe('ship and cancel race while OrderNotesRepository strips relation via rest spread', () => {
  it.each([
    {
      variant: 'buggy' as const,
      ship: 'ok',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      ship: 'ConflictException',
      cancel: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.create('c-1', 4200));
      await traceRun(() => orders.pay(order.id));

      if (variant === 'buggy') {
        const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
        const ship = outcome(
          traceRun(async () => {
            await orders.ship(order.id);
          }),
        );
        await untilHeld(shipHasRead, ship);

        const cancel = await outcome(
          traceRun(async () => {
            await orders.cancel(order.id);
          }),
        );
        shipHasRead.release();
        const shipped = await ship;
        expect({
          ship: shipped.ok ? 'ok' : shipped.error,
          cancel: cancel.ok ? 'ok' : cancel.error,
          history: await history(sql, 'Order', order.id),
        }).toEqual(expected);
      } else {
        const cancel = await outcome(
          traceRun(async () => {
            await orders.cancel(order.id);
          }),
        );
        const shipped = await outcome(
          traceRun(async () => {
            await orders.ship(order.id);
          }),
        );
        expect({
          ship: shipped.ok ? 'ok' : shipped.error,
          cancel: cancel.ok ? 'ok' : cancel.error,
          history: await history(sql, 'Order', order.id),
        }).toEqual(expected);
      }
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
