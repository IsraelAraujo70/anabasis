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
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { GatewayClient as BuggyGateway, type ChargeOutcome } from './buggy/src/payments/gateway.client.js';
import { GatewayWebhookController as BuggyWebhook } from './buggy/src/payments/gateway-webhook.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { PaymentsService as BuggyPaymentsService } from './buggy/src/payments/payments.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { GatewayClient as FixedGateway } from './fixed/src/payments/gateway.client.js';
import { GatewayWebhookController as FixedWebhook } from './fixed/src/payments/gateway-webhook.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';
import { PaymentsService as FixedPaymentsService } from './fixed/src/payments/payments.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '39-payment-honest-provider';

/**
 * Stands in for the card gateway, honestly: it decides once what it does
 * with each payment, and every answer and webhook it sends says that. The
 * scenario chooses the outcome and whether the answer to the charge is lost.
 */
class Gateway {
  readonly did = new Map<string, ChargeOutcome>();

  constructor(
    private readonly outcome: ChargeOutcome,
    private readonly answerLost: boolean,
  ) {}

  async charge(paymentId: string): Promise<ChargeOutcome | undefined> {
    this.did.set(paymentId, this.outcome);
    return this.answerLost ? undefined : this.outcome;
  }

  /** The webhook it sends for a payment it acted on. */
  event(paymentId: string) {
    const status = this.did.get(paymentId);
    if (status === undefined) throw new Error(`the gateway did nothing with ${paymentId}`);
    return { paymentId, status };
  }
}

async function boot(variant: 'buggy' | 'fixed', gateway: Gateway) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }));
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyPrismaService, prisma, [[BuggyGateway, gateway]]);
    return { app, payments: app.get(BuggyPaymentsService), webhook: app.get(BuggyWebhook) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }));
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedPrismaService, prisma, [[FixedGateway, gateway]]);
  return { app, payments: app.get(FixedPaymentsService), webhook: app.get(FixedWebhook) };
}

async function payment(variant: 'buggy' | 'fixed', id: string) {
  const sql = await connectSql(CASE, variant);
  try {
    const [row] = await sql<{ status: string; creditReturned: number }>`
      SELECT status::text AS status, "creditReturned" FROM "Payment" WHERE id = ${id}`;
    return { row, history: await history(sql, 'Payment', id) };
  } finally {
    await sql.end();
  }
}

// No race needed: the gateway charges the card, its answer times out, and
// its PAID webhook arrives afterwards.
describe('the gateway charges the card but the answer is lost', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The checkout took no answer for a decline and gave the store credit
      // back; the late PAID finds a FAILED payment and changes nothing. The
      // customer paid by card and keeps the credit too.
      row: { status: 'FAILED', creditReturned: 300 },
      history: ['(new) -> PENDING', 'PENDING -> FAILED'],
    },
    {
      variant: 'fixed' as const,
      // The payment waits for the webhook, which settles it.
      row: { status: 'PAID', creditReturned: 0 },
      history: ['(new) -> PENDING', 'PENDING -> PAID'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const gateway = new Gateway('PAID', true);
    const { app, payments, webhook } = await boot(variant, gateway);
    try {
      const { id, outcome } = await traceRun(() => payments.checkout(crypto.randomUUID(), 'order-1', 1000, 300));
      expect(outcome).toBeUndefined();
      await traceRun(() => webhook.handle(gateway.event(id)));

      expect(gateway.did.get(id)).toBe('PAID');
      expect(await payment(variant, id)).toEqual(expected);
    } finally {
      await app.close();
    }
  });
});

// The honest decline, in both twins: the card is declined, the gateway says
// so in its answer and again in a webhook it sends twice, and the store
// credit goes back once.
describe('a declined card returns the store credit once', () => {
  it.each(['buggy' as const, 'fixed' as const])('%s', async (variant) => {
    const gateway = new Gateway('FAILED', false);
    const { app, payments, webhook } = await boot(variant, gateway);
    try {
      const { id, outcome } = await traceRun(() => payments.checkout(crypto.randomUUID(), 'order-2', 1000, 300));
      expect(outcome).toBe('FAILED');
      await traceRun(() => webhook.handle(gateway.event(id)));
      await traceRun(() => webhook.handle(gateway.event(id)));

      expect(await payment(variant, id)).toEqual({
        row: { status: 'FAILED', creditReturned: 300 },
        history: ['(new) -> PENDING', 'PENDING -> FAILED'],
      });
    } finally {
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
