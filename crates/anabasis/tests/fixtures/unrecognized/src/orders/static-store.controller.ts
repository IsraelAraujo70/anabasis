import { Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { AmbientDb } from './ambient.controller.js';
import {
  AsyncHelperContext,
  BaseContext,
  DecoratedContext,
  DefaultedContext,
  MergedContext,
  RestCtorContext,
  GoodContext,
  LeakyContext,
  NamespacedContext,
  SwappedContext,
} from './tx-context/index.js';
import { ExternalContext } from './tx-context/external.js';
import { ShadowedContext } from './tx-context/shadowed.js';

const base = new PrismaClient();

function runStaticGood<T>(work: () => Promise<T>): Promise<T> {
  if (GoodContext.current()) return work();
  return base.$transaction((tx) => GoodContext.storage.run(tx, work));
}

function runLeaky<T>(work: () => Promise<T>): Promise<T> {
  if (LeakyContext.current()) return work();
  return base.$transaction((tx) => LeakyContext.storage.run(tx, work));
}

function runSubclassed<T>(work: () => Promise<T>): Promise<T> {
  if (BaseContext.current()) return work();
  return base.$transaction((tx) => BaseContext.storage.run(tx, work));
}

function runSwappedField<T>(work: () => Promise<T>): Promise<T> {
  if (SwappedContext.current()) return work();
  return base.$transaction((tx) => SwappedContext.storage.run(tx, work));
}

function runAsyncHelper<T>(work: () => Promise<T>): Promise<T> {
  if (AsyncHelperContext.current()) return work();
  return base.$transaction((tx) => AsyncHelperContext.storage.run(tx, work));
}

function runNamespaced<T>(work: () => Promise<T>): Promise<T> {
  if (NamespacedContext.current()) return work();
  return base.$transaction((tx) => NamespacedContext.storage.run(tx, work));
}

function runDecorated<T>(work: () => Promise<T>): Promise<T> {
  if (DecoratedContext.current()) return work();
  return base.$transaction((tx) => DecoratedContext.storage.run(tx, work));
}

function runMerged<T>(work: () => Promise<T>): Promise<T> {
  if (MergedContext.current()) return work();
  return base.$transaction((tx) => MergedContext.storage.run(tx, work));
}

function runDefaulted<T>(work: () => Promise<T>): Promise<T> {
  if (DefaultedContext.current()) return work();
  return base.$transaction((tx) => DefaultedContext.storage.run(tx, work));
}

function runRestCtor<T>(work: () => Promise<T>): Promise<T> {
  if (RestCtorContext.current()) return work();
  return base.$transaction((tx) => RestCtorContext.storage.run(tx, work));
}

function runShadowed<T>(work: () => Promise<T>): Promise<T> {
  if (ShadowedContext.current()) return work();
  return base.$transaction((tx) => ShadowedContext.storage.run(tx, work));
}

function runExternal<T>(work: () => Promise<T>): Promise<T> {
  if (ExternalContext.current()) return work();
  return base.$transaction((tx) => ExternalContext.storage.run(tx, work));
}

/** Ambient wrappers whose store is a static field of a helper class (#121). */
@Controller('static-store')
export class StaticStoreController {
  constructor(private readonly db: AmbientDb) {}

  @Post(':id/good')
  good(@Param('id') id: string) {
    return runStaticGood(async () => {
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // expect: {"op": "write", "to": "SHIPPED"}
    });
  }

  @Post(':id/leaky')
  leaky(@Param('id') id: string) {
    return runLeaky(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/subclassed')
  subclassed(@Param('id') id: string) {
    return runSubclassed(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/swapped-field')
  swappedField(@Param('id') id: string) {
    return runSwappedField(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/async-helper')
  asyncHelper(@Param('id') id: string) {
    return runAsyncHelper(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/namespaced')
  namespaced(@Param('id') id: string) {
    return runNamespaced(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/decorated')
  decorated(@Param('id') id: string) {
    return runDecorated(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/merged')
  merged(@Param('id') id: string) {
    return runMerged(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/defaulted')
  defaulted(@Param('id') id: string) {
    return runDefaulted(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/rest-ctor')
  restCtor(@Param('id') id: string) {
    return runRestCtor(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/shadowed')
  shadowed(@Param('id') id: string) {
    return runShadowed(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post(':id/external')
  external(@Param('id') id: string) {
    return runExternal(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }
}
