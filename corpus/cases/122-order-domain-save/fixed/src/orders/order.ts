import type { OrderStatus } from '../generated/prisma/enums.js';

export interface OrderLine {
  sku: string;
  quantity: number;
}

/** The order as the services see it: no Prisma types past the repository. */
export interface Order {
  id: string;
  status: OrderStatus;
  customerId: string;
  totalCents: number;
  note: string | null;
  lines: OrderLine[];
}

interface OrderRow {
  id: string;
  status: OrderStatus;
  customerId: string;
  totalCents: number;
  note: string | null;
  lines: { sku: string; quantity: number }[];
}

export const OrderMapper = {
  toDomain(row: OrderRow): Order {
    return {
      id: row.id,
      status: row.status,
      customerId: row.customerId,
      totalCents: row.totalCents,
      note: row.note,
      lines: row.lines.map((line) => ({ sku: line.sku, quantity: line.quantity })),
    };
  },
};
