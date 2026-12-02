import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

/** Moves an order on by writing the field it is called on. */
function retarget(this: { aimed: OrderStatus }) {
  this.aimed = OrderStatus.DELIVERED;
}

/** Code the extractor cannot read, which may change what it is handed. */
declare function advance(body: object): void;

/**
 * An input narrowed by a `case` or a `===` (#123) is known only inside the
 * branch where the test holds. Each handler names its own input property:
 * a property written anywhere is never trusted, whichever object it is on.
 */
@Controller('narrowing')
export class NarrowingController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/wanted')
  async wanted(@Param('id') id: string, @Body() body: { wanted: OrderStatus }) {
    switch (body.wanted) {
      case OrderStatus.PAID:
        await this.prisma.order.update({ where: { id }, data: { status: body.wanted } }); // expect: {"op": "write", "to": "PAID"}
        break;
      default:
        await this.prisma.order.update({ where: { id }, data: { status: body.wanted } }); // uncovered: any
    }
    await this.prisma.order.update({ where: { id }, data: { status: body.wanted } }); // uncovered: any
  }

  @Post(':id/target')
  async target(@Param('id') id: string, @Body() body: { target: OrderStatus }) {
    if (body.target !== OrderStatus.SHIPPED) {
      await this.prisma.order.update({ where: { id }, data: { status: body.target } }); // uncovered: any
    } else {
      await this.prisma.order.update({ where: { id }, data: { status: body.target } }); // expect: {"op": "write", "to": "SHIPPED"}
    }
  }

  /** Loose equality is no narrowing. */
  @Post(':id/aim')
  async aim(@Param('id') id: string, @Body() body: { aim: OrderStatus }) {
    if (body.aim == OrderStatus.PAID) {
      await this.prisma.order.update({ where: { id }, data: { status: body.aim } }); // uncovered: any
    }
  }

  /** The branch changes the input it was narrowed on. */
  @Post(':id/goal')
  async goal(@Param('id') id: string, @Body() body: { goal: OrderStatus }) {
    if (body.goal === OrderStatus.PAID) {
      body.goal = OrderStatus.CANCELLED;
      await this.prisma.order.update({ where: { id }, data: { status: body.goal } }); // uncovered: any
    }
  }

  /** A copy with a default is narrowed; the input it came from is not. */
  @Post(':id/defaulted')
  async defaulted(@Param('id') id: string, @Body() body: { defaulted?: OrderStatus }) {
    const { defaulted = OrderStatus.PAID } = body;
    if (defaulted === OrderStatus.PAID) {
      await this.prisma.order.update({ where: { id }, data: { status: defaulted } }); // expect: {"op": "write", "to": "PAID"}
      await this.prisma.order.update({ where: { id }, data: { status: body.defaulted } }); // uncovered: any
    }
  }

  /** A row found by the input is not the input: it may be missing. */
  @Post(':ref/legacy')
  async legacy(@Param('ref') ref: string) {
    const found = await this.prisma.order.findUnique({ where: { id: ref } });
    if (ref === 'legacy') {
      if (found?.id === undefined) {
        await this.prisma.order.updateMany({ where: { status: OrderStatus.CANCELLED }, data: { status: OrderStatus.PENDING } }); // expect: {"op": "write", "to": "PENDING"}
      }
    }
  }

  /** A property written through `this` is not trusted. */
  @Post(':id/aimed')
  async aimed(@Param('id') id: string, @Body() body: { aimed: OrderStatus }) {
    if (body.aimed === OrderStatus.PAID) {
      retarget.call(body);
      await this.prisma.order.update({ where: { id }, data: { status: body.aimed } }); // uncovered: any
    }
  }

  /** A loop body runs again after code that may change the input. */
  @Post('staged')
  async staged(@Body() body: { ids: string[]; stage: OrderStatus }) {
    if (body.stage === OrderStatus.PAID) {
      for (const id of body.ids) {
        await this.prisma.order.update({ where: { id }, data: { status: body.stage } }); // uncovered: any
        advance(body);
      }
    }
  }
}
