import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  outcome,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PaymentProvider as BuggyProvider } from './buggy/src/payments/payment-provider.js';
import { PaymentsController as BuggyPayments } from './buggy/src/payments/payments.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { ProviderWebhookController as BuggyWebhook } from './buggy/src/payments/provider-webhook.controller.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentProvider as FixedProvider } from './fixed/src/payments/payment-provider.js';
import { PaymentsController as FixedPayments } from './fixed/src/payments/payments.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { ProviderWebhookController as FixedWebhook } from './fixed/src/payments/provider-webhook.controller.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '21-payment-provider-ref';

/** The provider, replaced: `charge` answers only when the scenario says so. */
class HeldProvider {
  private arrive!: () => void;
  private open!: () => void;
  readonly called = new Promise<void>((resolve) => (this.arrive = resolve));
  private readonly gate = new Promise<void>((resolve) => (this.open = resolve));

  async charge(paymentId: string): Promise<{ ref: string }> {
    this.arrive();
    await this.gate;
    return { ref: `ch_${paymentId}` };
  }

  answer(): void {
    this.open();
  }
}

/** `trace` names the trace file: a run the gate does not read goes elsewhere. */
async function boot(variant: 'buggy' | 'fixed', provider: HeldProvider, trace: string = variant) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, trace, new BuggyClient({ adapter }));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma, [[BuggyProvider, provider]]);
    return { app, payments: app.get(BuggyPayments), webhook: app.get(BuggyWebhook) };
  }
  const prisma = traced(CASE, trace, new FixedClient({ adapter }));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma, [[FixedProvider, provider]]);
  return { app, payments: app.get(FixedPayments), webhook: app.get(FixedWebhook) };
}

// No lock to race: the provider posts `charge.succeeded` before its answer to
// `charge` reaches `submit`. The scenario holds that answer, delivers the
// webhook, lets `submit` finish, and redelivers the webhook if the first
// delivery was refused (as the provider does on any non-2xx).
describe('the success webhook beats the answer to charge', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // Found by id: the payment is SUBMITTING, which the webhook accepts.
      early: 'ok',
      redelivered: false,
      // The late PROCESSING write lands on PAID: a paid order shows as pending.
      status: 'PROCESSING',
      history: ['(new) -> CREATED', 'CREATED -> SUBMITTING', 'SUBMITTING -> PAID', 'PAID -> PROCESSING'],
    },
    {
      variant: 'fixed' as const,
      // Found by providerRef, which is not stored yet: `update` finds no row
      // and throws, so the provider retries.
      early: 'PrismaClientKnownRequestError',
      redelivered: true,
      status: 'PAID',
      history: ['(new) -> CREATED', 'CREATED -> SUBMITTING', 'SUBMITTING -> PROCESSING', 'PROCESSING -> PAID'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const provider = new HeldProvider();
    const { app, payments, webhook } = await boot(variant, provider);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.create({ orderRef: 'order-1', amountCents: 4200 }));
      const event = { type: 'charge.succeeded' as const, providerRef: `ch_${payment.id}`, paymentId: payment.id };

      const submit = outcome(traceRun(() => payments.submit(payment.id)));
      const first = await Promise.race([provider.called.then(() => 'charging' as const), submit]);
      if (first !== 'charging') throw new Error(`submit ended before charging: ${JSON.stringify(first)}`);

      const early = await outcome(traceRun(() => webhook.handle(event)));
      provider.answer();
      const submitted = await submit;
      if (!submitted.ok) throw new Error(`submit failed: ${submitted.message}`);
      const redelivered = !early.ok;
      if (redelivered) await traceRun(() => webhook.handle(event));

      const [row] = await sql<{ status: string }>`SELECT status::text AS status FROM "Payment" WHERE id = ${payment.id}`;
      expect({
        early: early.ok ? 'ok' : early.error,
        redelivered,
        status: row?.status,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// What `set_later` relies on (#36): a unique `where` refuses a missing
// providerRef, so a malformed event cannot find a payment that has none yet
// (`updateMany` would turn `null` into IS NULL and find exactly that row).
describe('a webhook with no providerRef', () => {
  it.each([null, undefined])('finds no payment (%s)', async (providerRef) => {
    const provider = new HeldProvider();
    // Its own trace: these runs are not the race the conformance gate reads.
    const { app, payments, webhook } = await boot('fixed', provider, 'fixed-no-ref');
    const sql = await connectSql(CASE, 'fixed');
    try {
      const payment = await traceRun(() => payments.create({ orderRef: 'order-2', amountCents: 100 }));
      const submit = outcome(traceRun(() => payments.submit(payment.id)));
      await Promise.race([provider.called, submit]);
      const event = { type: 'charge.succeeded' as const, providerRef: providerRef as unknown as string, paymentId: payment.id };
      const early = await outcome(traceRun(() => webhook.handle(event)));
      provider.answer();
      await submit;
      expect(early.ok ? 'ok' : early.error).toBe('PrismaClientValidationError');
      expect(await history(sql, 'Payment', payment.id)).toEqual([
        '(new) -> CREATED',
        'CREATED -> SUBMITTING',
        'SUBMITTING -> PROCESSING',
      ]);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models. The buggy run, read
// against the fixed twin's model, cannot be placed: its early webhook finds
// the payment by id, and the fixed statement at that line finds it by a
// providerRef the trace never showed for the row. Inconclusive, never a pass.
it('the traces conform to the models', () => expectConformance(CASE, 'inconclusive'));
