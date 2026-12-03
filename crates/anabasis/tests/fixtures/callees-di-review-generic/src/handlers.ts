import { PrismaClient } from './generated/prisma/client.js';

export class PrismaService extends PrismaClient {}

export async function withRestHooks(
  prisma: PrismaService,
  id: string,
  ...hooks: (() => Promise<void>)[]
) {
  await hooks[0]();
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } });
}

export async function withOptsHook(
  prisma: PrismaService,
  id: string,
  opts: { onStep: () => Promise<void> },
) {
  await opts.onStep();
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } });
}

export async function withGenericHook<T extends () => Promise<void>>(
  prisma: PrismaService,
  id: string,
  cb: T,
) {
  await cb();
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } });
}
