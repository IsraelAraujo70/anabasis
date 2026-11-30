import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { TransactionRunner } from '../prisma/ambient.js';
import { ProductsRepo } from '../products/products.repo.js';
import { OrdersRepo } from './orders.repo.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly transactions: TransactionRunner,
    private readonly products: ProductsRepo,
    private readonly orders: OrdersRepo,
  ) {}

  /** Places an order for `quantity` units of a product, taking them out of stock. */
  async place(productId: string, quantity: number) {
    if (quantity <= 0) {
      throw new BadRequestException('order a positive quantity');
    }
    return this.transactions.runInTx(async () => {
      // The read comes after the lock, in the same transaction: a concurrent
      // order waits here until this one commits, then reads what it left.
      await this.products.lock(productId);
      const product = await this.products.find(productId);
      if (product.stock < quantity) {
        throw new ConflictException(`only ${product.stock} left`);
      }
      await this.products.decrement(productId, quantity);
      return this.orders.create(productId, quantity);
    });
  }
}
