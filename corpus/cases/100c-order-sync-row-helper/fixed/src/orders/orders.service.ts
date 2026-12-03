import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  create(batchId: string, totalCents: number) {
    return this.prisma.order.create({ data: { batchId, totalCents } });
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

  private hasCancelled(orders: { status: OrderStatus }[]): boolean {
    for (const order of orders) {
      if (order.status === OrderStatus.CANCELLED) {
        return true;
      }
    }
    return false;
  }

  private assertAllPaid(orders: { id: string; status: OrderStatus }[]): void {
    for (const order of orders) {
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${order.id} is ${order.status}; batch is not ready`);
      }
    }
  }

  /**
   * Ships every paid order in a batch after synchronous in-memory validation.
   * Fix: guards each update with `status: OrderStatus.PAID` so cancels win.
   */
  async shipBatch(batchId: string) {
    const orders = await this.prisma.order.findMany({ where: { batchId } });
    if (this.hasCancelled(orders)) {
      throw new ConflictException(`batch ${batchId} contains a cancelled order`);
    }
    this.assertAllPaid(orders);
    let shipped = 0;
    for (const order of orders) {
      if (order.status !== OrderStatus.PAID) {
        continue;
      }
      const res = await this.prisma.order.updateMany({
        where: { id: order.id, status: OrderStatus.PAID },
        data: { status: OrderStatus.SHIPPED },
      });
      shipped += res.count;
    }
    return { shipped };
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
