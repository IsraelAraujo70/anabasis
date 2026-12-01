import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

/** The topic the shipping service listens on. */
export const ORDER_PAID = 'order.paid';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  create() {
    return this.prisma.order.create({ data: {} });
  }

  /** Marks a pending order paid and announces it, in one transaction. */
  async markPaid(id: string) {
    await this.prisma.$transaction(async (tx) => {
      const paid = await tx.order.updateMany({
        where: { id, status: OrderStatus.PENDING },
        data: { status: OrderStatus.PAID },
      });
      if (paid.count === 0) {
        throw new ConflictException('only a pending order can be paid');
      }
      await tx.outboxMessage.create({ data: { topic: ORDER_PAID, orderId: id } });
    });
  }

  async cancel(id: string) {
    const cancelled = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.CANCELLED },
    });
    if (cancelled.count === 0) {
      throw new ConflictException('only a pending order can be cancelled');
    }
  }
}
