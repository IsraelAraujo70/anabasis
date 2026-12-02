import { AsyncLocalStorage } from 'node:async_hooks';
import type { Prisma } from '../../generated/prisma/client.js';

/** Work to run once the transaction that queued it has committed. */
export type AfterCommitHook = () => Promise<void>;

/** What the current async context knows about its open transaction. */
export interface TransactionState {
  readonly client: Prisma.TransactionClient;
  readonly afterCommit: AfterCommitHook[];
}

/**
 * The transaction the current async context runs in. Only
 * `DatabaseService.runTransaction` enters `storage`; everything else asks
 * `current()`.
 */
export class TransactionContext {
  static readonly storage = new AsyncLocalStorage<TransactionState>();

  /** The open transaction of the current async context, if any. */
  static current(): TransactionState | undefined {
    return TransactionContext.storage.getStore();
  }
}
