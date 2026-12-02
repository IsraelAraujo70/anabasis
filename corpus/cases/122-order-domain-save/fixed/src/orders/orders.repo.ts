import { Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { type Order, OrderMapper } from './order.js';

type Client = Prisma.TransactionClient;

@Injectable()
export class OrdersRepo {
  constructor(private readonly prisma: PrismaService) {}

  async create(customerId: string, totalCents: number): Promise<Order> {
    const row = await this.prisma.order.create({ data: { customerId, totalCents }, include: { lines: true } });
    return OrderMapper.toDomain(row);
  }

  async findById(id: string, db: Client = this.prisma): Promise<Order> {
    const row = await db.order.findUniqueOrThrow({ where: { id }, include: { lines: true } });
    return OrderMapper.toDomain(row);
  }

  /** Writes the order's own fields back; its lines stay as they are. */
  async save(order: Order, db: Client = this.prisma): Promise<void> {
    const { id, lines, ...rest } = order;
    await this.update(id, { ...rest }, db);
  }

  private update(id: string, data: Prisma.OrderUncheckedUpdateInput, db: Client) {
    return db.order.update({ where: { id }, data });
  }
}
