import { InjectQueue } from '@nestjs/bullmq';
import { Injectable } from '@nestjs/common';
import type { Queue } from 'bullmq';
import { PrismaService } from '../prisma/prisma.service.js';
import { GEOCODE_QUEUE, type GeocodeJob } from './jobs.queue.js';

@Injectable()
export class JobsService {
  constructor(
    private readonly prisma: PrismaService,
    @InjectQueue(GEOCODE_QUEUE) private readonly queue: Queue<GeocodeJob>,
  ) {}

  async enqueue(address: string) {
    const job = await this.prisma.job.create({ data: { address } });
    await this.queue.add('geocode', { jobId: job.id });
    return job;
  }
}
