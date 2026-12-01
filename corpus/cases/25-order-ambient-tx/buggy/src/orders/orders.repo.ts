import { Injectable } from '@nestjs/common';
import { Db } from '../prisma/ambient.js';

@Injectable()
export class OrdersRepo {
  constructor(private readonly db: Db) {}

  create(productId: string, quantity: number) {
    return this.db.order.create({ data: { productId, quantity } });
  }
}
