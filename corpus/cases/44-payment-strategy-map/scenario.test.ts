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
import { PaymentsController as BuggyPayments } from './buggy/src/payments/payments.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { ProviderWebhookController as BuggyWebhook } from './buggy/src/payments/provider-webhook.controller.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentsController as FixedPayments } from './fixed/src/payments/payments.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { ProviderWebhookController as FixedWebhook } from './fixed/src/payments/provider-webhook.controller.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '44-payment-strategy-map';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma);
    return { app, payments: app.get(BuggyPayments), webhook: app.get(BuggyWebhook) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma);
  return { app, payments: app.get(FixedPayments), webhook: app.get(FixedWebhook) };
}

// Interleaving: the warehouse's capture of an authorized wallet payment reads
// it, passes the status test, and is held right there; the customer voids
// it; then the capture resumes and runs the wallet strategy the map gives.
describe('a capture and a void race on an authorized wallet payment', () => {
  it.each([
    {
      variant: 'buggy' as const,
      voidWhileCaptureHeld: 'settled',
      capture: 'ok',
      void: 'ok',
      // The voided payment is captured anyway.
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED', 'VOIDED -> CAPTURED'],
    },
    {
      variant: 'fixed' as const,
      voidWhileCaptureHeld: 'settled',
      // The wallet strategy asks for AUTHORIZED, finds VOIDED, matches nothing.
      capture: 'ConflictException',
      void: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments, webhook } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() =>
        payments.create({ orderRef: 'order-1', amountCents: 4200, method: 'WALLET' }),
      );
      await traceRun(() => webhook.authorization({ paymentId: payment.id, approved: true }));

      const captureHasRead = interleaver.pauseAfter(isQuery('Payment', 'findUniqueOrThrow'));
      const capturing = outcome(traceRun(() => payments.capture(payment.id)));
      await untilHeld(captureHasRead, capturing);

      const voiding = outcome(traceRun(() => payments.void(payment.id)));
      const voidWhileCaptureHeld = await settledOrBlocked(voiding, databaseName(CASE, variant));
      captureHasRead.release();

      const [captured, voided] = await Promise.all([capturing, voiding]);
      expect({
        voidWhileCaptureHeld,
        capture: captured.ok ? 'ok' : captured.error,
        void: voided.ok ? 'ok' : voided.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has a write the fixed IR has no statement
// for: the fix moved it (the wallet strategy's write, one line down).
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
