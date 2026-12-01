import type { OrderStatus } from '../generated/prisma/enums.js';

/** For each status, the statuses an order may come from. */
export const ORDER_PREDECESSORS: Record<OrderStatus, OrderStatus[]> = {
  PENDING: [],
  PAID: ['PENDING'],
  SHIPPED: ['PAID'],
  DELIVERED: ['SHIPPED'],
  CANCELLED: ['PENDING', 'PAID'],
};
