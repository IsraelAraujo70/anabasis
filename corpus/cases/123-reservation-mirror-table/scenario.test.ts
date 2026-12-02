import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import { compile, connectSql, databaseUrl, expectConformance, history, outcome, traced, traceRun } from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { ReservationState as BuggyState } from './buggy/src/reservations/reservation-state.js';
import { ReservationsController as BuggyController } from './buggy/src/reservations/reservations.controller.js';
import { ReservationsModule as BuggyModule } from './buggy/src/reservations/reservations.module.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { ReservationState as FixedState } from './fixed/src/reservations/reservation-state.js';
import { ReservationsController as FixedController } from './fixed/src/reservations/reservations.controller.js';
import { ReservationsModule as FixedModule } from './fixed/src/reservations/reservations.module.js';

const CASE = '123-reservation-mirror-table';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }));
    const app = await compile({ imports: [BuggyModule] }, BuggyPrismaService, prisma);
    return { app, reservations: app.get(BuggyController), State: BuggyState };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }));
  const app = await compile({ imports: [FixedModule] }, FixedPrismaService, prisma);
  return { app, reservations: app.get(FixedController), State: FixedState };
}

// The guest never shows up and the front desk marks the reservation NO_SHOW,
// which keeps the no-show fee. The guest then asks to cancel: the buggy
// cancel, guarded by "anything but COMPLETED", cancels it (and the fee goes
// back); the table allows CANCELLED only from PENDING and CONFIRMED.
describe('a no-show is cancelled afterwards', () => {
  it.each([
    {
      variant: 'buggy' as const,
      cancelled: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> CONFIRMED', 'CONFIRMED -> NO_SHOW', 'NO_SHOW -> CANCELLED'],
    },
    {
      variant: 'fixed' as const,
      cancelled: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> CONFIRMED', 'CONFIRMED -> NO_SHOW'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, reservations, State } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const reservation = await traceRun(() => reservations.book({ guestName: 'Ada', roomRef: 'room-12' }));
      await traceRun(() => reservations.changeStatus(reservation.id, { status: State.CONFIRMED }));
      await traceRun(() => reservations.changeStatus(reservation.id, { status: State.NO_SHOW }));
      // The channel manager reports a cancellation of its own: too late on both twins.
      await traceRun(() => reservations.onChannelEvent({ reservationId: reservation.id, state: State.CANCELLED }));
      const cancelled = await outcome(
        traceRun(() => reservations.changeStatus(reservation.id, { status: State.CANCELLED })),
      );
      expect({
        cancelled: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Reservation', reservation.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run's cancel
// is a write the fixed twin has no statement for.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
