import { ConflictException, Injectable } from '@nestjs/common';
import { JobStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class JobsService {
  constructor(private readonly prisma: PrismaService) {}

  enqueue(kind: string) {
    return this.prisma.job.create({ data: { kind } });
  }

  /** A worker claims a queued job, or one waiting for its next attempt. */
  async start(id: string) {
    const claimed = await this.prisma.job.updateMany({
      where: { id, status: { in: [JobStatus.QUEUED, JobStatus.RETRY] } },
      data: { status: JobStatus.RUNNING },
    });
    if (claimed.count === 0) {
      throw new ConflictException(`job ${id} is not waiting to run`);
    }
    return claimed;
  }

  async finish(id: string) {
    const done = await this.prisma.job.updateMany({
      where: { id, status: JobStatus.RUNNING },
      data: { status: JobStatus.DONE },
    });
    if (done.count === 0) {
      throw new ConflictException(`job ${id} is not running`);
    }
    return done;
  }

  /**
   * The worker's attempt stopped without finishing: it threw, or the worker
   * saw the job was cancelled and stopped. Either way the job lands in
   * FAILED, where operators find every job that stopped.
   */
  async fail(id: string) {
    const stopped = await this.prisma.job.updateMany({
      where: { id, status: { in: [JobStatus.RUNNING, JobStatus.CANCELLED] } },
      data: { status: JobStatus.FAILED, attempts: { increment: 1 } },
    });
    if (stopped.count === 0) {
      throw new ConflictException(`job ${id} has no attempt to stop`);
    }
    return stopped;
  }

  async cancel(id: string) {
    const cancelled = await this.prisma.job.updateMany({
      where: { id, status: { in: [JobStatus.QUEUED, JobStatus.RETRY, JobStatus.RUNNING] } },
      data: { status: JobStatus.CANCELLED, cancellations: { increment: 1 } },
    });
    if (cancelled.count === 0) {
      throw new ConflictException(`job ${id} cannot be cancelled now`);
    }
    return cancelled;
  }

  /**
   * Puts a job that stopped back in line for another attempt. A job that was
   * cancelled stays stopped: its status no longer says so once the worker
   * reported the attempt, so the write asks the count of cancels.
   */
  async retry(id: string) {
    const requeued = await this.prisma.job.updateMany({
      where: { id, status: JobStatus.FAILED, cancellations: 0 },
      data: { status: JobStatus.RETRY },
    });
    if (requeued.count === 0) {
      throw new ConflictException(`job ${id} has not failed, or was cancelled`);
    }
    return requeued;
  }
}
