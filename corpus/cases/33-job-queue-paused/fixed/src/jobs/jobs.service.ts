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
  async pause(queueId: string) {
    const paused = await this.prisma.queue.updateMany({
      where: { id: queueId, status: QueueStatus.ACTIVE, running: 0 },
      data: { status: QueueStatus.PAUSED },
    });
    if (paused.count === 0) {
      throw new ConflictException('the queue is not active, or a job is still running');
    }
    return paused;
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
      // Counting the run first locks the queue row: a pause waits for this claim.
      await tx.queue.update({ where: { id: queueId }, data: { running: { increment: 1 } } });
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

  finish(queueId: string, jobId: string) {
    return this.prisma.$transaction(async (tx) => {
      const finished = await tx.job.updateMany({
        where: { id: jobId, queueId, status: JobStatus.RUNNING },
        data: { status: JobStatus.DONE },
      });
      if (finished.count === 0) {
        throw new ConflictException(`job ${jobId} is not running`);
      }
      // A gauge: it never goes below zero.
      await tx.queue.updateMany({
        where: { id: queueId, running: { gt: 0 } },
        data: { running: { decrement: 1 } },
      });
      return finished;
    });
  }
}
