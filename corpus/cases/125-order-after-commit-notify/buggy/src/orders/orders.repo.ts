import { Injectable } from '@nestjs/common';
import type { OrderStatus } from '../generated/prisma/enums.js';
import { Db } from '../database/db.js';

@Injectable()
export class OrdersRepo {
  constructor(private readonly db: Db) {}

  create(total: number) {
    return this.db.order.create({ data: { total } });
  }

  find(id: string) {
    return this.db.order.findUniqueOrThrow({ where: { id } });
  }

  /** Holds the row until the open transaction ends. Outside one it holds nothing. */
  async lock(id: string) {
    await this.db.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  setStatus(id: string, status: OrderStatus) {
    return this.db.order.update({ where: { id }, data: { status } });
  }
}
