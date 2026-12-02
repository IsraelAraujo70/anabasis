import { Body, Controller, Param, Post } from '@nestjs/common';
import { OnEvent } from '@nestjs/event-emitter';
import { Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { OrdersService } from './orders.service.js';

const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** Patterns from the second review round. */
@Controller('round-two')
export class RoundTwoController {
  static allowed: OrderStatus[] = [OrderStatus.PAID];

  constructor(
    private readonly prisma: PrismaService,
    private readonly orders: OrdersService,
  ) {}

  /** `race` settles before the write finishes. */
  @Post(':id/race')
  async race(@Param('id') id: string) {
    await Promise.race([this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }), delay(10)]); // uncovered: any
  }

  /** A helper inside `Promise.all` starts a write it does not await. */
  @Post(':id/fire')
  async fire(@Param('id') id: string) {
    await Promise.all([this.fireAndForget(id)]);
  }

  /** A finally that returns discards the guard's throw. */
  @Post(':id/finally')
  async withFinally(@Param('id') id: string, @Body() body: { force: boolean }) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    this.checkPaidFinally(order, body.force);
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** A delegate picked by index, by destructuring, by assignment; a closure under a spread. */
  @Post(':id/picked')
  async picked(@Param('id') id: string, @Body() body: { flag: boolean; extra: object }) {
    const d = (body.flag ? [this.prisma.order] : [this.prisma.customer])[0];
    await d.update({ where: { id }, data: { status: OrderStatus.PAID } }); // uncovered: any
    const [e] = body.flag ? [this.prisma.order] : [this.prisma.customer];
    await e.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // uncovered: any
    let repo;
    ({ repo } = { repo: this.prisma.order });
    await repo.update({ where: { id }, data: { status: OrderStatus.DELIVERED } }); // uncovered: any
    const h = { cancel: () => this.orders.setStatus(id, OrderStatus.CANCELLED), ...body.extra };
    await h.cancel(); // uncovered: any
  }

  /** Query arguments the extractor cannot see may leave the status out. */
  @Post(':id/opaque-query')
  async opaqueQuery(@Param('id') id: string, @Body() body: { q: object }) {
    const order = await this.prisma.order.findUniqueOrThrow(body.q as never);
    if (order.status === OrderStatus.CANCELLED) throw new Error('cancelled'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** A fragment picked at run time. */
  @Post(':id/fragment')
  fragment(@Param('id') id: string, @Body() body: { alt: boolean }) {
    const table = body.alt ? Prisma.raw('"Order"') : Prisma.raw('"Customer"');
    return this.prisma.$executeRaw`UPDATE ${table} SET status = 'CANCELLED' WHERE id = ${id}`; // uncovered: any
  }

  /** A shared static list that grows. */
  @Post(':id/static-list')
  async staticList(@Param('id') id: string) {
    RoundTwoController.allowed.push(OrderStatus.CANCELLED);
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (!RoundTwoController.allowed.includes(order.status)) throw new Error('no'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** A getter that returns a delegate. */
  @Post(':id/getter')
  async getter(@Param('id') id: string) {
    await this.repoOf.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // expect: {"op": "write", "to": "SHIPPED"}
  }

  /**
   * The try holds a provider call and a database write: the catch may run
   * before the write or after it (#99).
   */
  @Post(':id/notify')
  async notify(@Param('id') id: string) {
    try {
      await fetch(`https://carrier.invalid/orders/${id}`, { method: 'POST' });
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // expect: {"op": "write", "to": "SHIPPED"}
    } catch { // expect: {"op": "if", "cond": "opaque"}
      await this.prisma.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });
    }
  }

  /**
   * A dependency of the client's subclass, called through one of its methods.
   * The method is followed: the `this` another class of the project hands to
   * a call is an instance of that class, never the client.
   */
  @Post(':id/relay')
  async relay(@Param('id') id: string) {
    await this.prisma.relay(id);
  }

  /** A `var` in the catch outlives it, unset when the try does not throw. */
  @Post(':id/catch-var')
  async catchVar(@Param('id') id: string) {
    try { // uncovered: any
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } });
    } catch {
      var failed = true;
    }
    if (!failed) await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** A method two subclasses of the client declare (#98): which one runs is not known. */
  @Post(':id/touch')
  async touch(@Param('id') id: string) {
    await this.prisma.touch(id); // uncovered: any
  }

  /**
   * A try with no database statement: the catch is one more path (#37). The
   * guard in the try may throw into the catch, so it guards nothing, and the
   * catch may see `next` as it was before the try.
   */
  @Post(':id/provider')
  async provider(@Param('id') id: string, @Body() body: { force: boolean }) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    let next: OrderStatus = OrderStatus.CANCELLED;
    try {
      await fetch(`https://carrier.invalid/orders/${id}`, { method: 'POST' });
      if (order.status !== OrderStatus.PAID && !body.force) throw new Error('not paid'); // expect: none
      next = OrderStatus.SHIPPED;
    } catch { // expect: {"op": "if", "cond": "opaque"}
      await this.prisma.order.update({ where: { id }, data: { status: next } }); // uncovered: any
    }
  }

  /** A try that returns: the catch is taken before the return, and what follows the try runs after it (#99). */
  @Post(':id/early')
  async early(@Param('id') id: string) {
    try {
      await fetch(`https://carrier.invalid/orders/${id}`, { method: 'POST' });
      return;
    } catch { // expect: {"op": "if", "cond": "opaque"}
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    }
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** A `var` in the try outlives it, unset when the call throws first. */
  @Post(':id/hoisted')
  async hoisted(@Param('id') id: string, @Body() body: { raw: string }) {
    try { // uncovered: any
      JSON.parse(body.raw);
      var next = OrderStatus.SHIPPED;
    } catch {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    }
    await this.prisma.order.update({ where: { id }, data: { status: next ?? OrderStatus.PAID } }); // uncovered: any
  }

  /** A default in the catch parameter writes when the catch runs. */
  @Post(':id/catch-default')
  async catchDefault(@Param('id') id: string, @Body() body: { raw: string }) {
    try { // uncovered: any
      JSON.parse(body.raw);
    } catch ({ code = this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }) }) {
      return code;
    }
  }

  /** A decorated field holding a handler. */
  @OnEvent('order.cancel')
  handle = async (id: string) => this.orders.setStatus(id, OrderStatus.CANCELLED); // uncovered: only

  private get repoOf() {
    return this.prisma.order;
  }

  private async fireAndForget(id: string) {
    this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  private checkPaidFinally(order: { status: OrderStatus }, force: boolean) {
    try {
      if (order.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: none
    } finally {
      if (force) return;
    }
  }
}
