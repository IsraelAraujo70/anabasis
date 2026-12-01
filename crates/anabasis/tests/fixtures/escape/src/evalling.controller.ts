import { Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

/** A direct `eval` reaches the list without naming it. */
@Controller('evalling')
export class EvallingController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/cancel')
  async cancel(@Param('id') id: string, code: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    const allowed = [OrderStatus.PENDING];
    eval(code);
    if (!allowed.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}
