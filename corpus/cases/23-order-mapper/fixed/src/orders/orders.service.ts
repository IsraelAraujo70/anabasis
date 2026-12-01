import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { OrderMapper, isPaid } from './order.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  async create(customerId: string, totalCents: number) {
    return OrderMapper.toDomain(await this.prisma.order.create({ data: { customerId, totalCents } }));
  }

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
      const row = await tx.order.findUniqueOrThrow({ where: { id } });
      const order = OrderMapper.toDomain(row);
      if (!isPaid(order)) {
        throw new ConflictException(`order ${id} is ${order.status}; only paid orders ship`);
      }
      return OrderMapper.toDomain(await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }));
    });
  }

  /** The customer gives up on the order before it leaves the warehouse. */
  cancel(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = OrderMapper.toDomain(await tx.order.findUniqueOrThrow({ where: { id } }));
      if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; it can no longer be cancelled`);
      }
      return OrderMapper.toDomain(await tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }));
    });
  }

  /** Called by the carrier's webhook relay once the parcel arrives. */
  async deliver(id: string) {
    const delivered = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.SHIPPED },
      data: { status: OrderStatus.DELIVERED },
    });
    return { delivered: delivered.count > 0 };
  }
}
