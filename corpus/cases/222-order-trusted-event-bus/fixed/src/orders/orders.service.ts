import { ConflictException, Inject, Injectable } from '@nestjs/common';
import type { Subject } from 'rxjs';
import { runTransaction } from '../common/transaction.js';
import { ORDER_EVENTS, type OrderEvent } from '../events/events.module.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly prisma: PrismaService,
    @Inject(ORDER_EVENTS) private readonly events: Subject<OrderEvent>,
  ) {}

  create(customerId: string, totalCents: number) {
    return this.prisma.order.create({ data: { customerId, totalCents } });
  }

  /** Hands a paid order to the carrier. */
  ship(id: string) {
    return runTransaction(this.prisma, async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; only paid orders ship`);
      }
      const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
      this.events.next({ id, event: 'shipped' });
      return updated;
    });
  }

  /** The customer gives up on the order before it leaves the warehouse. */
  cancel(id: string) {
    return runTransaction(this.prisma, async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
        throw new ConflictException(`order ${id} is ${order.status}; it can no longer be cancelled`);
      }
      const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
      this.events.next({ id, event: 'cancelled' });
      return updated;
    });
  }
}
