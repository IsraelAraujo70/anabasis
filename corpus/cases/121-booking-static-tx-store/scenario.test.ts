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
import { BookingsController as BuggyBookings } from './buggy/src/bookings/bookings.controller.js';
import { BookingsModule as BuggyBookingsModule } from './buggy/src/bookings/bookings.module.js';
import { NotifierClient as BuggyNotifier } from './buggy/src/bookings/notifier.client.js';
import { DatabaseService as BuggyDatabaseService } from './buggy/src/database/database.service.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { BookingsController as FixedBookings } from './fixed/src/bookings/bookings.controller.js';
import { BookingsModule as FixedBookingsModule } from './fixed/src/bookings/bookings.module.js';
import { NotifierClient as FixedNotifier } from './fixed/src/bookings/notifier.client.js';
import { DatabaseService as FixedDatabaseService } from './fixed/src/database/database.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';

const CASE = '121-booking-static-tx-store';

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

/** The guest messaging service, replaced. */
class FakeNotifier {
  calls: string[] = [];

  async bookingCancelled(bookingId: string): Promise<void> {
    this.calls.push(`cancelled ${bookingId}`);
  }
}

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  const notifier = new FakeNotifier();
  if (variant === 'buggy') {
    const client = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const prisma = asDatabaseService(client, BuggyDatabaseService);
    const app = await compile({ imports: [BuggyBookingsModule] }, BuggyDatabaseService, prisma, [[BuggyNotifier, notifier]]);
    return { app, notifier, bookings: app.get(BuggyBookings) };
  }
  const client = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const prisma = asDatabaseService(client, FixedDatabaseService);
  const app = await compile({ imports: [FixedBookingsModule] }, FixedDatabaseService, prisma, [[FixedNotifier, notifier]]);
  return { app, notifier, bookings: app.get(FixedBookings) };
}

// Interleaving: `cancel` reads a CONFIRMED booking and is held right there;
// `checkIn` runs; then `cancel` resumes. In the buggy twin the read is before
// `runTransaction`, so nothing is locked: the check-in commits and the cancel
// lands on CHECKED_IN. In the fixed twin the read is under the row lock: the
// check-in waits, then reads CANCELLED and refuses.
describe('cancel and check-in race on a confirmed booking', () => {
  it.each([
    {
      variant: 'buggy' as const,
      checkInWhileCancelHeld: 'settled',
      cancel: 'ok',
      checkIn: 'ok',
      history: ['(new) -> HELD', 'HELD -> CONFIRMED', 'CONFIRMED -> CHECKED_IN', 'CHECKED_IN -> CANCELLED'],
    },
    {
      variant: 'fixed' as const,
      checkInWhileCancelHeld: 'blocked',
      cancel: 'ok',
      checkIn: 'ConflictException',
      history: ['(new) -> HELD', 'HELD -> CONFIRMED', 'CONFIRMED -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, notifier, bookings } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const booking = await traceRun(() => bookings.hold({ roomId: 'room-12', guestName: 'A. Guest' }));
      await traceRun(() => bookings.confirm(booking.id));

      const cancelHasRead = interleaver.pauseAfter(isQuery('Booking', 'findUniqueOrThrow'));
      const cancel = outcome(traceRun(() => bookings.cancel(booking.id)));
      await untilHeld(cancelHasRead, cancel);

      const checkIn = outcome(traceRun(() => bookings.checkIn(booking.id)));
      const checkInWhileCancelHeld = await settledOrBlocked(checkIn, databaseName(CASE, variant));
      cancelHasRead.release();

      const [cancelled, checkedIn] = await Promise.all([cancel, checkIn]);
      expect({
        checkInWhileCancelHeld,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        checkIn: checkedIn.ok ? 'ok' : checkedIn.error,
        history: await history(sql, 'Booking', booking.id),
        // The notifier hears of the cancel once, after its commit.
        notified: notifier.calls,
      }).toEqual({ ...expected, notified: [`cancelled ${booking.id}`] });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it: the fixed model reads after the lock.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
