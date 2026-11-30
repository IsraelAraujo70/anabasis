import { Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { BaseOrdersController } from './base-orders.controller.js';

/**
 * Code the extractor follows exactly: none of these lines may show up as
 * uncovered (each write would be reported as unreached if it were lost).
 */
@Controller('followed')
export class FollowedController extends BaseOrdersController {
  constructor(prisma: PrismaService) {
    super(prisma);
  }

  /** A method handed around with `bind`. */
  @Post(':id/close')
  closeBound(@Param('id') id: string) {
    const close = this.closeOne.bind(this);
    return close(id);
  }

  /** A class field holding an arrow function. */
  @Post(':id/ship')
  ship(@Param('id') id: string) {
    return this.markShipped(id);
  }

  /** A parent method reached through `super`. */
  @Post(':id/refund')
  refund(@Param('id') id: string) {
    return super.cancel(id);
  }

  private markShipped = async (id: string) => {
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  };

  private async closeOne(id: string) {
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.DELIVERED } });
  }
}
