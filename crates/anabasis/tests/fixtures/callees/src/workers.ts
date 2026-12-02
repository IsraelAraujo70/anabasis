import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class DoneWorker {
  constructor(private readonly prisma: PrismaService) {}

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}

@Injectable()
export class FailWorker {
  constructor(private readonly prisma: PrismaService) {}

  finish(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'FAILED' } });
  }
}
