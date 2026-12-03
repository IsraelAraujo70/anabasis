import { ConflictException, Injectable } from '@nestjs/common';
import { type Job, JobKind, JobStatus } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { makeExportCompletionHandler, makeImportCompletionHandler } from './job-handlers.js';
import { JobWorkerService } from './job-worker.service.js';

@Injectable()
export class JobsService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly worker: JobWorkerService,
  ) {}

  create(kind: JobKind): Promise<Job> {
    return this.prisma.job.create({ data: { kind } });
  }

  async start(id: string): Promise<void> {
    const moved = await this.prisma.job.updateMany({
      where: { id, status: JobStatus.QUEUED },
      data: { status: JobStatus.RUNNING },
    });
    if (moved.count === 0) {
      throw new ConflictException(`job ${id} is not queued`);
    }
  }

  complete(id: string, kind: JobKind): Promise<void> {
    const handler =
      kind === JobKind.EXPORT ? makeExportCompletionHandler() : makeImportCompletionHandler();
    return this.worker.runOnRunning(id, handler);
  }

  fail(id: string): Promise<void> {
    return this.worker.runOnRunning(id, async (tx, jobId) => {
      const moved = await tx.job.updateMany({
        where: { id: jobId, status: JobStatus.RUNNING },
        data: { status: JobStatus.FAILED },
      });
      if (moved.count === 0) {
        throw new ConflictException(`job ${jobId} changed before failure`);
      }
    });
  }

  async cancel(id: string): Promise<void> {
    const moved = await this.prisma.job.updateMany({
      where: { id, status: { in: [JobStatus.QUEUED, JobStatus.RUNNING] } },
      data: { status: JobStatus.CANCELLED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`job ${id} cannot be cancelled`);
    }
  }
}
