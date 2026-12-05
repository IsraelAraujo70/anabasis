import { AsyncLocalStorage } from 'node:async_hooks';
import type { Prisma } from '../generated/prisma/client.js';

export type AfterCommitHook = () => Promise<void> | void;

export interface TxStore {
  tx: Prisma.TransactionClient;
  afterCommit: AfterCommitHook[];
}

export class TxContext {
  private static storage = new AsyncLocalStorage<TxStore>();

  static get tx(): Prisma.TransactionClient | undefined {
    return this.storage.getStore()?.tx;
  }

  static hasTransaction(): boolean {
    return !!this.tx;
  }

  static getStore(): TxStore | undefined {
    return this.storage.getStore();
  }

  static run<T>(tx: Prisma.TransactionClient, callback: () => Promise<T>): Promise<T> {
    return this.storage.run({ tx, afterCommit: [] }, callback);
  }

  static afterCommit(callback: AfterCommitHook): Promise<void> | void {
    const store = this.storage.getStore();
    if (!store) return callback();
    store.afterCommit.push(callback);
  }
}
