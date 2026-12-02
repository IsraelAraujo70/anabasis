import { setTimeout as sleep } from 'node:timers/promises';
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
  type Sql,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { DatabaseService as BuggyDatabaseService } from './buggy/src/database/database.service.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { MailerClient as BuggyMailer } from './buggy/src/notifications/mailer.client.js';
import { OrdersController as BuggyOrdersController } from './buggy/src/orders/orders.controller.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { DatabaseService as FixedDatabaseService } from './fixed/src/database/database.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { MailerClient as FixedMailer } from './fixed/src/notifications/mailer.client.js';
import { OrdersController as FixedOrdersController } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';

const CASE = '125-order-after-commit-notify';

/**
 * The traced client, with the methods `DatabaseService` declares on top of
 * `PrismaClient` (`runTransaction`, `afterCommit`): the app's own code runs,
 * on a client whose queries the trace records. `this` is the traced client.
 */
function asDatabaseService<C extends object>(client: C, service: { prototype: object }): C {
  const own = new Set(Object.getOwnPropertyNames(service.prototype).filter((k) => k !== 'constructor'));
  const proxy: C = new Proxy(client, {
    get(target, key) {
      if (typeof key === 'string' && own.has(key)) {
        const method = Reflect.get(service.prototype, key) as (...args: unknown[]) => unknown;
        return method.bind(proxy);
      }
      return Reflect.get(target, key);
    },
  });
  return proxy;
}

/** The mail provider, replaced. With `failFirst`, the first send of each message fails. */
class FakeMailer {
  sent: string[] = [];
  private readonly failed = new Set<string>();
  constructor(private readonly failFirst: boolean) {}

  async send(orderId: string, kind: string): Promise<void> {
    const key = `${orderId} ${kind}`;
    if (this.failFirst && !this.failed.has(key)) {
      this.failed.add(key);
      this.sent.push(`${kind} failed`);
      throw new Error('mailer answered 503');
    }
    this.sent.push(kind);
  }
}

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver, mailer: FakeMailer) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const client = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const prisma = asDatabaseService(client, BuggyDatabaseService);
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyDatabaseService, prisma, [[BuggyMailer, mailer]]);
    return { app, orders: app.get(BuggyOrdersController) };
  }
  const client = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const prisma = asDatabaseService(client, FixedDatabaseService);
  const app = await compile({ imports: [FixedOrdersModule] }, FixedDatabaseService, prisma, [[FixedMailer, mailer]]);
  return { app, orders: app.get(FixedOrdersController) };
}

/**
 * Waits for the messages nobody awaits: until the order has `count`
 * notifications, each sent or given up on.
 */
async function delivered(sql: Sql, orderId: string, count: number) {
  const deadline = Date.now() + 10_000;
  for (;;) {
    const rows = await sql<{ kind: string; attempts: number; sent: boolean }>`
      SELECT kind, attempts, "sentAt" IS NOT NULL AS sent FROM "Notification"
      WHERE "orderId" = ${orderId} ORDER BY "createdAt", kind`;
    if (rows.length === count && rows.every((r) => r.sent || r.attempts >= 3)) return rows;
    if (Date.now() > deadline) throw new Error(`messages not delivered: ${JSON.stringify(rows)}`);
    await sleep(20);
  }
}

// No race: each change is told to the customer after its commit, by work
// nobody waits for; a failed send is counted and retried by a hook that
// starts the delivery again. The same in both twins.
describe('the customer hears about a payment, after one retry', () => {
  it.each([{ variant: 'buggy' as const }, { variant: 'fixed' as const }])('$variant', async ({ variant }) => {
    const mailer = new FakeMailer(true);
    const { app, orders } = await boot(variant, new Interleaver(), mailer);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 4200 }));
      await traceRun(() => orders.pay(order.id));
      const messages = await delivered(sql, order.id, 1);
      const [row] = await sql<{ notified: boolean }>`
        SELECT "notifiedAt" IS NOT NULL AS notified FROM "Order" WHERE id = ${order.id}`;
      expect({
        sent: mailer.sent,
        messages,
        notified: row?.notified,
        history: await history(sql, 'Order', order.id),
      }).toEqual({
        sent: ['PAID failed', 'PAID'],
        messages: [{ kind: 'PAID', attempts: 1, sent: true }],
        notified: true,
        history: ['(new) -> PENDING', 'PENDING -> PAID'],
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Interleaving: a cancel reads the paid order and is held right there; a ship
// runs meanwhile; then the cancel resumes. In the buggy twin the cancel took
// no lock before its read: the ship commits, and the cancel overwrites
// SHIPPED. In the fixed twin the cancel holds the row lock from before its
// read: the ship waits, then finds the order CANCELLED and is refused.
describe('a ship lands while a cancel is between its read and its write', () => {
  it.each([
    {
      variant: 'buggy' as const,
      shipWhileCancelHeld: 'settled',
      shipped: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED', 'SHIPPED -> CANCELLED'],
      told: ['PAID', 'SHIPPED', 'CANCELLED'],
    },
    {
      variant: 'fixed' as const,
      shipWhileCancelHeld: 'blocked',
      shipped: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
      told: ['PAID', 'CANCELLED'],
    },
  ])('$variant', async ({ variant, told, ...expected }) => {
    const interleaver = new Interleaver();
    const mailer = new FakeMailer(false);
    const { app, orders } = await boot(variant, interleaver, mailer);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 1500 }));
      await traceRun(() => orders.pay(order.id));
      // The payment's message touches the order row (`notifiedAt`): let it
      // finish, so that only the ship can wait on the cancel's lock.
      await delivered(sql, order.id, 1);

      const cancelHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const cancel = outcome<unknown>(traceRun(() => orders.cancel(order.id)));
      await untilHeld(cancelHasRead, cancel);
      const ship = outcome<unknown>(traceRun(() => orders.ship(order.id)));
      const shipWhileCancelHeld = await settledOrBlocked(ship, databaseName(CASE, variant));
      cancelHasRead.release();
      const [cancelled, shipped] = await Promise.all([cancel, ship]);
      const messages = await delivered(sql, order.id, told.length);
      expect({
        shipWhileCancelHeld,
        cancelled: cancelled.ok ? 'ok' : cancelled.error,
        shipped: shipped.ok ? 'ok' : shipped.error,
        history: await history(sql, 'Order', order.id),
        told: messages.map((m) => m.kind).sort(),
      }).toEqual({ ...expected, cancelled: 'ok', told: [...told].sort() });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it at the cancel's read: the fixed
// model reads the order (the same repository line) only after the row lock.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
