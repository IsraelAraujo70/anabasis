import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create() {
    return this.prisma.order.create({ data: {} });
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: 'OPEN' },
      data: { status: 'PAID' },
    });
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: 'OPEN' },
      data: { status: 'CANCELLED' },
    });
  }
}
