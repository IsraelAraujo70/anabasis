import type { OrderStatus } from '../generated/prisma/enums.js';

export class OrderResponseDto {
  id!: string;
  customerId!: string;
  totalCents!: number;
  status!: OrderStatus;
  exported?: boolean;
}

export interface OrderRecord {
  id: string;
  customerId: string;
  totalCents: number;
  status: OrderStatus;
}

/** Copies row fields into a fresh DTO instance and tags export metadata. */
export function toOrderDto(order: OrderRecord): OrderResponseDto {
  const dto = Object.assign(new OrderResponseDto(), {
    id: order.id,
    customerId: order.customerId,
    totalCents: order.totalCents,
    status: order.status,
  });
  return attachExportFlag(dto);
}

/** Writes a known static key onto a mapper result without touching `status`. */
export function attachExportFlag<T extends object>(target: T): T & { exported: boolean } {
  return Object.assign(target, { exported: true });
}

/** Summarizes order totals per customer using nested fresh maps and a buffer header. */
export function summarizeOrders(orders: readonly OrderRecord[]) {
  const summary: { totalCents: number; byCustomer: Record<string, number> } = {
    totalCents: 0,
    byCustomer: {},
  };
  for (const order of orders) {
    summary.totalCents += order.totalCents;
    summary.byCustomer[order.customerId] =
      (summary.byCustomer[order.customerId] ?? 0) + order.totalCents;
  }
  const header = Buffer.alloc(4);
  header[0] = 1;
  return { ...summary, headerVersion: header[0] };
}
