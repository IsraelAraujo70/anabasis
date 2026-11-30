import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  type Sql,
  outcome,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PaymentProvider as BuggyProvider } from './buggy/src/payments/payment-provider.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PaymentsService as BuggyPaymentsService } from './buggy/src/payments/payments.service.js';
import { ProviderWebhookController as BuggyWebhook } from './buggy/src/payments/provider-webhook.controller.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PaymentProvider as FixedProvider } from './fixed/src/payments/payment-provider.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PaymentsService as FixedPaymentsService } from './fixed/src/payments/payments.service.js';
import { ProviderWebhookController as FixedWebhook } from './fixed/src/payments/provider-webhook.controller.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '26-payment-provider-catch';

class ProviderTimeout extends Error {}

/**
 * The provider, replaced. `charge` runs what the scenario sets as the
 * provider's side of the call (such as delivering a webhook), then times out.
 */
class FakeProvider {
  meanwhile: (providerRef: string) => Promise<unknown> = async () => undefined;

  async charge(providerRef: string): Promise<void> {
    await this.meanwhile(providerRef);
    throw new ProviderTimeout('the provider did not answer within 5 s');
  }
}

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  const provider = new FakeProvider();
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma, [[BuggyProvider, provider]]);
    return { app, provider, payments: app.get(BuggyPaymentsService), webhook: app.get(BuggyWebhook) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma, [[FixedProvider, provider]]);
  return { app, provider, payments: app.get(FixedPaymentsService), webhook: app.get(FixedWebhook) };
}

async function reversals(sql: Sql, paymentId: string): Promise<number> {
  const [row] = await sql<{ n: number }>`SELECT count(*)::int AS n FROM "Reversal" WHERE "paymentId" = ${paymentId}`;
  return row?.n ?? 0;
}

// The catch path still does its job in both twins when nothing settled the
// payment: it fails the payment and records the reversal. This runs first:
// conform cannot tell whether a webhook's write by provider reference,
// recorded before a row's create, was on that row, and calls the row
// inconclusive; a row created before the webhook's write has its reference
// on record.
describe('the charge call times out and no webhook comes', () => {
  it.each([{ variant: 'buggy' as const }, { variant: 'fixed' as const }])('$variant', async ({ variant }) => {
    const { app, payments } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.create('order-2', 1500, `ch_${crypto.randomUUID()}`));
      const charged = await outcome(traceRun(() => payments.charge(payment.id)));

      expect({
        charged: charged.ok ? 'ok' : charged.error,
        history: await history(sql, 'Payment', payment.id),
        reversals: await reversals(sql, payment.id),
      }).toEqual({ charged: 'BadGatewayException', history: ['(new) -> PENDING', 'PENDING -> FAILED'], reversals: 1 });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// No race needed: the provider charges the card and sends its webhook, but
// its answer to the charge call itself never arrives. The webhook settles
// the payment first; the timeout lands in the catch afterwards.
describe('the charge call times out after the provider charged the card', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The terminal PAID is overwritten, and a paid charge is voided.
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> FAILED'],
      reversals: 1,
    },
    {
      variant: 'fixed' as const,
      history: ['(new) -> PENDING', 'PENDING -> PAID'],
      reversals: 0,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, provider, payments, webhook } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.create('order-1', 4200, `ch_${crypto.randomUUID()}`));
      // The webhook is its own run: the provider calls the app back.
      provider.meanwhile = (providerRef) => traceRun(() => webhook.handle({ type: 'charge.succeeded', providerRef }));
      const charged = await outcome(traceRun(() => payments.charge(payment.id)));

      expect({
        charged: charged.ok ? 'ok' : charged.error,
        history: await history(sql, 'Payment', payment.id),
        reversals: await reversals(sql, payment.id),
      }).toEqual({ charged: 'BadGatewayException', ...expected });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has a write the fixed IR has no statement
// for: the fix replaced the catch's `update` with a guarded `updateMany`.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
