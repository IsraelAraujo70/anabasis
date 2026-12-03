import { ConflictException, Injectable } from '@nestjs/common';
import { JobStatus, type Prisma } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';

export type JobHandler = (tx: Prisma.TransactionClient, jobId: string) => Promise<void>;

@Injectable()
export class JobWorkerService {
  constructor(private readonly prisma: PrismaService) {}

  async runOnRunning(id: string, handler: JobHandler): Promise<void> {
    const job = await this.prisma.job.findUniqueOrThrow({ where: { id } });
    if (job.status !== JobStatus.RUNNING) {
      throw new ConflictException(`job ${id} is ${job.status}`);
    }
    await this.prisma.$transaction(async (tx) => {
      await handler(tx, id);
    });
  }
}
