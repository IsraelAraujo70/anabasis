import { ConflictException, Injectable } from '@nestjs/common';
import type { Order, Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  /** Paginated listing using a read-only batch transaction (`[findMany, count]`). */
  async findAll(status?: OrderStatus) {
    const where: Prisma.OrderWhereInput = status ? { status } : {};
    const [items, total] = await this.prisma.$transaction([
      this.prisma.order.findMany({ where, skip: 0, take: 20, orderBy: { createdAt: 'desc' } }),
      this.prisma.order.count({ where }),
    ]);
    return { items, total };
  }

  /** Read-only dashboard summary using `Promise.all` inside `try`/`catch`. */
  async summary(id: string) {
    let result: { order: Order | null; paidCount: number } = { order: null, paidCount: 0 };
    try {
      const [order, paidCount] = await Promise.all([
        this.prisma.order.findUnique({ where: { id } }),
        this.prisma.order.count({ where: { status: OrderStatus.PAID } }),
      ]);
      result = { order, paidCount };
    } catch { result = { order: null, paidCount: 0 }; }
    return result;
  }

  create(customerId: string, totalCents: number) {
    return this.prisma.order.create({ data: { customerId, totalCents } });
  }

  async pay(id: string) {
    const updated = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
    if (updated.count === 0) {
      throw new ConflictException(`order ${id} is not pending`);
    }
  }

  /**
   * Loads the order and customer concurrently via read-only `Promise.all`,
   * checks `order.status === PAID`, and guards the write with a compare-and-set
   * on the status read (`where: { id, status: order.status }`).
   */
  async ship(id: string, customerId: string) {
    const [order, customer] = await Promise.all([
      this.prisma.order.findUniqueOrThrow({ where: { id } }),
      this.prisma.customer.findUnique({ where: { id: customerId } }),
    ]);
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException(`order ${id} is ${order.status}; only paid orders ship`);
    }
    const updated = await this.prisma.order.updateMany({
      where: { id, status: order.status },
      data: { status: OrderStatus.SHIPPED },
    });
    if (updated.count === 0) {
      throw new ConflictException(`order ${id} status changed concurrently`);
    }
    return { order: { ...order, status: OrderStatus.SHIPPED }, customerEmail: customer?.email ?? null };
  }

  async deliver(id: string) {
    const updated = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.SHIPPED },
      data: { status: OrderStatus.DELIVERED },
    });
    if (updated.count === 0) {
      throw new ConflictException(`order ${id} is not shipped`);
    }
  }

  async cancel(id: string) {
    const updated = await this.prisma.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
    if (updated.count === 0) {
      throw new ConflictException(`order ${id} can no longer be cancelled`);
    }
  }
}
