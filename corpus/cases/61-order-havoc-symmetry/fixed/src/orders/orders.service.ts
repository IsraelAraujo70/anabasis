import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  create(code: string, remaining: number) {
    if (remaining < 0) {
      throw new BadRequestException('remaining cannot be negative');
    }
    return this.prisma.order.create({ data: { code, remaining } });
  }

  restock(id: string, quantity: number) {
    if (quantity <= 0) {
      throw new BadRequestException('restock a positive quantity');
    }
    return this.prisma.order.update({ where: { id }, data: { remaining: { increment: quantity } } });
  }

  /** Allocates units from an order, if enough remain. */
  async allocate(id: string, quantity: number) {
    if (quantity <= 0) {
      throw new BadRequestException('allocate a positive quantity');
    }
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.remaining < quantity) {
      throw new ConflictException(`only ${order.remaining} left`);
    }
    // The guard and decrement run in one statement, so concurrent allocations
    // cannot oversell the remaining units below zero.
    const taken = await this.prisma.order.updateMany({
      where: { id, remaining: { gte: quantity } },
      data: { remaining: { decrement: quantity } },
    });
    if (taken.count === 0) {
      throw new ConflictException(`fewer than ${quantity} left`);
    }
    return taken;
  }
}
