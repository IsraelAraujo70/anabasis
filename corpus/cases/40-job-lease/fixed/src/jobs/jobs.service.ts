import { ConflictException, Injectable } from '@nestjs/common';
import { JobStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { LEASE_MS } from './lease.js';

@Injectable()
export class JobsService {
  constructor(private readonly prisma: PrismaService) {}

  enqueue(kind: string) {
    return this.prisma.job.create({ data: { kind } });
  }

  /**
   * Takes a job for one delivery: a queued job, or a running one whose lease
   * expired. The delivery's attempt becomes the lease's fencing token.
   */
  async take(id: string, attempt: number) {
    const job = await this.prisma.job.findUniqueOrThrow({ where: { id } });
    if (job.status === JobStatus.QUEUED) {
      return this.prisma.job.update({
        where: { id, status: JobStatus.QUEUED },
        data: { status: JobStatus.RUNNING, leasedAt: new Date(), leaseToken: attempt },
      });
    }
    if (job.status !== JobStatus.RUNNING) {
      throw new ConflictException(`job ${id} is already ${job.status}`);
    }
    // A redelivery does not mean the first worker is gone: it may still be
    // running the job. Take over only once its lease has run out.
    const leasedAt = job.leasedAt?.getTime() ?? 0;
    if (Date.now() < leasedAt + LEASE_MS) {
      throw new ConflictException(`job ${id} is still leased`);
    }
    // Tokens only grow, so a worker that lost the lease never holds the
    // job's token again.
    if (attempt <= job.leaseToken) {
      throw new ConflictException(`delivery ${attempt} of job ${id} is older than its lease`);
    }
    // The token read with the expired lease: another delivery that took the
    // job in between changed it, and this write then matches nothing.
    return this.prisma.job.update({
      where: { id, status: JobStatus.RUNNING, leaseToken: job.leaseToken },
      data: { leasedAt: new Date(), leaseToken: attempt },
    });
  }

  /** Records the result, only while the caller's lease is still the job's. */
  async finish(id: string, attempt: number, result: string) {
    const finished = await this.prisma.job.updateMany({
      where: { id, status: JobStatus.RUNNING, leaseToken: attempt },
      data: { status: JobStatus.DONE, result },
    });
    if (finished.count === 0) {
      throw new ConflictException(`job ${id} was taken over: lease ${attempt} is gone`);
    }
    return finished;
  }
}
