import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { OrderHooksService } from '../hooks/order-hooks.service.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { OrdersRepo } from './orders.repo.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly orders: OrdersRepo,
    private readonly hooks: OrderHooksService,
  ) {}

  place(total: number) {
    return this.orders.create(total);
  }

  async pay(id: string) {
    const updated = await this.prisma.$transaction(async (tx) => {
      await this.orders.lock(tx, id);
      const order = await this.orders.find(tx, id);
      if (order.status !== OrderStatus.PENDING) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      return this.orders.setStatus(tx, id, OrderStatus.PAID);
    });
    void this.hooks.onOrderEvent(id, OrderStatus.PAID);
    return updated;
  }

  async ship(id: string) {
    const updated = await this.prisma.$transaction(async (tx) => {
      await this.orders.lock(tx, id);
      const order = await this.orders.find(tx, id);
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      return this.orders.setStatus(tx, id, OrderStatus.SHIPPED);
    });
    void this.hooks.onOrderEvent(id, OrderStatus.SHIPPED);
    return updated;
  }

  async cancel(id: string) {
    const updated = await this.prisma.$transaction(async (tx) => {
      await this.orders.lock(tx, id);
      const order = await this.orders.find(tx, id);
      if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      return this.orders.setStatus(tx, id, OrderStatus.CANCELLED);
    });
    void this.hooks.onOrderEvent(id, OrderStatus.CANCELLED);
    return updated;
  }
}
