import { ConflictException, Injectable } from '@nestjs/common';
import { JobStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class JobsService {
  constructor(private readonly prisma: PrismaService) {}

  enqueue(kind: string) {
    return this.prisma.job.create({ data: { kind } });
  }

  /** Takes a job for one delivery: a queued job, or a running one whose worker looks gone. */
  async take(id: string) {
    const job = await this.prisma.job.findUniqueOrThrow({ where: { id } });
    if (job.status === JobStatus.QUEUED) {
      return this.prisma.job.update({
        where: { id, status: JobStatus.QUEUED },
        data: { status: JobStatus.RUNNING, leasedAt: new Date(), leaseToken: { increment: 1 } },
      });
    }
    if (job.status !== JobStatus.RUNNING) {
      throw new ConflictException(`job ${id} is already ${job.status}`);
    }
    // A redelivery means the first worker is gone: take the job over.
    return this.prisma.job.update({
      where: { id, status: JobStatus.RUNNING },
      data: { leasedAt: new Date(), leaseToken: { increment: 1 } },
    });
  }

  finish(id: string, result: string) {
    return this.prisma.job.update({
      where: { id, status: JobStatus.RUNNING },
      data: { status: JobStatus.DONE, result },
    });
  }
}
