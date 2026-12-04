import { Injectable, type OnModuleDestroy } from '@nestjs/common';
import { PrismaPg } from '@prisma/adapter-pg';
import { Prisma, PrismaClient } from '../generated/prisma/client.js';
import { type AfterCommitHook, TxContext } from './tx-context.js';

export interface TransactionOptions {
  isolationLevel?: Prisma.TransactionIsolationLevel;
  maxWait?: number;
  timeout?: number;
}

@Injectable()
export class DbService extends PrismaClient implements OnModuleDestroy {
  constructor() {
    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
    return new Proxy(this, {
      get(target, prop) {
        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {
          const value: unknown = Reflect.get(target, prop, target);
          return typeof value === 'function' ? value.bind(target) : value;
        }
        const active: object = TxContext.getStore()?.tx ?? target;
        const value: unknown = Reflect.get(active, prop, active);
        return typeof value === 'function' ? value.bind(active) : value;
      },
    });
  }

  async runTransaction<T>(
    callback: (tx: Prisma.TransactionClient) => Promise<T>,
    options?: TransactionOptions,
  ): Promise<T> {
    const current = TxContext.getStore()?.tx;
    if (current) return callback(current);

    let afterCommit: AfterCommitHook[] = [];
    const result = await this.openTransaction(async (tx) => {
      return TxContext.run(tx, async () => {
        const res = await callback(tx);
        afterCommit = [...TxContext.getStore()!.afterCommit];
        return res;
      });
    }, options);

    for (const fn of afterCommit) {
      await fn();
    }
    return result;
  }

  private openTransaction<T>(
    callback: (tx: Prisma.TransactionClient) => Promise<T>,
    options?: TransactionOptions,
  ): Promise<T> {
    return super.$transaction(callback, options);
  }

  async onModuleDestroy(): Promise<void> {
    await this.$disconnect();
  }
}
