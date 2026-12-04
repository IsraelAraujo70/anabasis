import type { OrderStatus, ShipmentStatus } from '../generated/prisma/enums.js';

/** For each status, the statuses an order may come from. */
export const ORDER_PREDECESSORS: Record<OrderStatus, OrderStatus[]> = {
  PENDING: [],
  PAID: ['PENDING'],
  SHIPPED: ['PAID'],
  CANCELLED: ['PENDING', 'PAID'],
};

/** For each status, the statuses a shipment may come from. */
export const SHIPMENT_PREDECESSORS: Record<ShipmentStatus, ShipmentStatus[]> = {
  PENDING: [],
  DISPATCHED: ['PENDING'],
  DELIVERED: ['DISPATCHED'],
  CANCELLED: ['PENDING'],
};
