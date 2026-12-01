import { AsyncLocalStorage } from 'node:async_hooks';
import { registerHooks } from '@acme/hooks';
import { Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { AmbientDb } from './ambient.controller.js';

type Hook = () => Promise<unknown>;

const base = new PrismaClient();

/** The modeled shape with an after-commit queue (#98). */
const queueStore = new AsyncLocalStorage<{ client: object; afterCommit: Hook[] }>();
async function runQueued<T>(work: () => Promise<T>): Promise<T> {
  if (queueStore.getStore()) return work();
  const afterCommit: Hook[] = [];
  const result = await base.$transaction((client) => queueStore.run({ client, afterCommit }, work));
  for (const hook of afterCommit) await hook();
  return result;
}

function afterCommit(hook: Hook): Promise<unknown> | undefined {
  const context = queueStore.getStore();
  if (!context) return hook();
  context.afterCommit.push(hook);
}

/** Runs the hooks inside the transaction, before the commit: not the shape. */
const earlyStore = new AsyncLocalStorage<{ client: object; afterCommit: Hook[] }>();
async function runHooksEarly<T>(work: () => Promise<T>): Promise<T> {
  if (earlyStore.getStore()) return work();
  const afterCommit: Hook[] = [];
  const result = await base.$transaction(async (client) => {
    const value = await earlyStore.run({ client, afterCommit }, work);
    for (const hook of afterCommit) await hook();
    return value;
  });
  return result;
}

/** The modeled shape, but some code puts another queue in the context. */
const pendingStore = new AsyncLocalStorage<{ client: object; pending: Hook[] }>();
async function runPending<T>(work: () => Promise<T>): Promise<T> {
  if (pendingStore.getStore()) return work();
  const pending: Hook[] = [];
  const result = await base.$transaction((client) => pendingStore.run({ client, pending }, work));
  for (const hook of pending) await hook();
  return result;
}

/** After-commit hooks the extractor cannot follow (#98). */
@Controller('after-commit')
export class AfterCommitController {
  constructor(private readonly db: AmbientDb) {}

  /** The hook's write runs after the commit, outside the transaction. */
  @Post(':id/queued')
  queued(@Param('id') id: string) {
    return runQueued(async () => {
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // expect: {"op": "write", "to": "SHIPPED"}
      await afterCommit(() => this.db.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } })); // expect: {"op": "write", "to": "CANCELLED"}
    });
  }

  /** The queue handed to a package, which may queue anything. */
  @Post(':id/lost-queue')
  lostQueue(@Param('id') id: string) {
    return runQueued(async () => { // uncovered: any
      const context = queueStore.getStore();
      registerHooks(context?.afterCommit);
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/early')
  early(@Param('id') id: string) {
    return runHooksEarly(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  /** A hook queued on a queue the context no longer holds. */
  @Post(':id/swapped-queue')
  swappedQueue(@Param('id') id: string) {
    return runPending(async () => { // uncovered: any
      const context = pendingStore.getStore();
      if (!context) return;
      context.pending = [];
      context.pending.push(() => this.db.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } })); // uncovered: any
    });
  }
}
