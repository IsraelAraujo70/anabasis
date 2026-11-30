import { Body, Controller, Param, Post } from '@nestjs/common';
import { DEFAULTS } from './defaults.js';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

const seen: object[] = [];

/** A "mapper" that changes what it is handed. */
function promote(view: { status: OrderStatus }): { status: OrderStatus } {
  view.status = OrderStatus.PAID;
  return view;
}

/** A predicate that keeps what it is handed. */
function remember(view: { status: OrderStatus }): boolean {
  seen.push(view);
  return true;
}

@Controller('memory')
export class MemoryController {
  constructor(private readonly prisma: PrismaService) {}

  /** A status written into the data object after it was built. */
  @Post(':id/mutated-data')
  async mutatedData(@Param('id') id: string) {
    const data: Record<string, unknown> = { note: 'late' };
    data.status = OrderStatus.SHIPPED;
    await this.prisma.order.update({ where: { id }, data }); // uncovered: any
  }

  /** The status filter is removed at run time. */
  @Post(':id/dropped-filter')
  async droppedFilter(@Param('id') id: string, @Body() body: { force: boolean }) {
    const where: { id: string; status?: OrderStatus } = { id, status: OrderStatus.PAID };
    if (body.force) delete where.status;
    await this.prisma.order.updateMany({ where, data: { status: OrderStatus.SHIPPED } }); // expect: {"where": "any"}
  }

  /** Written through a shallow copy. */
  @Post(':id/copy')
  async copy(@Param('id') id: string) {
    const box = { data: { note: 'x' } as Record<string, unknown> };
    const copy = { ...box };
    copy.data.status = OrderStatus.SHIPPED;
    await this.prisma.order.update({ where: { id }, data: box.data }); // uncovered: any
  }

  /** Written through a loop variable and through `at`. */
  @Post(':id/elements')
  async elements(@Param('id') id: string) {
    const items: Record<string, unknown>[] = [{ note: 'a' }];
    for (const item of items) item.status = OrderStatus.SHIPPED;
    await this.prisma.order.update({ where: { id }, data: items[0] }); // uncovered: any
    const list: Record<string, unknown>[] = [{ note: 'b' }];
    list.at(0)!.status = OrderStatus.CANCELLED;
    await this.prisma.order.update({ where: { id }, data: list[0] }); // uncovered: any
  }

  /** An exported object changed here, declared in another module. */
  @Post(':id/defaults')
  async defaults(@Param('id') id: string) {
    DEFAULTS.status = OrderStatus.SHIPPED;
    await this.prisma.order.update({ where: { id }, data: DEFAULTS }); // uncovered: any
  }

  /** A read overwritten in memory before the test. */
  @Post(':id/assigned')
  async assigned(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    Object.assign(order, { status: OrderStatus.PAID });
    if (order.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    const other = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    const alias = other;
    alias.status = OrderStatus.PAID;
    if (other.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  /** The request's id changes between the read and the write. */
  @Post('rebind')
  async rebind(@Body() body: { orderId: string; otherId: string }) {
    await this.prisma.order.findUniqueOrThrow({ where: { id: body.orderId } });
    body.orderId = body.otherId;
    await this.prisma.order.update({ where: { id: body.orderId }, data: { status: OrderStatus.SHIPPED } }); // expect: {"row": {"id": "?"}}
  }

  /** #36: a mapped object handed to project code that changes or keeps it. */
  @Post(':id/handed-on')
  async handedOn(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    const view = { status: order.status };
    promote(view);
    if (view.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    const kept = { status: order.status };
    remember(kept);
    if (kept.status !== OrderStatus.PAID) throw new Error('not paid'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }
}
