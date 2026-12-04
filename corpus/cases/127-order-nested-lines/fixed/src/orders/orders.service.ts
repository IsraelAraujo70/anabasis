import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { type CreateOrderLineInput, OrdersRepo } from './orders.repo.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly orders: OrdersRepo,
  ) {}

  create(customerId: string, totalCents: number, lines: CreateOrderLineInput[]) {
    return this.orders.create(customerId, totalCents, lines);
  }

  addLines(orderId: string, lines: CreateOrderLineInput[]) {
    return this.orders.appendLines(orderId, lines);
  }

  /** Called by the payment provider's webhook relay once the charge settles. */
  async pay(id: string) {
    const paid = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
    return { paid: paid.count > 0 };
  }

  /** Hands a paid order to the carrier. */
  ship(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await this.orders.findById(id, tx);
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; only paid orders ship`);
      }
      await this.orders.setStatus(id, OrderStatus.SHIPPED, undefined, tx);
    });
  }

  /** The customer gives up on the order before it leaves the warehouse. */
  cancel(id: string, reason: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await this.orders.findById(id, tx);
      if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; it can no longer be cancelled`);
      }
      await this.orders.setStatus(id, OrderStatus.CANCELLED, reason, tx);
    });
  }
}
