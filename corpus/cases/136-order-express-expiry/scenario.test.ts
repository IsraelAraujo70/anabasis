import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  Interleaver,
  isQuery,
  outcome,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { buildServices as buildBuggy } from './buggy/src/container.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { buildServices as buildFixed } from './fixed/src/container.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';

const CASE = '136-order-express-expiry';

// No framework: the app wires its services by hand (`buildServices`), and
// so does the scenario, with the traced client in place of the real one.
function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as BuggyClient;
    return { prisma, services: buildBuggy(db) };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as FixedClient;
  return { prisma, services: buildFixed(db) };
}

// Interleaving: the expiry worker lists the unpaid orders past the payment
// window and is held right after; the payment webhook marks the order paid
// and the warehouse ships it; then the worker resumes and cancels.
describe('the expiry worker races a payment and a shipment', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // The cancel filters on id alone: a shipped order is cancelled.
      cancelled: 1,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED', 'SHIPPED -> CANCELLED'],
    },
    {
      variant: 'fixed' as const,
      // The cancel asks for PENDING, finds SHIPPED, matches nothing.
      cancelled: 0,
      history: ['(new) -> PENDING', 'PENDING -> PAID', 'PAID -> SHIPPED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { prisma, services } = boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const order = await traceRun(() => services.orders.place({ customerId: 'customer-1', totalCents: 4200 }));

      // An hour from now, the order is past its payment window.
      const later = new Date(Date.now() + 60 * 60 * 1000);
      const workerHasListed = interleaver.pauseAfter(isQuery('Order', 'findMany'));
      const worker = outcome(traceRun(() => services.expiry.expireUnpaid(later)));
      await untilHeld(workerHasListed, worker);

      const paid = await traceRun(() =>
        services.payments.handle({ type: 'payment.succeeded', orderId: order.id, paymentRef: 'pay_1' }),
      );
      await traceRun(() => services.orders.ship(order.id));
      workerHasListed.release();

      const run = await worker;
      expect({
        paid,
        cancelled: run.ok ? run.value : run.error,
        history: await history(sql, 'Order', order.id),
      }).toEqual({ paid: true, ...expected });
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

// Both traces conform to their own twin's models, found in generic mode;
// the buggy run, read against the fixed twin's model, has a cancel the fixed
// IR does not (the fix moved it to `cancelIfPending`).
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
