import type { NewOrder, OrderRepository } from '../repositories/order.repository.js';
import { ConflictError, NotFoundError } from './errors.js';

export class OrderService {
  constructor(private readonly orders: OrderRepository) {}

  place(input: NewOrder) {
    if (!Number.isInteger(input.totalCents) || input.totalCents <= 0) {
      throw new ConflictError('the total must be a positive number of cents');
    }
    return this.orders.create(input);
  }

  async get(id: string) {
    const order = await this.orders.findById(id);
    if (!order) throw new NotFoundError(`order ${id} not found`);
    return order;
  }

  async ship(id: string): Promise<void> {
    const shipped = await this.orders.markShipped(id);
    if (shipped === 0) throw new ConflictError(`order ${id} is not paid`);
  }
}
