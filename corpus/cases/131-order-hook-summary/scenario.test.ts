import { setTimeout as sleep } from 'node:timers/promises';
import { PrismaPg } from '@prisma/adapter-pg';
import { afterEach, describe, expect, it, vi } from 'vitest';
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
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { OrdersController as BuggyOrdersController } from './buggy/src/orders/orders.controller.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersController as FixedOrdersController } from './fixed/src/orders/orders.controller.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '131-order-hook-summary';

afterEach(() => {
  vi.unstubAllGlobals();
});

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, orders: app.get(BuggyOrdersController) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, orders: app.get(FixedOrdersController) };
}

async function waitForAudits(sql: Sql, orderId: string, count: number) {
  const deadline = Date.now() + 10_000;
  for (;;) {
    const rows = await sql<{ event: string; externalRef: string | null; detail: string }>`
      SELECT event, "externalRef", detail FROM "AuditLog"
      WHERE "orderId" = ${orderId} ORDER BY "createdAt", event`;
    if (rows.length >= count) return rows;
    if (Date.now() > deadline) throw new Error(`audit logs not written: ${JSON.stringify(rows)}`);
    await sleep(20);
  }
}

async function waitForSynced(sql: Sql, orderId: string) {
  const deadline = Date.now() + 10_000;
  for (;;) {
    const [row] = await sql<{ synced: boolean }>`
      SELECT "syncedAt" IS NOT NULL AS synced FROM "Order" WHERE id = ${orderId}`;
    if (row?.synced) return true;
    if (Date.now() > deadline) throw new Error('order was not marked synced');
    await sleep(20);
  }
}

describe('the fire-and-forget hook parses HTTP json/text, logs, and writes AuditLog', () => {
  it.each([{ variant: 'buggy' as const }, { variant: 'fixed' as const }])('$variant', async ({ variant }) => {
    let calls = 0;
    vi.stubGlobal('fetch', async (_url: string, init?: { body?: string }) => {
      calls += 1;
      const parsed = JSON.parse(init?.body ?? '{}') as { event?: string };
      if (parsed.event === 'paid') {
        return {
          ok: true,
          json: async () => ({ ref: 'wh-paid-1', status: 'accepted' }),
          text: async () => 'accepted',
        };
      }
      return {
        ok: false,
        json: async () => ({}),
        text: async () => 'downstream unavailable',
      };
    });

    const { app, orders } = await boot(variant, new Interleaver());
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 3200 }));
      await traceRun(() => orders.pay(order.id));
      await waitForSynced(sql, order.id);
      await traceRun(() => orders.cancel(order.id));
      const audits = await waitForAudits(sql, order.id, 2);
      expect({
        calls,
        audits,
        history: await history(sql, 'Order', order.id),
      }).toEqual({
        calls: 2,
        audits: [
          { event: 'paid', externalRef: 'wh-paid-1', detail: 'accepted' },
          { event: 'cancelled', externalRef: null, detail: 'downstream unavailable' },
        ],
        history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED'],
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Interleaving: `ship` reads a PAID order and is held right after its read;
// a concurrent `cancel` runs meanwhile. In the buggy twin `ship` took no row
// lock before its read: `cancel` commits PAID -> CANCELLED and `ship` then
// overwrites CANCELLED -> SHIPPED. In the fixed twin `ship` holds FOR UPDATE
// before its read, so `cancel` blocks and then sees SHIPPED and throws.
describe('a cancel lands while ship is between its read and its write', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelWhileShipHeld: 'settled',
      cancelled: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
      events: ['cancelled', 'paid', 'shipped'],
    },
    {
      variant: 'fixed' as const,
      cancelWhileShipHeld: 'blocked',
      cancelled: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED'],
      events: ['paid', 'shipped'],
    },
  ])('$variant', async ({ variant, events, ...expected }) => {
    vi.stubGlobal('fetch', async (_url: string, init?: { body?: string }) => {
      const parsed = JSON.parse(init?.body ?? '{}') as { event?: string };
      return {
        ok: true,
        json: async () => ({ ref: `wh-${parsed.event ?? 'ev'}`, status: 'ok' }),
        text: async () => 'ok',
      };
    });

    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => orders.place({ total: 1900 }));
      await traceRun(() => orders.pay(order.id));
      await waitForSynced(sql, order.id);

      const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const ship = outcome<unknown>(traceRun(() => orders.ship(order.id)));
      await untilHeld(shipHasRead, ship);

      const cancel = outcome<unknown>(traceRun(() => orders.cancel(order.id)));
      const cancelWhileShipHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      shipHasRead.release();

      const [shipped, cancelled] = await Promise.all([ship, cancel]);
      const audits = await waitForAudits(sql, order.id, events.length);
      expect({
        cancelWhileShipHeld,
        shipped: shipped.ok ? 'ok' : shipped.error,
        cancelled: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Order', order.id),
        events: audits.map((a) => a.event).sort(),
      }).toEqual({ ...expected, shipped: 'ok', events: [...events].sort() });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
