import type { Order } from '../generated/prisma/client.js';

export const ORDER_STORE = Symbol('ORDER_STORE');

export interface OrderStore {
  create(input: { customerId: string; totalCents: number }): Promise<Order>;
  findOrThrow(id: string): Promise<Order>;
  markPaid(id: string): Promise<void>;
  cancel(id: string): Promise<void>;
}

export abstract class OrderFulfillment {
  abstract ship(id: string): Promise<void>;
}
