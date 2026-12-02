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
import { PayoutsController as BuggyPayouts } from './buggy/src/payouts/payouts.controller.js';
import { PayoutsModule as BuggyPayoutsModule } from './buggy/src/payouts/payouts.module.js';
import { RailWebhooksController as BuggyWebhooks } from './buggy/src/payouts/rail-webhooks.controller.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PayoutsController as FixedPayouts } from './fixed/src/payouts/payouts.controller.js';
import { PayoutsModule as FixedPayoutsModule } from './fixed/src/payouts/payouts.module.js';
import { RailWebhooksController as FixedWebhooks } from './fixed/src/payouts/rail-webhooks.controller.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '126-payout-rail-choice';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyPayoutsModule] }, BuggyPrismaService, prisma);
    return { app, payouts: app.get(BuggyPayouts), webhooks: app.get(BuggyWebhooks) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedPayoutsModule] }, FixedPrismaService, prisma);
  return { app, payouts: app.get(FixedPayouts), webhooks: app.get(FixedWebhooks) };
}

// Interleaving: an instant payout is in flight. Its settle (the provider's
// webhook, whose rail the registry's switch picks; or the nightly statement,
// whose rail a ternary on the amount picks) reads SENT and is held right
// there; the provider's "returned" webhook commits (the bank rail, which
// `returnsRail(rail) ?? this.bank` falls back to for instant transfers); then
// the settle resumes and the instant rail writes.
describe('a settle and a return race on an instant payout', () => {
  it.each([
    {
      variant: 'buggy' as const,
      entry: 'settled webhook' as const,
      returnWhileSettleHeld: 'settled',
      settle: 'ok',
      giveBack: 'ok',
      // The returned payout is settled anyway.
      history: ['(new) -> PENDING', 'PENDING -> SENT', 'SENT -> RETURNED', 'RETURNED -> SETTLED'],
    },
    {
      variant: 'buggy' as const,
      entry: 'statement' as const,
      returnWhileSettleHeld: 'settled',
      settle: 'ok',
      giveBack: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> SENT', 'SENT -> RETURNED', 'RETURNED -> SETTLED'],
    },
    {
      variant: 'fixed' as const,
      entry: 'settled webhook' as const,
      returnWhileSettleHeld: 'settled',
      // The instant rail asks for SENT, finds RETURNED, matches nothing.
      settle: 'ConflictException',
      giveBack: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> SENT', 'SENT -> RETURNED'],
    },
    {
      variant: 'fixed' as const,
      entry: 'statement' as const,
      returnWhileSettleHeld: 'settled',
      settle: 'ConflictException',
      giveBack: 'ok',
      history: ['(new) -> PENDING', 'PENDING -> SENT', 'SENT -> RETURNED'],
    },
  ])('$variant, through the $entry', async ({ variant, entry, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, payouts, webhooks } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const payout = await traceRun(() => payouts.create({ accountRef: 'acct-1', amountCents: 12_000, rail: 'INSTANT' }));
      await traceRun(() => payouts.send(payout.id));

      const settleHasRead = interleaver.pauseAfter(isQuery('Payout', 'findUniqueOrThrow'));
      const settling = outcome(
        traceRun<Promise<unknown>>(() =>
          entry === 'statement' ? payouts.arrived(payout.id) : webhooks.settled({ payoutId: payout.id }),
        ),
      );
      await untilHeld(settleHasRead, settling);

      const returning = outcome(traceRun(() => webhooks.returned({ payoutId: payout.id })));
      const returnWhileSettleHeld = await settledOrBlocked(returning, databaseName(CASE, variant));
      settleHasRead.release();

      const [settled, returned] = await Promise.all([settling, returning]);
      expect({
        returnWhileSettleHeld,
        settle: settled.ok ? 'ok' : settled.error,
        giveBack: returned.ok ? 'ok' : returned.error,
        history: await history(sql, 'Payout', payout.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it at the write the fix guards.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
