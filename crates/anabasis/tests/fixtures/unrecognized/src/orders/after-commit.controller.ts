import { AsyncLocalStorage } from 'node:async_hooks';
import { registerHooks } from '@acme/hooks';
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { AmbientDb } from './ambient.controller.js';

type Hook = () => Promise<unknown>;

const base = new PrismaClient();

/** The modeled shape with an after-commit queue (#98). */
const queueStore = new AsyncLocalStorage<{ client: object; afterCommit: Hook[] }>();
export async function runQueued<T>(work: () => Promise<T>): Promise<T> {
  if (queueStore.getStore()) return work();
  const afterCommit: Hook[] = [];
  const result = await base.$transaction((client) => queueStore.run({ client, afterCommit }, work));
  for (const hook of afterCommit) await hook();
  return result;
}

export function afterCommit(hook: Hook): Promise<unknown> | undefined {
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

/** The modeled shape, but some code hands the queue to a package. */
const lostStore = new AsyncLocalStorage<{ client: object; afterCommit: Hook[] }>();
async function runLost<T>(work: () => Promise<T>): Promise<T> {
  if (lostStore.getStore()) return work();
  const afterCommit: Hook[] = [];
  const result = await base.$transaction((client) => lostStore.run({ client, afterCommit }, work));
  for (const hook of afterCommit) await hook();
  return result;
}

/** The modeled shape with no join: a nested call opens a second transaction. */
const soloStore = new AsyncLocalStorage<{ client: object; afterCommit: Hook[] }>();
async function runSolo<T>(work: () => Promise<T>): Promise<T> {
  const afterCommit: Hook[] = [];
  const result = await base.$transaction((client) => soloStore.run({ client, afterCommit }, work));
  for (const hook of afterCommit) await hook();
  return result;
}

/** The modeled shape, but some code copies the context out of the store. */
const copiedStore = new AsyncLocalStorage<{ client: object; afterCommit: Hook[] }>();
async function runCopied<T>(work: () => Promise<T>): Promise<T> {
  if (copiedStore.getStore()) return work();
  const afterCommit: Hook[] = [];
  const result = await base.$transaction((client) => copiedStore.run({ client, afterCommit }, work));
  for (const hook of afterCommit) await hook();
  return result;
}
export function hooksOf(): Hook[] {
  const { client, ...rest } = copiedStore.getStore()!;
  return rest.afterCommit;
}

/** Queues `fn` from a helper whose frame is gone when the hook runs. */
async function schedule(fn: () => Promise<unknown>): Promise<void> {
  await afterCommit(() => fn());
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

  /** A hook queued under a condition runs any number of times, or not at all. */
  @Post(':id/maybe-hook')
  maybeHook(@Param('id') id: string, @Body() body: { cancel: boolean }) {
    return runQueued(async () => { // expect: {"op": "for_each"}
      if (body.cancel) await schedule(() => this.db.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } })); // expect: {"op": "write", "to": "CANCELLED"}
    });
  }

  /**
   * A hook queued per row in a loop of the transaction: the row it closes
   * over is bound to that loop, which is gone when the hooks run.
   */
  @Post('cancel-all')
  cancelAll(@Body() body: { ids: string[] }) {
    return runQueued(async () => { // uncovered: any
      for (const id of body.ids) {
        const order = await this.db.order.findUniqueOrThrow({ where: { id } });
        if (order.status !== OrderStatus.PAID) continue;
        await afterCommit(() => this.db.order.update({ where: { id: order.id }, data: { status: OrderStatus.CANCELLED } }));
      }
    });
  }

  @Post(':id/solo')
  solo(@Param('id') id: string) {
    return runSolo(async () => { // uncovered: any
      await runSolo(async () => { // uncovered: any
        await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
      });
    });
  }

  @Post(':id/copied')
  copied(@Param('id') id: string) {
    return runCopied(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  /** The queue handed to a package, which may queue anything. */
  @Post(':id/lost-queue')
  lostQueue(@Param('id') id: string) {
    return runLost(async () => { // uncovered: any
      const context = lostStore.getStore();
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
      context.pending.push(() => this.db.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }));
    });
  }
}
