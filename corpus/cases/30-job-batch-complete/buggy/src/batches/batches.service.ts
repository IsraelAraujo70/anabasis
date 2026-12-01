import { ConflictException, Injectable } from '@nestjs/common';
import { BatchStatus, JobStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class BatchesService {
  constructor(private readonly prisma: PrismaService) {}

  open() {
    return this.prisma.batch.create({ data: {} });
  }

  /** Adds a job to a batch that is still open. */
  addJob(batchId: string) {
    return this.prisma.$transaction(async (tx) => {
      // A plain read: nothing keeps a settle from counting this batch's jobs
      // while a job joins it, or this job from joining a batch a settle is
      // completing.
      const batch = await tx.batch.findUniqueOrThrow({ where: { id: batchId } });
      if (batch.status !== BatchStatus.OPEN) {
        throw new ConflictException(`batch ${batchId} is ${batch.status}`);
      }
      return tx.job.create({ data: { batchId } });
    });
  }

  /** A worker finished the job: it is DONE, and its batch may be settled. */
  async complete(jobId: string) {
    const finished = await this.prisma.job.updateMany({
      where: { id: jobId, status: JobStatus.PENDING },
      data: { status: JobStatus.DONE },
    });
    if (finished.count === 0) {
      throw new ConflictException(`job ${jobId} is already finished`);
    }
    const job = await this.prisma.job.findUniqueOrThrow({ where: { id: jobId } });
    return this.settle(job.batchId);
  }

  /** A worker gave up on the job: it is FAILED, and so is its batch. */
  async fail(jobId: string) {
    const finished = await this.prisma.job.updateMany({
      where: { id: jobId, status: JobStatus.PENDING },
      data: { status: JobStatus.FAILED },
    });
    if (finished.count === 0) {
      throw new ConflictException(`job ${jobId} is already finished`);
    }
    const job = await this.prisma.job.findUniqueOrThrow({ where: { id: jobId } });
    return this.settle(job.batchId);
  }

  private settle(batchId: string) {
    return this.prisma.$transaction(async (tx) => {
      // The counts and the write that settles the batch are separate
      // statements: a job created in between is in neither count, and the
      // batch completes with it.
      const failed = await tx.job.count({ where: { batchId, status: JobStatus.FAILED } });
      if (failed > 0) {
        return tx.batch.updateMany({
          where: { id: batchId, status: BatchStatus.OPEN },
          data: { status: BatchStatus.FAILED },
        });
      }
      // DONE is final for a job: once every job is DONE, they stay DONE.
      const notDone = await tx.job.count({ where: { batchId, status: { not: JobStatus.DONE } } });
      if (notDone > 0) {
        return { count: 0 };
      }
      return tx.batch.updateMany({
        where: { id: batchId, status: BatchStatus.OPEN },
        data: { status: BatchStatus.COMPLETED },
      });
    });
  }
}
