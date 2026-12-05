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
import { DbService as BuggyDbService } from './buggy/src/database/db.service.js';
import { TxContext as BuggyTxContext } from './buggy/src/database/tx-context.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { NotifierClient as BuggyNotifier } from './buggy/src/orders/notifier.client.js';
import { OrdersController as BuggyOrders } from './buggy/src/orders/orders.controller.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { DbService as FixedDbService } from './fixed/src/database/db.service.js';
import { TxContext as FixedTxContext } from './fixed/src/database/tx-context.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { NotifierClient as FixedNotifier } from './fixed/src/orders/notifier.client.js';
import { OrdersController as FixedOrders } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';

const CASE = '213-order-ambient-context-wrapper';

interface TxContextLike {
  getStore(): { tx: object } | undefined;
}

/**
 * Wraps the traced + interleaver-extended Prisma client with `DbService`'s
 * `runTransaction` method and ambient proxy routing so queries stay traced
 * while `DbService.runTransaction`, `TxContext.run`, and `afterCommit` run
 * verbatim.
 */
function asDbService<C extends object>(
  client: C,
  service: { prototype: object },
  txContext: TxContextLike,
): C {
  const proxy: C = new Proxy(client, {
    get(target, key) {
      if (key === 'runTransaction') {
        const method = Reflect.get(service.prototype, key) as (...args: unknown[]) => unknown;
        return method.bind(proxy);
      }
      if (key === 'openTransaction') {
        const txFn = Reflect.get(target, '$transaction', target) as (...args: unknown[]) => unknown;
        return (callback: unknown, options?: unknown) => txFn.call(target, callback, options);
      }
      if (key === 'onModuleDestroy') {
        return async () => {};
      }
      const active: object = txContext.getStore()?.tx ?? target;
      const value: unknown = Reflect.get(active, key, active);
      return typeof value === 'function' ? value.bind(active) : value;
    },
  });
  return proxy;
}

class FakeNotifier {
  calls: string[] = [];

  async orderChanged(orderId: string, event: string): Promise<void> {
    this.calls.push(`${event} ${orderId}`);
  }
}

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  const notifier = new FakeNotifier();
  if (variant === 'buggy') {
    const client = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const db = asDbService(client, BuggyDbService, BuggyTxContext);
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyDbService, db, [[BuggyNotifier, notifier]]);
    return { app, notifier, orders: app.get(BuggyOrders) };
  }
  const client = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const db = asDbService(client, FixedDbService, FixedTxContext);
  const app = await compile({ imports: [FixedOrdersModule] }, FixedDbService, db, [[FixedNotifier, notifier]]);
  return { app, notifier, orders: app.get(FixedOrders) };
}

// Interleaving: `cancel` reads a PAID order and is held right there; `ship`
// commits PAID -> SHIPPED; then `cancel` resumes. In the buggy twin `cancel`
// writes CANCELLED by id alone, overwriting terminal SHIPPED. In the fixed
// twin `cancel` uses a compare-and-set `updateMany` with `status: { in: [PENDING, PAID] }`,
// sees count === 0, and rejects with ConflictException.
describe('cancel and ship race on a paid order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancel: 'ok',
      ship: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED', 'SHIPPED -> CANCELLED'],
      events: ['paid', 'shipped', 'cancelled'],
    },
    {
      variant: 'fixed' as const,
      cancel: 'ConflictException',
      ship: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED'],
      events: ['paid', 'shipped'],
    },
  ])('$variant', async ({ variant, events, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, notifier, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 100 }));
      await traceRun(() => orders.pay(order.id));

      const cancelHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const cancel = outcome(traceRun(() => orders.cancel(order.id)));
      await untilHeld(cancelHasRead, cancel);

      const ship = outcome(traceRun(() => orders.ship(order.id)));
      const shipped = await ship;
      cancelHasRead.release();

      const cancelled = await cancel;
      expect({
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        ship: shipped.ok ? 'ok' : shipped.error,
        history: await history(sql, 'Order', order.id),
        notified: notifier.calls,
      }).toEqual({
        ...expected,
        notified: events.map((e) => `${e} ${order.id}`),
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Direct runtime verification of the real Proxy-backed `DbService` constructor,
// `private openTransaction` -> `super.$transaction`, `(tx)` + `()` callbacks,
// nested join, and `TxContext.afterCommit` replay against real Postgres.
it('real DbService proxy and openTransaction work end-to-end on Postgres', async () => {
  const prevUrl = process.env.DATABASE_URL;
  process.env.DATABASE_URL = databaseUrl(CASE, 'fixed');
  const db = new FixedDbService();
  try {
    const events: string[] = [];
    const created = await db.runTransaction(async (tx) => {
      expect(FixedTxContext.hasTransaction()).toBe(true);
      const row = await tx.order.create({ data: { total: 42 } });
      await db.runTransaction(async () => {
        await db.order.updateMany({ where: { id: row.id, status: 'PENDING' }, data: { status: 'PAID' } });
        FixedTxContext.afterCommit(() => {
          events.push(`committed:${row.id}`);
        });
      });
      expect(events).toEqual([]);
      return row;
    });
    expect(events).toEqual([`committed:${created.id}`]);
    const finalRow = await db.order.findUniqueOrThrow({ where: { id: created.id } });
    expect(finalRow.status).toBe('PAID');
  } finally {
    await db.onModuleDestroy();
    process.env.DATABASE_URL = prevUrl;
  }
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
