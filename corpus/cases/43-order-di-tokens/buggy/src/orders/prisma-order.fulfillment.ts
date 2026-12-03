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
    await this.prisma.order.update({
      where: { id },
      data: { status: OrderStatus.SHIPPED },
    });
  }
}
