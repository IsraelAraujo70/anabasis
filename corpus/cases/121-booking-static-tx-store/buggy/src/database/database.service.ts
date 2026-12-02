import { Injectable, type OnModuleDestroy } from '@nestjs/common';
import { PrismaPg } from '@prisma/adapter-pg';
import { type AfterCommitHook, TransactionContext } from '../common/transaction/index.js';
import { Prisma, PrismaClient } from '../generated/prisma/client.js';

@Injectable()
export class DatabaseService extends PrismaClient implements OnModuleDestroy {
  constructor() {
    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
  }

  /**
   * Runs `work` in one transaction: every repository call it makes through
   * `Db` joins it, and so does a nested `runTransaction`. The hooks it queues
   * with `afterCommit` run once the transaction has committed, in order.
   */
  async runTransaction<T>(work: () => Promise<T>): Promise<T> {
    if (TransactionContext.current()) return work();
    const afterCommit: AfterCommitHook[] = [];
    const result = await this.$transaction(
      (client) => TransactionContext.storage.run({ client, afterCommit }, work),
      { isolationLevel: Prisma.TransactionIsolationLevel.ReadCommitted, maxWait: 2_000, timeout: 5_000 },
    );
    for (const hook of afterCommit) await hook();
    return result;
  }

  /** Runs `hook` after the open transaction commits, or now outside one. */
  async afterCommit(hook: AfterCommitHook): Promise<void> {
    const state = TransactionContext.current();
    if (!state) return hook();
    state.afterCommit.push(hook);
  }

  async onModuleDestroy(): Promise<void> {
    await this.$disconnect();
  }
}
