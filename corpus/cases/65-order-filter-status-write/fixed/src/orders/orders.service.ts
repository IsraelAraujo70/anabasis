import { ConflictException, Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { summarizeOrders, toOrderDto } from './order-response.dto.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  /** Lists orders by building a local Prisma filter in memory. */
  async findAll(status?: OrderStatus) {
    const where: Prisma.OrderWhereInput = {};
    if (status) {
      where.status = status;
    }
    const rows = await this.prisma.order.findMany({ where });
    return {
      items: rows.map((row) => toOrderDto(row)),
      summary: summarizeOrders(rows),
    };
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

  /** Hands a paid order to the carrier inside a row-locked transaction. */
  ship(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; only paid orders ship`);
      }
      return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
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

  /** Cancels a pending or paid order inside a row-locked transaction. */
  cancel(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; it can no longer be cancelled`);
      }
      return tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    });
  }
}
