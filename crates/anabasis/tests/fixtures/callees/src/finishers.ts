import type { PrismaService } from './prisma.service.js';

const doneFinisher = {
  finish(db: PrismaService, id: string) {
    return db.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  },
};

const failFinisher = {
  finish(db: PrismaService, id: string) {
    return db.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'FAILED' } });
  },
};

export const FINISHERS = { EMAIL: doneFinisher, EXPORT: failFinisher };
