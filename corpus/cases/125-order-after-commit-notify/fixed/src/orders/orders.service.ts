import { ConflictException, Injectable } from '@nestjs/common';
import { DatabaseService } from '../database/database.service.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { NotificationsService } from '../notifications/notifications.service.js';
import { OrdersRepo } from './orders.repo.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly database: DatabaseService,
    private readonly orders: OrdersRepo,
    private readonly notifications: NotificationsService,
  ) {}

  place(total: number) {
    return this.orders.create(total);
  }

  pay(id: string) {
    return this.database.runTransaction(async () => {
      await this.orders.lock(id);
      const order = await this.orders.find(id);
      if (order.status !== OrderStatus.PENDING) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      await this.orders.setStatus(id, OrderStatus.PAID);
      await this.tellCustomer(id, OrderStatus.PAID);
    });
  }

  ship(id: string) {
    return this.database.runTransaction(async () => {
      await this.orders.lock(id);
      const order = await this.orders.find(id);
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      await this.orders.setStatus(id, OrderStatus.SHIPPED);
      await this.tellCustomer(id, OrderStatus.SHIPPED);
    });
  }

  cancel(id: string) {
    return this.database.runTransaction(async () => {
      await this.orders.lock(id);
      const order = await this.orders.find(id);
      if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      await this.orders.setStatus(id, OrderStatus.CANCELLED);
      await this.tellCustomer(id, OrderStatus.CANCELLED);
    });
  }

  /**
   * Tells the customer once the open transaction has committed. Nobody
   * waits for the message: a slow mailer must not hold the request.
   */
  private tellCustomer(id: string, status: OrderStatus) {
    return this.database.afterCommit(async () => {
      void this.notifications.orderChanged(id, status);
    });
  }
}
