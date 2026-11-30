import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { BookingsModule as BuggyBookingsModule } from './buggy/src/bookings/bookings.module.js';
import { BookingsService as BuggyBookingsService } from './buggy/src/bookings/bookings.service.js';
import { CompleteStaysCron as BuggyCron } from './buggy/src/bookings/complete-stays.cron.js';
import { PaymentGateway as BuggyGateway } from './buggy/src/bookings/payment-gateway.js';
import { PaymentWebhookController as BuggyWebhook } from './buggy/src/bookings/payment-webhook.controller.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { BookingsModule as FixedBookingsModule } from './fixed/src/bookings/bookings.module.js';
import { BookingsService as FixedBookingsService } from './fixed/src/bookings/bookings.service.js';
import { CompleteStaysCron as FixedCron } from './fixed/src/bookings/complete-stays.cron.js';
import { PaymentGateway as FixedGateway } from './fixed/src/bookings/payment-gateway.js';
import { PaymentWebhookController as FixedWebhook } from './fixed/src/bookings/payment-webhook.controller.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '04-booking-awaiting-payment';

/** Stands in for the payment provider's HTTP API; its answer comes back through the webhook. */
const provider = {
  createIntent: async (bookingId: string) => ({ id: `pi_${bookingId}`, clientSecret: 'secret' }),
};

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile({ imports: [BuggyBookingsModule] }, BuggyPrismaService, traced(CASE, variant, new BuggyClient({ adapter })), [
      [BuggyGateway, provider],
    ]);
    return {
      app,
      bookings: app.get(BuggyBookingsService),
      webhook: app.get(BuggyWebhook),
      cron: app.get(BuggyCron),
    };
  }
  const app = await compile({ imports: [FixedBookingsModule] }, FixedPrismaService, traced(CASE, variant, new FixedClient({ adapter })), [
    [FixedGateway, provider],
  ]);
  return { app, bookings: app.get(FixedBookingsService), webhook: app.get(FixedWebhook), cron: app.get(FixedCron) };
}

const DAY_MS = 24 * 60 * 60 * 1000;

// No race needed: the happy path. Checkout moves the booking to
// AWAITING_PAYMENT, but the payment webhook still expects PENDING, so on the
// buggy twin a paid booking waits forever and is never completed.
describe('a guest checks out, pays, and stays', () => {
  it.each([
    {
      variant: 'buggy' as const,
      history: ['(new) -> PENDING', 'PENDING -> AWAITING_PAYMENT'],
    },
    {
      variant: 'fixed' as const,
      history: [
        '(new) -> PENDING',
        'PENDING -> AWAITING_PAYMENT',
        'AWAITING_PAYMENT -> CONFIRMED',
        'CONFIRMED -> COMPLETED',
      ],
    },
  ])('$variant', async ({ variant, history: expected }) => {
    const { app, bookings, webhook, cron } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const booking = await traceRun(() =>
        bookings.create({
        guestId: 'g-1',
        roomId: 'r-101',
        checkIn: new Date(Date.now() - 3 * DAY_MS),
        checkOut: new Date(Date.now() - DAY_MS),
        amountCents: 30_000,
        }),
      );
      await traceRun(() => bookings.checkout(booking.id));
      await traceRun(() => webhook.handle({ type: 'payment_intent.succeeded', intentId: `pi_${booking.id}` }));
      await traceRun(() => cron.completeFinishedStays());

      expect(await history(sql, 'Booking', booking.id)).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, is also a run of the fixed model.
it('the traces conform to the models', () => expectConformance(CASE, 'conforms'));
