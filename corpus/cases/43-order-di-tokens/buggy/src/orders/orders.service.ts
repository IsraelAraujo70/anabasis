import { Inject, Injectable } from '@nestjs/common';
import type { Order } from '../generated/prisma/client.js';
import { ORDER_STORE, OrderFulfillment, type OrderStore } from './tokens.js';

@Injectable()
export class OrdersService {
  constructor(
    @Inject(ORDER_STORE) private readonly store: OrderStore,
    private readonly fulfillment: OrderFulfillment,
  ) {}

  create(input: { customerId: string; totalCents: number }): Promise<Order> {
    return this.store.create(input);
  }

  pay(id: string): Promise<void> {
    return this.store.markPaid(id);
  }

  ship(id: string): Promise<void> {
    return this.fulfillment.ship(id);
  }

  cancel(id: string): Promise<void> {
    return this.store.cancel(id);
  }
}
