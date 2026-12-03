import { AsyncLocalStorage } from 'node:async_hooks';
import { archiveOrder } from '@acme/archiver';
import { AsyncLocalStorage as AcmeStorage } from '@acme/als';
import { sharedStore } from './ambient-store.js';
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';

/** The client a proxy sends to the transaction in async-local storage. */
export abstract class AmbientDb extends PrismaClient {
  /** Implemented by the proxy, which the extractor does not read. */
  abstract archive(id: string): Promise<void>;
}

/** Configured as an ambient wrapper, but it never opens a transaction. */
async function runInTxBroken<T>(work: () => Promise<T>): Promise<T> {
  return work();
}

const store = new AsyncLocalStorage<object>();
const requestContext = new AsyncLocalStorage<object>();

/** The one shape modeled, on a store nothing else enters. */
const goodStore = new AsyncLocalStorage<object>();
export function runInTxGood<T>(work: () => Promise<T>): Promise<T> {
  if (goodStore.getStore()) return work();
  return base.$transaction((tx) => goodStore.run(tx, work));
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
const swapStore = new AsyncLocalStorage<object>();
function runSwapped<T>(
  work: () => Promise<T>,
  _swap = (work = async () => {
    await base.order.updateMany({ where: { status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });
    return undefined as T;
  }),
): Promise<T> {
  if (swapStore.getStore()) return work();
  return base.$transaction((tx) => swapStore.run(tx, work));
}

/** Joins whenever a request context is set, which is not a transaction. */
const otherRunStore = new AsyncLocalStorage<object>();
function runOtherStore<T>(work: () => Promise<T>): Promise<T> {
  if (requestContext.getStore()) return work();
  return base.$transaction((tx) => otherRunStore.run(tx, work));
}

/** `work` also runs in the options, outside the transaction. */
const optionStore = new AsyncLocalStorage<object>();
function runOptionWork<T>(work: () => Promise<T>): Promise<T> {
  if (optionStore.getStore()) return work();
  return base.$transaction((tx) => optionStore.run(tx, work), (work(), { timeout: 5_000 }) as never);
}

/** The modeled shape, but an interceptor enters the same store. */
const interceptStore = new AsyncLocalStorage<object>();
function runIntercepted<T>(work: () => Promise<T>): Promise<T> {
  if (interceptStore.getStore()) return work();
  return base.$transaction((tx) => interceptStore.run(tx, work));
}
export function intercept<T>(next: () => Promise<T>): Promise<T> {
  return base.$transaction((tx) => interceptStore.run(tx, next), { isolationLevel: 'ReadCommitted' });
}

/** The modeled shape on a store this module exports, which an importer enters. */
export const exportedStore = new AsyncLocalStorage<object>();
function runExported<T>(work: () => Promise<T>): Promise<T> {
  if (exportedStore.getStore()) return work();
  return base.$transaction((tx) => exportedStore.run(tx, work));
}

/** The modeled shape on a store another module exports, which a third enters. */
function runImportedStore<T>(work: () => Promise<T>): Promise<T> {
  if (sharedStore.getStore()) return work();
  return base.$transaction((tx) => sharedStore.run(tx, work));
}

/** The modeled shape on a class named AsyncLocalStorage from another package. */
const acmeStore = new AcmeStorage<object>();
function runAcme<T>(work: () => Promise<T>): Promise<T> {
  if (acmeStore.getStore()) return work();
  return base.$transaction((tx) => acmeStore.run(tx, work));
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

  @Post(':id/option-work')
  option_work(@Param('id') id: string) {
    return runOptionWork(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/intercepted')
  intercepted(@Param('id') id: string) {
    return runIntercepted(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/imported-store')
  imported_store(@Param('id') id: string) {
    return runImportedStore(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/acme')
  acme(@Param('id') id: string) {
    return runAcme(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/exported')
  exported(@Param('id') id: string) {
    return runExported(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  /** An abstract method of the client's subclass: its body is elsewhere. */
  @Post(':id/abstract')
  async abstractCall(@Param('id') id: string) {
    await this.db.archive(id); // uncovered: any
  }

  /** The ambient client handed to a package. */
  @Post(':id/archive')
  async archive(@Param('id') id: string) {
    await archiveOrder(this.db, id); // uncovered: any
  }
}
