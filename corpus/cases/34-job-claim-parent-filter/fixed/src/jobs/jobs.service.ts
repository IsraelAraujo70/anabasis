import { ConflictException, Injectable } from '@nestjs/common';
import { JobStatus, QueueStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class JobsService {
  constructor(private readonly prisma: PrismaService) {}

  createQueue(name: string) {
    return this.prisma.queue.create({ data: { name } });
  }

  /** Producers enqueue into a paused queue too: the job waits for a resume. */
  enqueue(queueId: string, payload: string) {
    return this.prisma.job.create({ data: { queueId, payload } });
  }

  /** Pauses a queue once nothing runs in it. */
  pause(queueId: string) {
    return this.prisma.$transaction(async (tx) => {
      const paused = await tx.queue.updateMany({
        where: { id: queueId, status: QueueStatus.ACTIVE },
        data: { status: QueueStatus.PAUSED },
      });
      if (paused.count === 0) {
        throw new ConflictException('the queue is not active');
      }
      // The pause holds the queue row from here on: a claim in flight has
      // finished, and no claim starts until this transaction ends.
      const jobs = await tx.job.findMany({ where: { queueId }, select: { status: true } });
      const running = jobs.filter((job) => job.status === JobStatus.RUNNING).length;
      if (running > 0) {
        throw new ConflictException(`${running} jobs are still running`);
      }
      return paused;
    });
  }

  async resume(queueId: string) {
    const resumed = await this.prisma.queue.updateMany({
      where: { id: queueId, status: QueueStatus.PAUSED },
      data: { status: QueueStatus.ACTIVE },
    });
    if (resumed.count === 0) {
      throw new ConflictException('the queue is not paused');
    }
    return resumed;
  }

  /** A worker takes a pending job of the queue. */
  claim(queueId: string, jobId: string) {
    return this.prisma.$transaction(async (tx) => {
      // Stamping the queue first locks its row: a pause waits for this claim.
      await tx.queue.update({ where: { id: queueId }, data: { lastClaimAt: new Date() } });
      const claimed = await tx.job.updateMany({
        where: { id: jobId, queueId, status: JobStatus.PENDING, queue: { status: QueueStatus.ACTIVE } },
        data: { status: JobStatus.RUNNING },
      });
      if (claimed.count === 0) {
        throw new ConflictException(`job ${jobId} cannot start`);
      }
      return claimed;
    });
  }

  async finish(queueId: string, jobId: string) {
    const finished = await this.prisma.job.updateMany({
      where: { id: jobId, queueId, status: JobStatus.RUNNING },
      data: { status: JobStatus.DONE },
    });
    if (finished.count === 0) {
      throw new ConflictException(`job ${jobId} is not running`);
    }
    return finished;
  }
}
