import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseName,
  databaseUrl,
  expectConformance,
  Interleaver,
  isQuery,
  outcome,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { HoldsModule as BuggyHoldsModule } from './buggy/src/holds/holds.module.js';
import { HoldsService as BuggyHoldsService } from './buggy/src/holds/holds.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { ShowsModule as BuggyShowsModule } from './buggy/src/shows/shows.module.js';
import { ShowsService as BuggyShowsService } from './buggy/src/shows/shows.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { HoldsModule as FixedHoldsModule } from './fixed/src/holds/holds.module.js';
import { HoldsService as FixedHoldsService } from './fixed/src/holds/holds.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { ShowsModule as FixedShowsModule } from './fixed/src/shows/shows.module.js';
import { ShowsService as FixedShowsService } from './fixed/src/shows/shows.service.js';

const CASE = '28-booking-seats';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyShowsModule, BuggyHoldsModule] }, BuggyPrismaService, prisma);
    return { app, shows: app.get(BuggyShowsService), holds: app.get(BuggyHoldsService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedShowsModule, FixedHoldsModule] }, FixedPrismaService, prisma);
  return { app, shows: app.get(FixedShowsService), holds: app.get(FixedHoldsService) };
}

// Interleaving: one hold of a seat looks for an active hold, finds none and is
// held right there; a second hold of the same seat runs; then the first
// resumes. In the buggy twin nothing keeps the second out between the first's
// test and its create. In the fixed twin the second waits on the show's row
// lock, and then sees the first one's hold.
describe('two holds of the same seat', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // A plain read takes no lock: the second hold finishes while the first is held.
      secondWhileFirstHeld: 'settled',
      first: 'ok',
      second: 'ok',
      active: 2,
    },
    {
      variant: 'fixed' as const,
      // The first holds the show's lock until it commits.
      secondWhileFirstHeld: 'blocked',
      first: 'ok',
      second: 'ConflictException',
      active: 1,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, shows, holds } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const show = await traceRun(() => shows.create('matinee', new Date('2027-01-15T15:00:00Z'), ['A1', 'A2']));
      const [seat, other] = await sql<{ id: string }>`SELECT id FROM "Seat" WHERE "showId" = ${show.id} ORDER BY label`;
      if (!seat || !other) throw new Error('the show has no seats');
      // A hold of another seat of the same show is no conflict.
      await traceRun(() => holds.hold(other.id, 'carol'));

      const firstHasLooked = interleaver.pauseAfter(isQuery('SeatHold', 'findFirst'));
      const first = outcome<unknown>(traceRun(() => holds.hold(seat.id, 'alice')));
      await untilHeld(firstHasLooked, first);

      const second = outcome<unknown>(traceRun(() => holds.hold(seat.id, 'bob')));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasLooked.release();

      const [a, b] = await Promise.all([first, second]);
      const [row] = await sql<{ active: number }>`
        SELECT count(*)::int AS active FROM "SeatHold" WHERE "seatId" = ${seat.id} AND status = 'ACTIVE'`;
      expect({
        secondWhileFirstHeld,
        first: a.ok ? 'ok' : a.error,
        second: b.ok ? 'ok' : b.error,
        active: row?.active,
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// A released hold frees the seat in both twins: the promise is about active holds only.
describe('a released seat can be held again', () => {
  it.each(['buggy', 'fixed'] as const)('%s', async (variant) => {
    const { app, shows, holds } = await boot(variant, new Interleaver());
    const sql = await connectSql(CASE, variant);
    try {
      const show = await traceRun(() => shows.create('evening', new Date('2027-01-15T20:00:00Z'), ['B1']));
      const [seat] = await sql<{ id: string }>`SELECT id FROM "Seat" WHERE "showId" = ${show.id}`;
      if (!seat) throw new Error('the show has no seats');
      const first = await traceRun(() => holds.hold(seat.id, 'dave'));
      await expect(traceRun(() => holds.hold(seat.id, 'erin'))).rejects.toThrow('is held');
      expect(await traceRun(() => holds.release(first.id))).toEqual({ released: 1 });
      expect(await traceRun(() => holds.release(first.id))).toEqual({ released: 0 });
      await traceRun(() => holds.hold(seat.id, 'erin'));
      const statuses = await sql<{ status: string }>`
        SELECT status FROM "SeatHold" WHERE "seatId" = ${seat.id} ORDER BY "createdAt"`;
      expect(statuses.map((s) => s.status)).toEqual(['RELEASED', 'ACTIVE']);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's single-row models (the model
// of the promise over two rows is listed as not checked: conform follows one
// row at a time); the buggy run, read against the fixed twin's model, has a
// create the fixed IR has no statement for: the fix moved it into a
// transaction.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
