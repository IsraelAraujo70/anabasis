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
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { OrdersService as BuggyOrdersService } from './buggy/src/orders/orders.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { OrdersService as FixedOrdersService } from './fixed/src/orders/orders.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '222-order-trusted-event-bus';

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

// Interleaving: `ship` reads a PAID order and is held right there; `cancel`
// runs; then `ship` resumes. On the buggy twin this one trace breaks
// terminal-is-final (CANCELLED is overwritten), transition-is-guarded
// (neither write is guarded) and no-stale-transition (ship writes on a read
// that is no longer true).
describe('ship and cancel race on a paid order', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Reading inside a READ COMMITTED transaction takes no lock, so cancel never waits.
      cancelWhileShipHeld: 'settled',
      // Both calls report success, and the cancelled order ships anyway.
      ship: 'ok',
      cancel: 'ok',
      history: ['(new) -> PAID', 'PAID -> CANCELLED', 'CANCELLED -> SHIPPED'],
    },
    {
      variant: 'fixed' as const,
      // cancel waits on ship's row lock, then reads SHIPPED and refuses.
      cancelWhileShipHeld: 'blocked',
      ship: 'ok',
      cancel: 'ConflictException',
      history: ['(new) -> PAID', 'PAID -> SHIPPED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const [order] = await sql<{ id: string }>`
        INSERT INTO "Order" (id, "customerId", "totalCents", status, "updatedAt")
        VALUES (gen_random_uuid(), 'c-1', 4200, 'PAID', now()) RETURNING id`;
      const id = order?.id ?? '';

      const shipHasRead = interleaver.pauseAfter(isQuery('Order', 'findUniqueOrThrow'));
      const ship = outcome(traceRun(() => orders.ship(id)));
      await untilHeld(shipHasRead, ship);

      const cancel = outcome(traceRun(() => orders.cancel(id)));
      const cancelWhileShipHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      shipHasRead.release();

      const [shipped, cancelled] = await Promise.all([ship, cancel]);
      expect({
        cancelWhileShipHeld,
        ship: shipped.ok ? 'ok' : shipped.error,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Order', id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
