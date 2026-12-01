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
import type { QueryEvent } from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PayoutsController as BuggyPayouts } from './buggy/src/payouts/payouts.controller.js';
import { PayoutsModule as BuggyPayoutsModule } from './buggy/src/payouts/payouts.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PayoutsController as FixedPayouts } from './fixed/src/payouts/payouts.controller.js';
import { PayoutsModule as FixedPayoutsModule } from './fixed/src/payouts/payouts.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '48-payout-parent-lock';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPayoutsModule] }, BuggyPrismaService, prisma);
    return { app, payouts: app.get(BuggyPayouts) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPayoutsModule] }, FixedPrismaService, prisma);
  return { app, payouts: app.get(FixedPayouts) };
}

// Interleaving: `send` reads the pending payout (under the transfer's lock)
// and is held right after that read; `cancel` runs; then `send` resumes.
describe('a payout is sent and cancelled at once', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // `cancel` takes no lock: it never waits.
      cancelWhileSendHeld: 'settled',
      send: 'ok',
      cancel: 'ok',
      // The cancelled payout is sent anyway.
      history: ['(new) -> PENDING', 'PENDING -> CANCELLED', 'CANCELLED -> SENT'],
    },
    {
      variant: 'fixed' as const,
      // `cancel` waits on the transfer's lock, then reads SENT and refuses.
      cancelWhileSendHeld: 'blocked',
      send: 'ok',
      cancel: 'ConflictException',
      history: ['(new) -> PENDING', 'PENDING -> SENT'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payouts } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const transfer = await traceRun(() => payouts.receive({ amount: 100 }));
      const payout = await traceRun(() => payouts.plan(transfer.id, { recipientId: 'r-1', amount: 40 }));

      // `send` reads the payout twice: hold it after the second read, the one it tests.
      const sendHasRead = interleaver.pauseAfter(isNth(isQuery('Payout', 'findUniqueOrThrow'), 2));
      const send = outcome(traceRun(() => payouts.send(payout.id)));
      await untilHeld(sendHasRead, send);

      const cancel = outcome(traceRun(() => payouts.cancel(payout.id)));
      const cancelWhileSendHeld = await settledOrBlocked(cancel, databaseName(CASE, variant));
      sendHasRead.release();

      const [sent, cancelled] = await Promise.all([send, cancel]);
      expect({
        cancelWhileSendHeld,
        send: sent.ok ? 'ok' : sent.error,
        cancel: cancelled.ok ? 'ok' : cancelled.error,
        history: await history(sql, 'Payout', payout.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

/** Matches the `n`-th query `match` accepts. */
function isNth(match: (e: QueryEvent) => boolean, n: number): (e: QueryEvent) => boolean {
  let seen = 0;
  return (e) => match(e) && ++seen === n;
}

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has statements the fixed IR has at other lines: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
