import { AsyncLocalStorage } from 'node:async_hooks';
import type { Prisma } from '../generated/prisma/client.js';

/** Work to run once the transaction that queued it has committed. */
export type AfterCommitHook = () => Promise<void>;

/** What the current async context knows about its open transaction. */
export interface TransactionContext {
  readonly client: Prisma.TransactionClient;
  readonly afterCommit: AfterCommitHook[];
}

/** The transaction the current async context runs in, if any. */
export const transactionContext = new AsyncLocalStorage<TransactionContext>();
