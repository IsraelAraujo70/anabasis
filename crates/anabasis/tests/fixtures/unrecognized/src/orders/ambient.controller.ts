import { AsyncLocalStorage } from 'node:async_hooks';
import { archiveOrder } from '@acme/archiver';
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';

/** The client a proxy sends to the transaction in async-local storage. */
export abstract class AmbientDb extends PrismaClient {}

/** Configured as an ambient wrapper, but it never opens a transaction. */
async function runInTxBroken<T>(work: () => Promise<T>): Promise<T> {
  return work();
}

const store = new AsyncLocalStorage<object>();
const requestContext = new AsyncLocalStorage<object>();

/** The one shape modeled. */
function runInTxGood<T>(work: () => Promise<T>): Promise<T> {
  if (store.getStore()) return work();
  return base.$transaction((tx) => store.run(tx, work));
}

/** A store of its own making: its `run` writes, then runs `work` twice. */
const fakeStore = {
  getStore: () => undefined,
  run: async <T>(tx: object, work: () => Promise<T>): Promise<T> => {
    await base.order.updateMany({ where: { status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });
    await work();
    return work();
  },
};

/** The modeled shape, on a store that is no AsyncLocalStorage. */
function runFakeStore<T>(work: () => Promise<T>): Promise<T> {
  if (fakeStore.getStore()) return work();
  return base.$transaction((tx) => fakeStore.run(tx, work));
}

/** The modeled shape, with `work` swapped for another function by a default parameter. */
function runSwapped<T>(
  work: () => Promise<T>,
  _swap = (work = async () => {
    await base.order.updateMany({ where: { status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });
    return undefined as T;
  }),
): Promise<T> {
  if (store.getStore()) return work();
  return base.$transaction((tx) => store.run(tx, work));
}

/** Joins whenever a request context is set, which is not a transaction. */
function runOtherStore<T>(work: () => Promise<T>): Promise<T> {
  if (requestContext.getStore()) return work();
  return base.$transaction((tx) => store.run(tx, work));
}
const base = new PrismaClient();

/** Runs `work` once outside the transaction too. */
async function runTwice<T>(work: () => Promise<T>): Promise<T> {
  await work();
  return base.$transaction((tx) => store.run(tx, work));
}

/** Runs `work` outside any transaction when asked. */
function runMaybe<T>(work: () => Promise<T>, plain: boolean): Promise<T> {
  if (plain) return work();
  return base.$transaction((tx) => store.run(tx, work));
}

/** Writes in the transaction before handing it to `work`. */
function runAudited<T>(work: () => Promise<T>): Promise<T> {
  return base.$transaction(async (tx) => {
    await tx.order.updateMany({ where: { status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });
    return store.run(tx, work);
  });
}

/** Ambient transactions the extractor cannot follow (#37). */
@Controller('ambient')
export class AmbientController {
  constructor(private readonly db: AmbientDb) {}

  @Post(':id/broken')
  broken(@Param('id') id: string) {
    return runInTxBroken(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/twice')
  twice(@Param('id') id: string) {
    return runTwice(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/maybe')
  maybe(@Param('id') id: string, @Body() body: { plain: boolean }) {
    return runMaybe(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    }, body.plain);
  }

  @Post(':id/audited')
  audited(@Param('id') id: string) {
    return runAudited(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  /** A wrapper in the wrong shape, called inside an open transaction. */
  @Post(':id/nested')
  nested(@Param('id') id: string) {
    return runInTxGood(async () => {
      await runTwice(async () => { // uncovered: any
        await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
      });
    });
  }

  @Post(':id/other-store')
  otherStore(@Param('id') id: string) {
    return runOtherStore(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/fake-store')
  fakeStoreRun(@Param('id') id: string) {
    return runFakeStore(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/swapped')
  swappedRun(@Param('id') id: string) {
    return runSwapped(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  /** The ambient client handed to a package. */
  @Post(':id/archive')
  async archive(@Param('id') id: string) {
    await archiveOrder(this.db, id); // uncovered: any
  }
}
