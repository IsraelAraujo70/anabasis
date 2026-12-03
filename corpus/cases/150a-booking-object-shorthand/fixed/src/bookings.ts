import type { PrismaClient } from './generated/prisma/client.js';

export const bookingHandlers = {
  async create(db: PrismaClient, guestId: string) {
    return db.booking.create({ data: { guestId } });
  },

  async confirm(db: PrismaClient, id: string): Promise<number> {
    const booking = await db.booking.findUnique({ where: { id } });
    if (!booking || booking.status !== 'PENDING') return 0;
    const { count } = await db.booking.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'CONFIRMED' },
    });
    return count;
  },

  async checkIn(db: PrismaClient, id: string): Promise<number> {
    const { count } = await db.booking.updateMany({
      where: { id, status: 'CONFIRMED' },
      data: { status: 'CHECKED_IN' },
    });
    return count;
  },

  async cancel(db: PrismaClient, id: string): Promise<number> {
    const { count } = await db.booking.updateMany({
      where: { id, status: { in: ['PENDING', 'CONFIRMED'] } },
      data: { status: 'CANCELLED' },
    });
    return count;
  },
};
