import { PrismaClient } from '../generated/prisma/client.js';
import type { DatabaseService } from './database.service.js';
import { transactionContext } from './transaction-context.js';

/**
 * The client repositories inject. Each call goes to the transaction
 * `runTransaction` opened for the current async context, or to the plain
 * client outside one, so no repository ever takes a transaction as a
 * parameter.
 */
export abstract class Db extends PrismaClient {}

export function ambientDb(database: DatabaseService): Db {
  return new Proxy(database, {
    get(target, key) {
      const client: object = transactionContext.getStore()?.client ?? target;
      const value: unknown = Reflect.get(client, key);
      return typeof value === 'function' ? value.bind(client) : value;
    },
  }) as unknown as Db;
}
