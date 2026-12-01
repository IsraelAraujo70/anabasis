import { OrderStatus } from '../generated/prisma/enums.js';

/** The order as the services see it: no Prisma types past the mapper. */
export interface Order {
  id: string;
  customerId: string;
  total: { cents: number; currency: 'EUR' };
  status: OrderStatus;
}

export const OrderMapper = {
  toDomain(row: { id: string; customerId: string; totalCents: number; status: OrderStatus }): Order {
    return {
      id: row.id,
      customerId: row.customerId,
      total: { cents: row.totalCents, currency: 'EUR' },
      status: row.status,
    };
  },
};

export function isPaid(order: Order): boolean {
  return order.status === OrderStatus.PAID;
}
