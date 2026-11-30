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
import { AccountsModule as BuggyAccountsModule } from './buggy/src/accounts/accounts.module.js';
import { UnlockCron as BuggyUnlockCron } from './buggy/src/accounts/unlock.cron.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { RiskDecisionsConsumer as BuggyConsumer } from './buggy/src/risk/risk-decisions.consumer.js';
import { RiskModule as BuggyRiskModule } from './buggy/src/risk/risk.module.js';
import { AccountsModule as FixedAccountsModule } from './fixed/src/accounts/accounts.module.js';
import { UnlockCron as FixedUnlockCron } from './fixed/src/accounts/unlock.cron.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { RiskDecisionsConsumer as FixedConsumer } from './fixed/src/risk/risk-decisions.consumer.js';
import { RiskModule as FixedRiskModule } from './fixed/src/risk/risk.module.js';

const CASE = '03-account-lock-keys';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyAccountsModule, BuggyRiskModule] }, BuggyPrismaService, prisma);
    return { app, cron: app.get(BuggyUnlockCron), consumer: app.get(BuggyConsumer) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedAccountsModule, FixedRiskModule] }, FixedPrismaService, prisma);
  return { app, cron: app.get(FixedUnlockCron), consumer: app.get(FixedConsumer) };
}

// Interleaving: the unlock cron takes its advisory lock, reads an account
// whose login lock expired, and is held; a fraud verdict arrives from Kafka;
// then the cron resumes. The consumer locks `hashtext(id)` while everything
// else locks `hashtext('account:' || id)`, so on the buggy twin the two never
// exclude each other and the cron lifts the fraud suspension.
describe('login unlock races a fraud suspension', () => {
  it.each([
    {
      variant: 'buggy' as const,
      consumerWhileCronHeld: 'settled',
      history: ['(new) -> LOCKED', 'LOCKED -> SUSPENDED', 'SUSPENDED -> ACTIVE'],
    },
    {
      variant: 'fixed' as const,
      // Same lock key: the consumer waits for the cron's transaction to end.
      consumerWhileCronHeld: 'blocked',
      history: ['(new) -> LOCKED', 'LOCKED -> ACTIVE', 'ACTIVE -> SUSPENDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, cron, consumer } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const [account] = await sql<{ id: string }>`
        INSERT INTO "Account" (id, email, status, "failedLogins", "lockedUntil", "updatedAt")
        VALUES (gen_random_uuid(), ${`${crypto.randomUUID()}@example.com`}, 'LOCKED', 5,
                now() - interval '1 minute', now())
        RETURNING id`;
      const id = account?.id ?? '';

      const cronHasRead = interleaver.pauseAfter(isQuery('Account', 'findUniqueOrThrow'));
      const unlock = outcome(traceRun(() => cron.unlockExpired()));
      await untilHeld(cronHasRead, unlock);

      const suspend = outcome(traceRun(() => consumer.onDecision({ accountId: id, verdict: 'fraud' })));
      const consumerWhileCronHeld = await settledOrBlocked(suspend, databaseName(CASE, variant));
      cronHasRead.release();

      const results = await Promise.all([unlock, suspend]);
      expect(results.every((r) => r.ok)).toBe(true);
      expect({ consumerWhileCronHeld, history: await history(sql, 'Account', id) }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
