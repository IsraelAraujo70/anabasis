import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { AFTER } from './lookup-alias.js';
import { BY_CHANNEL } from './lookup-eval-table.js';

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

const BY_SPEED: Record<string, OrderStatus> = { rush: OrderStatus.PAID, slow: OrderStatus.SHIPPED };

const BY_SIZE: Record<string, { then: OrderStatus }> = { small: { then: OrderStatus.PAID }, large: { then: OrderStatus.SHIPPED } };

/** An array `valueOf` hands out, and the alias changes. */
const LAST_STEPS: OrderStatus[] = [OrderStatus.PAID, OrderStatus.SHIPPED];

/** A table whose property a getter defined later replaces. */
const BY_REGION: Record<string, OrderStatus> = { north: OrderStatus.PAID, south: OrderStatus.SHIPPED };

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
    if (plan === undefined) return;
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

  /** A missing key may be `undefined`, which takes the parameter's default. */
  @Post(':id/speed')
  async speed(@Param('id') id: string, @Body() body: { speed: string }) {
    await this.move(id, BY_SPEED[body.speed]);
  }

  private move(id: string, status: OrderStatus = OrderStatus.CANCELLED) {
    return this.prisma.order.update({ where: { id }, data: { status } }); // uncovered: any
  }

  /** `break outer` leaves the outer loop, not the inner one. */
  @Post(':id/sweep')
  async sweep(@Param('id') id: string, @Body() body: { stop: boolean }) {
    outer: for (const first of [OrderStatus.PAID]) {
      for (const _second of [OrderStatus.SHIPPED]) {
        if (body.stop) break outer; // expect: {"op": "if", "cond": "opaque", "then": [{"op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "PAID", "on_no_match": "throw", "at": "src/orders/lookup-tables.controller.ts:146:13"}]}
      }
      await this.prisma.order.update({ where: { id }, data: { status: first } });
    }
  }

  /** A plain `break` inside a labeled block leaves the loop, not the block. */
  @Post(':id/plain')
  async plain(@Param('id') id: string, @Body() body: { stop: boolean }) {
    for (const status of [OrderStatus.PAID]) {
      guard: {
        if (body.stop) break; // expect: {"op": "if", "cond": "opaque", "then": [{"op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "PAID", "on_no_match": "throw", "at": "src/orders/lookup-tables.controller.ts:157:13"}]}
      }
      await this.prisma.order.update({ where: { id }, data: { status } });
    }
  }

  /** `continue a` reaches a loop with two labels. */
  @Post(':id/both')
  async both(@Param('id') id: string, @Body() body: { skip: boolean }) {
    a: b: for (const status of [OrderStatus.PAID]) {
      if (body.skip) continue a; // expect: {"op": "if", "cond": "opaque", "then": [{"op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "PAID", "on_no_match": "throw", "at": "src/orders/lookup-tables.controller.ts:166:13"}]}
      await this.prisma.order.update({ where: { id }, data: { status } });
    }
  }

  /** Destructuring a missing key's `undefined` throws before the write. */
  @Post(':id/limit')
  async limit(@Param('id') id: string, @Body() body: { size: string }) {
    const { then } = BY_SIZE[body.size]; // expect: {"op": "if", "cond": "opaque", "then": [{"op": "throw", "at": "src/orders/lookup-tables.controller.ts:173:11"}]}
    await this.prisma.order.update({ where: { id }, data: { status: then } }); // uncovered: any
  }

  /** A default runs when the argument may be `undefined`, an input included. */
  @Post(':id/touch')
  async touch(@Param('id') id: string, @Body() body: { note?: string }) {
    await this.note(id, body.note);
  }

  private async note(id: string, note = this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } })) { // uncovered: any
    return note;
  }

  /** `valueOf()` returns the array itself. */
  @Post('grow')
  grow() {
    LAST_STEPS.valueOf().push(OrderStatus.CANCELLED);
  }

  @Post(':id/walk-last')
  async walkLast(@Param('id') id: string) {
    for (const status of LAST_STEPS) {
      await this.prisma.order.update({ where: { id }, data: { status } }); // uncovered: any
    }
  }

  /** A getter replaces a property without assigning it. */
  @Post('reroute')
  reroute() {
    BY_REGION.__defineGetter__('north', () => OrderStatus.CANCELLED);
  }

  @Post(':id/region')
  async region(@Param('id') id: string, @Body() body: { region: string }) {
    await this.prisma.order.update({ where: { id }, data: { status: BY_REGION[body.region] } }); // uncovered: any
  }

  /** Another module that imports `BY_CHANNEL` calls `eval`. */
  @Post(':id/channel')
  async channel(@Param('id') id: string, @Body() body: { channel: string }) {
    await this.prisma.order.update({ where: { id }, data: { status: BY_CHANNEL[body.channel] } }); // uncovered: any
  }
}
