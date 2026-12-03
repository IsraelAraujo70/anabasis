import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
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
import { bookingHandlers as buggyHandlers } from './buggy/src/bookings.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { bookingHandlers as fixedHandlers } from './fixed/src/bookings.js';

const CASE = '150a-booking-object-shorthand';

function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as BuggyClient;
    return { prisma, db, handlers: buggyHandlers };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as FixedClient;
  return { prisma, db, handlers: fixedHandlers };
}

describe('confirm races cancel on a pending booking', () => {
  it.each([
    {
      variant: 'buggy' as const,
      confirmed: 1,
      history: ['(new) -> PENDING', 'PENDING -> CANCELLED', 'CANCELLED -> CONFIRMED'],
    },
    {
      variant: 'fixed' as const,
      confirmed: 0,
      history: ['(new) -> PENDING', 'PENDING -> CANCELLED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { prisma, db, handlers } = boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const booking = await traceRun(() => handlers.create(db as never, 'guest-1'));
      const read = interleaver.pauseAfter(isQuery('Booking', 'findUnique'));
      const confirming = outcome(traceRun(() => handlers.confirm(db as never, booking.id)));
      await untilHeld(read, confirming);

      await traceRun(() => handlers.cancel(db as never, booking.id));
      read.release();

      const res = await confirming;
      expect({
        confirmed: res.ok ? res.value : res.error,
        history: await history(sql, 'Booking', booking.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
