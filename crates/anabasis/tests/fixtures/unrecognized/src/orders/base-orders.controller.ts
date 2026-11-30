import { Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import type { PrismaService } from '../prisma.service.js';

/** Routes declared here run under every subclass's `@Controller`. */
export abstract class BaseOrdersController {
  constructor(protected readonly prisma: PrismaService) {}

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } });
  }

  protected cancel(id: string) {
    return this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}
