import { OrderStatus } from '../generated/prisma/enums.js';

/** A table one of whose arrays leaves through an exported alias. */
export const AFTER: Record<OrderStatus, OrderStatus[]> = {
  PENDING: [OrderStatus.PAID],
  PAID: [OrderStatus.SHIPPED],
  SHIPPED: [OrderStatus.DELIVERED],
  DELIVERED: [OrderStatus.DELIVERED],
  CANCELLED: [OrderStatus.CANCELLED],
};

export const AFTER_PENDING = AFTER.PENDING;
