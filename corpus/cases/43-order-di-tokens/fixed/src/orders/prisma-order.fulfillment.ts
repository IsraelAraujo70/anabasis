import { ConflictException, Inject, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { ORDER_STORE, OrderFulfillment, type OrderStore } from './tokens.js';

@Injectable()
export class PrismaOrderFulfillment extends OrderFulfillment {
  constructor(
    private readonly prisma: PrismaService,
    @Inject(ORDER_STORE) private readonly store: OrderStore,
  ) {
    super();
  }

  async ship(id: string): Promise<void> {
    const order = await this.store.findOrThrow(id);
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException(`order ${id} is ${order.status}`);
    }
    const moved = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: { status: OrderStatus.SHIPPED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`order ${id} changed before shipping`);
    }
  }
}
