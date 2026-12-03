import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import {
  PaymentProcessor as BuggyProcessor,
  PaymentWebhook as BuggyWebhook,
} from './buggy/src/payments.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import {
  PaymentProcessor as FixedProcessor,
  PaymentWebhook as FixedWebhook,
} from './fixed/src/payments.js';

const CASE = '150d-payment-class-expr';

function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma) as unknown as BuggyClient;
    return { prisma, processor: new BuggyProcessor(db), webhook: new BuggyWebhook(db) };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma) as unknown as FixedClient;
  return { prisma, processor: new FixedProcessor(db), webhook: new FixedWebhook(db) };
}

describe('a late failure webhook lands after a refund', () => {
  it.each([
    {
      variant: 'buggy' as const,
      failed: 1,
      history: [
        '(new) -> PENDING',
        'PENDING -> AUTHORIZED',
        'AUTHORIZED -> CAPTURED',
        'CAPTURED -> REFUNDED',
        'REFUNDED -> FAILED',
      ],
    },
    {
      variant: 'fixed' as const,
      failed: 0,
      history: [
        '(new) -> PENDING',
        'PENDING -> AUTHORIZED',
        'AUTHORIZED -> CAPTURED',
        'CAPTURED -> REFUNDED',
      ],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { prisma, processor, webhook } = boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => processor.create(5000));
      await traceRun(() => processor.authorize(payment.id));
      await traceRun(() => processor.capture(payment.id));
      await traceRun(() => processor.refund(payment.id));
      const failed = await traceRun(() => webhook.handleFailure(payment.id));

      expect({
        failed,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
