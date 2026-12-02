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
import { BookingsModule as BuggyBookingsModule } from './buggy/src/bookings/bookings.module.js';
import { BookingsService as BuggyBookingsService } from './buggy/src/bookings/bookings.service.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { WebhooksController as BuggyWebhooks } from './buggy/src/webhooks/webhooks.controller.js';
import { BookingsModule as FixedBookingsModule } from './fixed/src/bookings/bookings.module.js';
import { BookingsService as FixedBookingsService } from './fixed/src/bookings/bookings.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { WebhooksController as FixedWebhooks } from './fixed/src/webhooks/webhooks.controller.js';

const CASE = '120-booking-unrelated-writes';

/**
 * The traced client, with the methods `PrismaService` declares on top of
 * `PrismaClient` (`transaction`): the app's own code runs, on a client whose
 * queries the trace records and the interleaver can hold. `this` is that client.
 */
function withServiceMethods<C extends object>(client: C, service: { prototype: object }): C {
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

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const client = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const prisma = withServiceMethods(client, BuggyPrismaService);
    const app = await compile({ imports: [BuggyBookingsModule] }, BuggyPrismaService, prisma);
    return { app, bookings: app.get(BuggyBookingsService), webhooks: app.get(BuggyWebhooks) };
  }
  const client = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const prisma = withServiceMethods(client, FixedPrismaService);
  const app = await compile({ imports: [FixedBookingsModule] }, FixedPrismaService, prisma);
  return { app, bookings: app.get(FixedBookingsService), webhooks: app.get(FixedWebhooks) };
}

// Interleaving: the deposit webhook reads a HELD booking, passes its test and
// is held right there; the guest cancels; then the webhook resumes and
// writes. The writes in memory elsewhere in the project (the query DTO, the
// collection helpers, the metrics timer) run too, and change nothing here.
describe('a deposit webhook and a cancel race on a held booking', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // `confirm` takes no lock before its read: the cancel's lock is free.
      cancelWhileWebhookHeld: 'settled',
      webhook: 'ok',
      cancel: 'ok',
      // The cancelled booking is confirmed anyway.
      history: ['(new) -> HELD', 'HELD -> CANCELLED', 'CANCELLED -> CONFIRMED'],
    },
    {
      variant: 'fixed' as const,
      // The cancel waits on the webhook's row lock, then cancels the booking it confirmed.
      cancelWhileWebhookHeld: 'blocked',
      webhook: 'ok',
      cancel: 'ok',
      history: ['(new) -> HELD', 'HELD -> CONFIRMED', 'CONFIRMED -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, bookings, webhooks } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const booking = await traceRun(() => bookings.hold('guest-1', 'room-7', 2));
      expect(await traceRun(() => bookings.list({ page: 1, size: 5 }))).toMatchObject({ HELD: [{ id: booking.id }] });

      const webhookHasRead = interleaver.pauseAfter(isQuery('Booking', 'findUniqueOrThrow'));
      const webhook = outcome(traceRun(() => webhooks.deposit({ type: 'deposit.succeeded', bookingId: booking.id })));
      await untilHeld(webhookHasRead, webhook);

      const cancel = outcome(traceRun(() => bookings.cancel(booking.id)));
      const cancelWhileWebhookHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      webhookHasRead.release();

      const [confirmed, cancelled] = await Promise.all([webhook, cancel]);
      expect({
        cancelWhileWebhookHeld,
        webhook: confirmed.ok ? 'ok' : confirmed.error,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Booking', booking.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has statements the fixed IR has at other
// lines: the fix added the lock above them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
