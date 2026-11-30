import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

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
}
