import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { AbstractWorker, type JobOpsPort, type JobWorkerPort } from './tokens.js';

@Injectable()
export class DoneWorker extends AbstractWorker implements JobWorkerPort {
  constructor(private readonly prisma: PrismaService) {
    super();
  }

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}

@Injectable()
export class FailWorker extends AbstractWorker implements JobWorkerPort {
  constructor(private readonly prisma: PrismaService) {
    super();
  }

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'FAILED' } });
  }
}

export class ValueDoneWorker implements JobWorkerPort {
  constructor(private readonly prisma: PrismaService) {}

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}

export class FactoryDoneWorker implements JobWorkerPort {
  constructor(private readonly prisma: PrismaService) {}

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}

const sharedPrisma = new PrismaService();
export const valueWorkerInstance = new ValueDoneWorker(sharedPrisma);
