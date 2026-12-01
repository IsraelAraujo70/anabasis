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
// The app's files import the libraries by their `@shop/*` aliases, as an Nx
// workspace does; vitest resolves them from each twin's own tsconfigs.
import { AppModule as BuggyAppModule } from './buggy/apps/api/src/app.module.js';
import { PaymentsController as BuggyPayments } from './buggy/apps/api/src/payments/payments.controller.js';
import { WarehouseController as BuggyWarehouse } from './buggy/apps/api/src/payments/warehouse.controller.js';
import { PrismaClient as BuggyClient } from './buggy/libs/db/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/libs/db/src/lib/prisma.service.js';
import { AppModule as FixedAppModule } from './fixed/apps/api/src/app.module.js';
import { PaymentsController as FixedPayments } from './fixed/apps/api/src/payments/payments.controller.js';
import { WarehouseController as FixedWarehouse } from './fixed/apps/api/src/payments/warehouse.controller.js';
import { PrismaClient as FixedClient } from './fixed/libs/db/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/libs/db/src/lib/prisma.service.js';

const CASE = '97-payment-monorepo-capture';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyAppModule] }, BuggyPrismaService, prisma);
    return { app, payments: app.get(BuggyPayments), warehouse: app.get(BuggyWarehouse) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedAppModule] }, FixedPrismaService, prisma);
  return { app, payments: app.get(FixedPayments), warehouse: app.get(FixedWarehouse) };
}

// Interleaving: the warehouse's `parcel.dispatched` reads an AUTHORIZED
// payment, passes the check and is held right there; the customer cancels
// and the hold is voided; then the capture resumes and writes.
describe('a capture and a void race on an authorized payment', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // No lock anywhere: the void never waits.
      voidWhileCaptureHeld: 'settled',
      capture: 'ok',
      void: 'ok',
      // The voided payment is captured anyway.
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED', 'VOIDED -> CAPTURED'],
    },
    {
      variant: 'fixed' as const,
      voidWhileCaptureHeld: 'settled',
      // The compare-and-set asks for AUTHORIZED, finds VOIDED, matches nothing.
      capture: 'ConflictException',
      void: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments, warehouse } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.create({ orderId: 'order-1', amountCents: 4200 }));
      await traceRun(() => payments.authorize(payment.id));

      const captureHasRead = interleaver.pauseAfter(isQuery('Payment', 'findUniqueOrThrow'));
      const capture = outcome(traceRun(() => warehouse.handle({ type: 'parcel.dispatched', paymentId: payment.id })));
      await untilHeld(captureHasRead, capture);

      const voided = outcome(traceRun(() => payments.void(payment.id)));
      const voidWhileCaptureHeld = await settledOrBlocked(voided, databaseName(CASE, variant));
      captureHasRead.release();

      const [captured, voidResult] = await Promise.all([capture, voided]);
      expect({
        voidWhileCaptureHeld,
        capture: captured.ok ? 'ok' : captured.error,
        void: voidResult.ok ? 'ok' : voidResult.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run's
// capture writes with `update` where the fixed IR has its `updateMany`, a
// write the fixed model has no statement for.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
