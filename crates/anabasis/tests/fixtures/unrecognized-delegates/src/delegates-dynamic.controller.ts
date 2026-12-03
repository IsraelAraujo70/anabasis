import { AsyncLocalStorage } from 'node:async_hooks';
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';
import * as barrel from './barrel.js';
import { handlers, holder } from './shared.js';

const assign = Object.assign;
const globalBox: Record<string, unknown> = Object.create(null);

export abstract class AmbientDb extends PrismaClient {}

const base = new PrismaClient();
const ctxStore = new AsyncLocalStorage<{ client: PrismaClient; afterCommit: Array<() => Promise<unknown>> }>();

async function runCtxTx<T>(work: () => Promise<T>): Promise<T> {
  if (ctxStore.getStore()) return work();
  const afterCommit: Array<() => Promise<unknown>> = [];
  const result = await base.$transaction((client) => ctxStore.run({ client, afterCommit }, work));
  for (const hook of afterCommit) await hook();
  return result;
}

class BaseHolder {
  d?: PrismaService['order'];
}

class SubHolder extends BaseHolder {}

/**
 * Dynamic-property / `Object.assign(this, ...)` / `Object.defineProperty` /
 * `Reflect.set` / subclass field taint scenarios (#73). Kept in its own
 * fixture because `Object.assign(this, ...)` in a method marks `writes.dynamic`
 * project-wide.
 */
@Controller('delegates-dynamic')
export class DelegatesDynamicController {
  private assignedDel?: PrismaService['order'];
  private definedDel?: PrismaService['order'];
  private reflectedDel?: PrismaService['order'];
  private hidden?: PrismaService['order'];

  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/assign-this-write')
  assignThisWrite() {
    Object.assign(this, { assignedDel: this.prisma.order }); // uncovered: any
  }

  @Post(':id/assign-this-read')
  async assignThisRead(@Param('id') id: string) {
    await this.assignedDel!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/define-prop-write')
  definePropWrite() {
    Object.defineProperty(this, 'definedDel', { value: this.prisma.order }); // uncovered: any
  }

  @Post(':id/define-prop-read')
  async definePropRead(@Param('id') id: string) {
    await this.definedDel!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/reflect-set-write')
  reflectSetWrite() {
    Reflect.set(this, 'reflectedDel', this.prisma.order); // uncovered: any
  }

  @Post(':id/reflect-set-read')
  async reflectSetRead(@Param('id') id: string) {
    await this.reflectedDel!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/subclass-field-write')
  subclassFieldWrite() {
    const sub = new SubHolder();
    sub.d = this.prisma.order;
  }

  @Post(':id/base-field-read')
  async baseFieldRead(@Param('id') id: string) {
    const base = new BaseHolder();
    await base.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** Escaped ambient transaction context read after `runCtxTx` returns (#73 R1 #3). */
  @Post(':id/escaped-ambient-ctx')
  async escapedAmbientCtx(@Param('id') id: string) {
    const ctx = await runCtxTx(async () => ctxStore.getStore()!); // uncovered: any
    await ctx.client.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** Aliased `Object.assign` mutating `this` (#73 R2 #2b). */
  @Post(':id/alias-assign-write')
  aliasAssignWrite() {
    assign(this, { hidden: this.prisma.order }); // uncovered: any
  }

  @Post(':id/alias-assign-read')
  async aliasAssignRead(@Param('id') id: string) {
    await this.hidden!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** `Object.defineProperty` getter defined in one route and read in another (#73 R2 #6d). */
  @Post(':id/define-getter')
  defineGetter(@Param('id') id: string) {
    const prisma = this.prisma;
    Object.defineProperty(globalBox, 'trigger', { // uncovered: any
      get() {
        return prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
      },
    });
  }

  @Post(':id/read-defined-getter')
  async readDefinedGetter() {
    await globalBox.trigger; // uncovered: any
  }

  /** Barrel namespace write + dynamic read & `for...of` read (#73 R2 #8). */
  @Post(':id/barrel-write')
  barrelWrite() {
    barrel.holder.d = this.prisma.order;
    barrel.handlers[0] = this.prisma.order;
  }

  @Post(':id/barrel-dyn-read')
  async barrelDynRead(@Param('key') key: string, @Param('id') id: string) {
    const d = holder[key]; // uncovered: any
    await d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/barrel-for-of-read')
  async barrelForOfRead(@Param('id') id: string) {
    for (const d of handlers) {
      await d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    }
  }
}

/** Separate controller so `assign(this, ...)` above does not mask `void` summary tracking (#73 R2 #5). */
@Controller('void-stash')
export class VoidStashController {
  constructor(private readonly prisma: PrismaService) {}

  private stashOnArg(box: { d?: PrismaService['order'] }) {
    box.d = this.prisma.order;
  }

  @Post(':id/void-param-stash')
  async voidParamStash(@Param('id') id: string, @Body() req: { d?: PrismaService['order'] }) {
    void this.stashOnArg(req); // uncovered: any
    await req.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }
}
