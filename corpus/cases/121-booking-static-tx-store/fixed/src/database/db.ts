import { TransactionContext } from '../common/transaction/index.js';
import { PrismaClient } from '../generated/prisma/client.js';
import type { DatabaseService } from './database.service.js';

/**
 * The client repositories inject. Each call goes to the transaction
 * `runTransaction` opened for the current async context, or to the plain
 * client outside one.
 */
export abstract class Db extends PrismaClient {}

export function ambientDb(database: DatabaseService): Db {
  return new Proxy(database, {
    get(target, key) {
      const client: object = TransactionContext.current()?.client ?? target;
      const value: unknown = Reflect.get(client, key);
      return typeof value === 'function' ? value.bind(client) : value;
    },
  }) as unknown as Db;
}
