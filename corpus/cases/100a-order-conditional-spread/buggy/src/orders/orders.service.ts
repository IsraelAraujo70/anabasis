import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  create(customerId: string, totalCents: number) {
    return this.prisma.order.create({ data: { customerId, totalCents } });
  }

  async pay(id: string) {
    const paid = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
    if (paid.count === 0) {
      throw new ConflictException(`order ${id} is not pending`);
    }
    return paid;
  }

  /**
   * Fulfils a paid order using conditional spreads in `data`.
   * Bug: the `where` omits `status: OrderStatus.PAID`, so a concurrent cancel
   * between the read and the write lets `fulfill` overwrite `CANCELLED -> SHIPPED`.
   */
  async fulfill(id: string, markShipped: boolean, trackingCode?: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException(`order ${id} is ${order.status}; only paid orders fulfil`);
    }
    const updated = await this.prisma.order.updateMany({
      where: { id },
      data: {
        updatedAt: new Date(),
        ...(markShipped ? { status: OrderStatus.SHIPPED } : {}),
        ...(trackingCode && { trackingCode }),
      },
    });
    if (updated.count === 0) {
      throw new ConflictException(`order ${id} changed while fulfilling`);
    }
    return updated;
  }

  async cancel(id: string) {
    const cancelled = await this.prisma.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
    if (cancelled.count === 0) {
      throw new ConflictException(`order ${id} can no longer be cancelled`);
    }
    return cancelled;
  }
}
