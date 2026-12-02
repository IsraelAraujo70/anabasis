import type { OrderStatus, PrismaClient } from '../generated/prisma/client.js';

export interface NewOrder {
  customerId: string;
  totalCents: number;
}

export class OrderRepository {
  constructor(private readonly db: PrismaClient) {}

  create(order: NewOrder) {
    return this.db.order.create({
      data: { customerId: order.customerId, totalCents: order.totalCents },
    });
  }

  findById(id: string) {
    return this.db.order.findUnique({ where: { id } });
  }

  findPendingBefore(cutoff: Date) {
    return this.db.order.findMany({
      where: { status: 'PENDING', createdAt: { lt: cutoff } },
      select: { id: true },
      orderBy: { createdAt: 'asc' },
      take: 100,
    });
  }

  /** How many orders it marked paid: 0 when the order was not pending. */
  async markPaid(id: string, paymentRef: string): Promise<number> {
    const { count } = await this.db.order.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'PAID', paymentRef },
    });
    return count;
  }

  /** How many orders it marked shipped: 0 when the order was not paid. */
  async markShipped(id: string): Promise<number> {
    const { count } = await this.db.order.updateMany({
      where: { id, status: 'PAID' },
      data: { status: 'SHIPPED' },
    });
    return count;
  }

  /** How many orders it cancelled: 0 when the order was paid in the meantime. */
  async cancelIfPending(id: string): Promise<number> {
    const { count } = await this.db.order.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'CANCELLED' },
    });
    return count;
  }

  setStatus(id: string, status: OrderStatus) {
    return this.db.order.update({ where: { id }, data: { status } });
  }
}
