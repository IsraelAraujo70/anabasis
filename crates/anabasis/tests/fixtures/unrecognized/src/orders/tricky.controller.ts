import { Body, Controller, Param, Post } from '@nestjs/common';
import { Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { OrdersService } from './orders.service.js';

/**
 * Code where a careless extractor would model fewer behaviours than the code
 * has. An `expect` marker says what the operation at its line must contain.
 */
@Controller('tricky')
export class TrickyController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly orders: OrdersService,
  ) {}

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.orders.setStatus(id, 'PAID');
  }

  /** A status written into the data object after it was built. */
  @Post(':id/mutated-data')
  async mutatedData(@Param('id') id: string) {
    const data: Record<string, unknown> = { note: 'late' };
    data.status = OrderStatus.SHIPPED;
    await this.prisma.order.update({ where: { id }, data }); // uncovered: any
  }

  /** The list of allowed statuses grows before the test. */
  @Post(':id/grown-list')
  async grownList(@Param('id') id: string) {
    const allowed: OrderStatus[] = [OrderStatus.PAID];
    allowed.push(OrderStatus.CANCELLED);
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (!allowed.includes(order.status)) throw new Error('not allowed'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** The status filter is removed at run time. */
  @Post(':id/dropped-filter')
  async droppedFilter(@Param('id') id: string, @Body() body: { force: boolean }) {
    const where: { id: string; status?: OrderStatus } = { id, status: OrderStatus.PAID };
    if (body.force) delete where.status;
    await this.prisma.order.updateMany({ where, data: { status: OrderStatus.SHIPPED } }); // expect: {"where": "any"}
  }

  /** The catch may swallow the guard's throw. */
  @Post(':id/forced')
  async forced(@Param('id') id: string, @Body() body: { force: boolean }) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    this.checkPaid(order, body.force);
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** The guard reads one of two rows. */
  @Post(':id/fallback')
  async fallback(@Param('id') id: string, @Body() body: { customerId: string; fallbackId: string }) {
    const primary = await this.prisma.order.findFirst({ where: { id, customerId: body.customerId } });
    const ref = primary ?? (await this.prisma.order.findUniqueOrThrow({ where: { id: body.fallbackId } }));
    if (ref.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** Prisma returns null, never undefined: this guard never fires. */
  @Post(':id/undefined')
  async neverUndefined(@Param('id') id: string) {
    const order = await this.prisma.order.findFirst({ where: { id, status: OrderStatus.PAID } });
    if (order === undefined) throw new Error('missing'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** A later `in` overrides the spread one. */
  @Post(':id/override')
  override(@Param('id') id: string) {
    const base = { in: [OrderStatus.PAID] };
    return this.prisma.order.updateMany({ where: { id, status: { ...base, in: [OrderStatus.PENDING, OrderStatus.PAID] } }, data: { status: OrderStatus.SHIPPED } }); // expect: {"where": {"in": ["PENDING", "PAID"]}}
  }

  /** A negated filter with a part the extractor cannot evaluate. */
  @Post(':id/negated')
  negated(@Param('id') id: string, @Body() body: { excluded: OrderStatus }) {
    return this.prisma.order.updateMany({ where: { id, status: { not: { in: [OrderStatus.PAID], equals: body.excluded } } }, data: { status: OrderStatus.CANCELLED } }); // expect: {"where": "any"}
  }

  /** The same delegate either way, and two different ones. */
  @Post(':id/aliased')
  async aliased(@Param('id') id: string, @Body() body: { useTx: boolean }) {
    const same = body.useTx ? this.prisma.order : this.prisma.order;
    await same.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // expect: {"op": "write", "to": "CANCELLED"}
    const either = body.useTx ? this.prisma.order : this.prisma.customer;
    await either.update({ where: { id }, data: { status: OrderStatus.DELIVERED } }); // uncovered: any
  }

  /** An inner transaction commits on its own connection. */
  @Post(':id/nested')
  nested(@Param('id') id: string, @Body() body: { abort: boolean }) {
    return this.prisma.$transaction(async () => {
      await this.prisma.$transaction(async (inner) => { // uncovered: any
        await inner.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
      });
      if (body.abort) throw new Error('rollback the outer one only');
    });
  }

  /** A CTE that locks and updates. */
  @Post(':id/cte')
  cte(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$executeRaw`WITH _ AS (SELECT pg_advisory_xact_lock(hashtext(${id}))) UPDATE "Order" SET status = 'CANCELLED' WHERE id = ${id}`; // uncovered: any
    });
  }

  /** A table name spliced in from a variable. */
  @Post(':id/spliced')
  spliced(@Param('id') id: string) {
    const table = Prisma.raw('"Order"');
    return this.prisma.$executeRaw`UPDATE ${table} SET status = 'CANCELLED' WHERE id = ${id}`; // uncovered: any
  }

  /** A row lock outside any transaction holds nothing. */
  @Post(':id/autocommit-lock')
  async autocommitLock(@Param('id') id: string) {
    await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`; // uncovered: only
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** The lock is on one row, the write on another. */
  @Post('move')
  move(@Body() body: { fromId: string; toId: string }) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext('order:' || ${body.fromId}))`; // expect: {"key": {"fn": "hashtext", "parts": ["order:", {"row": "Order", "field": "id", "value": "body.fromId"}]}}
      const from = await tx.order.findUniqueOrThrow({ where: { id: body.fromId } });
      if (from.status !== OrderStatus.PAID) throw new Error('not paid');
      await tx.order.update({ where: { id: body.toId }, data: { status: OrderStatus.SHIPPED } }); // expect: {"row": {"id": "body.toId"}}
    });
  }

  /** Relation input from the body. */
  @Post('customers/:id/orders')
  replaceOrders(@Param('id') id: string, @Body() body: { orders: unknown }) {
    return this.prisma.customer.update({ where: { id }, data: { orders: body.orders as never } }); // uncovered: any
  }

  /** Two hops: tenant, customer, orders. */
  @Post('tenants/:id/cancel')
  cancelTenant(@Param('id') id: string, @Body() body: { customerId: string }) {
    return this.prisma.tenant.update({ // uncovered: any
      where: { id },
      data: { customers: { update: { where: { id: body.customerId }, data: { orders: { updateMany: { where: {}, data: { status: OrderStatus.CANCELLED } } } } } } },
    });
  }

  /** A promise kept and awaited after another statement. */
  @Post(':id/later')
  async later(@Param('id') id: string) {
    const cancelling = this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    await cancelling;
    if (order.status === OrderStatus.PAID) {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    }
  }

  private checkPaid(order: { status: OrderStatus }, force: boolean) {
    try {
      if (order.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: none
    } catch (err) {
      if (force) return;
      throw err;
    }
  }
}
