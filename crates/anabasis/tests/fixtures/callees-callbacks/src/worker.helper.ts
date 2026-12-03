import { Injectable } from '@nestjs/common';
import type { Prisma } from './generated/prisma/client.js';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class DoneWorker {
  constructor(private readonly prisma: PrismaService) {}

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }

  finishTx(tx: Prisma.TransactionClient, id: string) {
    return tx.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}

@Injectable()
export class FailWorker {
  finishTx(tx: Prisma.TransactionClient, id: string) {
    return tx.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'FAILED' } });
  }
}

@Injectable()
export class WorkerHelper {
  constructor(private readonly prisma: PrismaService) {}

  inTx(id: string, handler: (tx: Prisma.TransactionClient, jobId: string) => Promise<unknown>) {
    return this.prisma.$transaction(async (tx) => {
      await handler(tx, id);
    });
  }

  invoke(handler: () => Promise<unknown>) {
    return handler();
  }

  callBound(id: string, handler: (jobId: string) => Promise<unknown>) {
    return handler.call(null, id);
  }

  runWithOptions(
    id: string,
    opts: { onRun: (tx: Prisma.TransactionClient, jobId: string) => Promise<unknown> },
  ) {
    return this.prisma.$transaction(async (tx) => {
      await opts.onRun(tx, id);
    });
  }

  runDirect(id: string, handler: (jobId: string) => Promise<unknown>) {
    return handler(id);
  }
}

export function makeHandler(worker: DoneWorker, id: string) {
  return () => worker.finish(id);
}
