import type { PrismaClient } from './generated/prisma/client.js';

export const api = {
  tickets: {
    lifecycle: {
      open: (db: PrismaClient, subject: string) =>
        db.ticket.create({ data: { subject } }),

      start: async (db: PrismaClient, id: string): Promise<number> => {
        const { count } = await db.ticket.updateMany({
          where: { id, status: 'OPEN' },
          data: { status: 'IN_PROGRESS' },
        });
        return count;
      },

      resolve: async (db: PrismaClient, id: string): Promise<number> => {
        const ticket = await db.ticket.findUnique({ where: { id } });
        if (!ticket || ticket.status !== 'IN_PROGRESS') return 0;
        const { count } = await db.ticket.updateMany({
          where: { id, status: 'IN_PROGRESS' },
          data: { status: 'RESOLVED' },
        });
        return count;
      },

      close: async (db: PrismaClient, id: string): Promise<number> => {
        const { count } = await db.ticket.updateMany({
          where: { id, status: { in: ['OPEN', 'IN_PROGRESS', 'RESOLVED'] } },
          data: { status: 'CLOSED' },
        });
        return count;
      },
    },
  },
};
