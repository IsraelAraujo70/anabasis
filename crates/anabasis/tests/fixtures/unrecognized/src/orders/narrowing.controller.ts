import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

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
}
