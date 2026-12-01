import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { AFTER } from './lookup-alias.js';

/** A table someone changes in memory: its values are not what it was built with. */
const ON_SIGNAL: Record<string, OrderStatus> = { settle: OrderStatus.PAID, drop: OrderStatus.CANCELLED };
ON_SIGNAL.drop = OrderStatus.DELIVERED;

/**
 * A table whose arrays are handed out through an alias that changes them. It
 * covers every status, so a lookup by a status read has no missing key.
 */
const NEXT_OF: Record<OrderStatus, OrderStatus[]> = {
  PENDING: [OrderStatus.PAID],
  PAID: [OrderStatus.SHIPPED],
  SHIPPED: [OrderStatus.DELIVERED],
  DELIVERED: [OrderStatus.DELIVERED],
  CANCELLED: [OrderStatus.CANCELLED],
};

/** A table whose arrays a callback receives and changes. */
const LATER: Record<OrderStatus, OrderStatus[]> = {
  PENDING: [OrderStatus.PAID],
  PAID: [OrderStatus.SHIPPED],
  SHIPPED: [OrderStatus.DELIVERED],
  DELIVERED: [OrderStatus.DELIVERED],
  CANCELLED: [OrderStatus.CANCELLED],
};

/** Keyed by a field a `select` may leave out. */
const BY_PRIORITY: Record<string, OrderStatus> = { LOW: OrderStatus.PAID, HIGH: OrderStatus.PAID };

/** Keyed by an input, which may be `constructor` as well as a missing key. */
const PLAN: Record<string, { status: OrderStatus }> = {
  pay: { status: OrderStatus.PAID },
  ship: { status: OrderStatus.SHIPPED },
};

const SETTLE: Record<string, OrderStatus> = { cash: OrderStatus.PAID, card: OrderStatus.PAID };

/** Constant lookup tables (#44) the extractor must not trust. */
@Controller('lookup-tables')
export class LookupTablesController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/signal')
  async signal(@Param('id') id: string, @Body() body: { signal: string }) {
    await this.prisma.order.update({ where: { id }, data: { status: ON_SIGNAL[body.signal] } }); // uncovered: any
  }

  /** Changes the table through an alias, and writes nothing. */
  @Post('bend')
  bend(@Body() body: { from: OrderStatus }) {
    const next = NEXT_OF[body.from];
    next.unshift(OrderStatus.PENDING);
  }

  @Post(':id/first')
  async first(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    await this.prisma.order.update({ where: { id }, data: { status: NEXT_OF[order.status][0] } }); // uncovered: any
  }

  /** `AFTER.PENDING` is changed by another module through an exported alias. */
  @Post(':id/after')
  async after(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    await this.prisma.order.update({ where: { id }, data: { status: AFTER[order.status][0] } }); // uncovered: any
  }

  /** `forEach` hands the array itself to its callback. */
  @Post('stretch')
  stretch() {
    LATER.PAID.forEach((_s, _i, all) => all.unshift(OrderStatus.CANCELLED));
  }

  @Post(':id/later')
  async later(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    await this.prisma.order.update({ where: { id }, data: { status: LATER[order.status][0] } }); // uncovered: any
  }

  /** The read leaves `priority` out; a cast lets the code index with `undefined`. */
  @Post(':id/priority')
  async priority(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id }, select: { id: true } });
    const status = BY_PRIORITY[(order as { priority: string }).priority] ?? OrderStatus.CANCELLED;
    await this.prisma.order.update({ where: { id }, data: { status } }); // uncovered: any
  }

  /** `PLAN['constructor']` is a function, not `undefined`: its `status` is. */
  @Post(':id/plan')
  async plan(@Param('id') id: string, @Body() body: { step: string }) {
    const plan = PLAN[body.step];
    if (plan === undefined) throw new Error('unknown step');
    await this.prisma.order.update({ where: { id }, data: { status: plan.status } }); // uncovered: any
  }

  /** A `var` outlives the block that split on the key. */
  @Post(':id/settle')
  async settle(@Param('id') id: string, @Body() body: { how: string }) {
    if (id) {
      var status = SETTLE[body.how];
    }
    await this.prisma.order.update({ where: { id }, data: { status } }); // uncovered: any
  }

  /** A `break` may end the loop after its first element. */
  @Post(':id/walk')
  async walk(@Param('id') id: string, @Body() body: { stop: boolean }) {
    for (const status of [OrderStatus.PAID, OrderStatus.SHIPPED]) { // expect: {"op": "if", "cond": "opaque"}
      await this.prisma.order.update({ where: { id }, data: { status } });
      if (body.stop) break;
    }
  }
}
