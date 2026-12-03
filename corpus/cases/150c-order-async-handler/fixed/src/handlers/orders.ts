import type { PrismaClient } from '../generated/prisma/client.js';
import { asyncHandler } from '../middleware/async-handler.js';

export const placeOrder = asyncHandler(async (db: PrismaClient, customerId: string) => {
  return db.order.create({ data: { customerId } });
});

export const payOrder = asyncHandler(async (db: PrismaClient, id: string): Promise<number> => {
  const { count } = await db.order.updateMany({
    where: { id, status: 'PENDING' },
    data: { status: 'PAID' },
  });
  return count;
});

export const shipOrder = asyncHandler(async (db: PrismaClient, id: string): Promise<number> => {
  const order = await db.order.findUnique({ where: { id } });
  if (!order || order.status !== 'PAID') return 0;
  const { count } = await db.order.updateMany({
    where: { id, status: 'PAID' },
    data: { status: 'SHIPPED' },
  });
  return count;
});

export const cancelOrder = asyncHandler(async (db: PrismaClient, id: string): Promise<number> => {
  const { count } = await db.order.updateMany({
    where: { id, status: { in: ['PENDING', 'PAID'] } },
    data: { status: 'CANCELLED' },
  });
  return count;
});
