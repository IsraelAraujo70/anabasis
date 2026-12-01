import { Injectable } from '@nestjs/common';
import { Db } from '../prisma/ambient.js';

@Injectable()
export class ProductsRepo {
  constructor(private readonly db: Db) {}

  create(sku: string, stock: number) {
    return this.db.product.create({ data: { sku, stock } });
  }

  find(id: string) {
    return this.db.product.findUniqueOrThrow({ where: { id } });
  }

  /** Holds the row until the open transaction ends. Outside one it holds nothing. */
  async lock(id: string) {
    await this.db.$queryRaw`SELECT id FROM "Product" WHERE id = ${id} FOR UPDATE`;
  }

  decrement(id: string, quantity: number) {
    return this.db.product.update({ where: { id }, data: { stock: { decrement: quantity } } });
  }
}
