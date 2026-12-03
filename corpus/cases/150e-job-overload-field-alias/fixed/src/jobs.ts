import type { PrismaClient } from './generated/prisma/client.js';

function claimJob(db: PrismaClient, id: string): Promise<number>;
function claimJob(db: PrismaClient, id: string, worker: string): Promise<number>;
async function claimJob(db: PrismaClient, id: string, _worker?: string): Promise<number> {
  const { count } = await db.job.updateMany({
    where: { id, status: 'QUEUED' },
    data: { status: 'RUNNING' },
  });
  return count;
}

export const claim = claimJob;

async function enqueueJob(db: PrismaClient, name: string) {
  return db.job.create({ data: { name } });
}

async function finishJob(db: PrismaClient, id: string): Promise<number> {
  const { count } = await db.job.updateMany({
    where: { id, status: 'RUNNING' },
    data: { status: 'DONE' },
  });
  return count;
}

async function doCancel(db: PrismaClient, id: string): Promise<number> {
  const job = await db.job.findUnique({ where: { id } });
  if (!job || job.status === 'DONE' || job.status === 'CANCELLED') return 0;
  const { count } = await db.job.updateMany({
    where: { id, status: { in: ['QUEUED', 'RUNNING'] } },
    data: { status: 'CANCELLED' },
  });
  return count;
}

export class JobRunner {
  enqueue = enqueueJob;
  finish = finishJob;
  cancel = doCancel;
}
