import { Injectable } from '@nestjs/common';
import { DbService } from '../database/db.service.js';
import type { Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';

@Injectable()
export class OrdersRepo {
  constructor(private readonly db: DbService) {}

  create(total: number) {
    return this.db.order.create({ data: { total } });
  }

  find(id: string) {
    return this.db.order.findUniqueOrThrow({ where: { id } });
  }

  markPaid(id: string, tx: Prisma.TransactionClient) {
    return tx.order.updateMany({ where: { id, status: OrderStatus.PENDING }, data: { status: OrderStatus.PAID } });
  }

  markShipped(id: string) {
    return this.db.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.SHIPPED } });
  }

  markCancelled(id: string) {
    return this.db.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
  }
}
