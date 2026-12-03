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
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentsController as FixedPayments } from './fixed/src/payments/payments.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '100b-payment-cast-where';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma);
    return { app, payments: app.get(BuggyPayments) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma);
  return { app, payments: app.get(FixedPayments) };
}

// Interleaving: `capture` reads an AUTHORIZED payment and is held; `voidPayment`
// moves it to VOIDED; `capture` then writes with its cast CAS `where`.
describe('a cast-guarded capture and a void race on an authorized payment', () => {
  it.each([
    {
      variant: 'buggy' as const,
      voidWhileCaptureHeld: 'settled',
      capture: 'ok',
      voided: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED', 'VOIDED -> CAPTURED'],
    },
    {
      variant: 'fixed' as const,
      voidWhileCaptureHeld: 'settled',
      capture: 'ConflictException',
      voided: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> VOIDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const account = await traceRun(() => payments.createAccount({ owner: 'acct-1' }));
      const payment = await traceRun(() => payments.createPayment(account.id, { amountCents: 1500 }));
      await traceRun(() => payments.authorize(payment.id));

      const captureHasRead = interleaver.pauseAfter(isQuery('Payment', 'findUniqueOrThrow'));
      const capturing = outcome(traceRun(() => payments.capture(account.id, payment.id)));
      await untilHeld(captureHasRead, capturing);

      const voiding = outcome(traceRun(() => payments.voidPayment(payment.id)));
      const voidWhileCaptureHeld = await settledOrBlocked(voiding, databaseName(CASE, variant));
      captureHasRead.release();

      const [captured, voided] = await Promise.all([capturing, voiding]);
      expect({
        voidWhileCaptureHeld,
        capture: captured.ok ? 'ok' : captured.error,
        voided: voided.ok ? 'ok' : voided.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Parent status filter: an account is frozen before capture runs.
describe('capturing an authorized payment on a frozen account', () => {
  it.each([
    {
      variant: 'buggy' as const,
      capture: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED', 'AUTHORIZED -> CAPTURED'],
    },
    {
      variant: 'fixed' as const,
      capture: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> AUTHORIZED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payments } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const account = await traceRun(() => payments.createAccount({ owner: 'acct-2' }));
      const payment = await traceRun(() => payments.createPayment(account.id, { amountCents: 2000 }));
      await traceRun(() => payments.authorize(payment.id));
      await traceRun(() => payments.freezeAccount(account.id));

      const captured = await outcome(traceRun(() => payments.capture(account.id, payment.id)));
      expect({
        capture: captured.ok ? 'ok' : captured.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
