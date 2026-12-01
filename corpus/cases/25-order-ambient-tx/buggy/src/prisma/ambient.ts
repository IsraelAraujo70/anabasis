import { AsyncLocalStorage } from 'node:async_hooks';
import { Injectable } from '@nestjs/common';
import { type Prisma, PrismaClient } from '../generated/prisma/client.js';
import { PrismaService } from './prisma.service.js';

/** The transaction the current async context runs in, if any. */
const ambient = new AsyncLocalStorage<Prisma.TransactionClient>();

/**
 * The client repositories inject. Each call goes to the transaction
 * `runInTx` opened for the current async context, or to the plain client
 * outside one, so no repository ever takes a transaction as a parameter.
 */
export abstract class Db extends PrismaClient {}

export function ambientDb(prisma: PrismaService): Db {
  return new Proxy(prisma, {
    get(target, key) {
      const client: object = ambient.getStore() ?? target;
      const value: unknown = Reflect.get(client, key);
      return typeof value === 'function' ? value.bind(client) : value;
    },
  }) as unknown as Db;
}

@Injectable()
export class TransactionRunner {
  constructor(private readonly prisma: PrismaService) {}

  /**
   * Runs `work` in one transaction: every repository call it makes through
   * `Db` joins it. A call made while a transaction is open joins that one.
   */
  runInTx<T>(work: () => Promise<T>): Promise<T> {
    if (ambient.getStore()) return work();
    return this.prisma.$transaction((tx) => ambient.run(tx, work), {
      isolationLevel: 'ReadCommitted',
      maxWait: 2_000,
      timeout: 5_000,
    });
  }
}
