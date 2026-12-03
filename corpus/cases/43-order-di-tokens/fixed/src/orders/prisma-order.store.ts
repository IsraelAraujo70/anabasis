import { ConflictException, Injectable } from '@nestjs/common';
import { type Order, OrderStatus } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';
import type { OrderStore } from './tokens.js';

@Injectable()
export class PrismaOrderStore implements OrderStore {
  constructor(private readonly prisma: PrismaService) {}

  create(input: { customerId: string; totalCents: number }): Promise<Order> {
    return this.prisma.order.create({
      data: {
        customerId: input.customerId,
        totalCents: input.totalCents,
      },
    });
  }

  findOrThrow(id: string): Promise<Order> {
    return this.prisma.order.findUniqueOrThrow({ where: { id } });
  }

  async markPaid(id: string): Promise<void> {
    const moved = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
    if (moved.count === 0) {
      throw new ConflictException(`order ${id} is not pending`);
    }
  }

  async cancel(id: string): Promise<void> {
    const moved = await this.prisma.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`order ${id} cannot be cancelled`);
    }
  }
}
