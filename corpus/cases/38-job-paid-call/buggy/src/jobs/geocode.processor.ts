import { InjectQueue, Processor, WorkerHost } from '@nestjs/bullmq';
import type { Job, Queue } from 'bullmq';
import { JobStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { GeocoderClient } from './geocoder.client.js';
import { GEOCODE_QUEUE, type GeocodeJob } from './jobs.queue.js';

const MAX_ATTEMPTS = 3;

@Processor(GEOCODE_QUEUE)
export class GeocodeProcessor extends WorkerHost {
  constructor(
    private readonly prisma: PrismaService,
    private readonly geocoder: GeocoderClient,
    @InjectQueue(GEOCODE_QUEUE) private readonly queue: Queue<GeocodeJob>,
  ) {
    super();
  }

  async process(job: Job<GeocodeJob>): Promise<void> {
    await this.run(job.data.jobId);
  }

  async run(jobId: string): Promise<void> {
    // A worker that died leaves its job RUNNING, and BullMQ hands the stalled
    // job to another worker: take RUNNING jobs too.
    const claimed = await this.prisma.job.updateMany({
      where: { id: jobId, status: { in: [JobStatus.QUEUED, JobStatus.RETRY, JobStatus.RUNNING] } },
      data: { status: JobStatus.RUNNING },
    });
    if (claimed.count === 0) return;
    const job = await this.prisma.job.findUniqueOrThrow({ where: { id: jobId } });
    const result = await this.geocoder.geocode({ jobId: job.id, attempt: job.attempts, address: job.address });
    if (result.ok) {
      await this.prisma.job.updateMany({
        where: { id: jobId, status: JobStatus.RUNNING },
        data: { status: JobStatus.DONE },
      });
    } else if (job.attempts + 1 < MAX_ATTEMPTS) {
      await this.prisma.job.updateMany({
        where: { id: jobId, status: JobStatus.RUNNING },
        data: { status: JobStatus.RETRY, attempts: { increment: 1 } },
      });
      await this.queue.add('geocode', { jobId }, { delay: 60_000 });
    } else {
      await this.prisma.job.updateMany({
        where: { id: jobId, status: JobStatus.RUNNING },
        data: { status: JobStatus.FAILED, attempts: { increment: 1 } },
      });
    }
  }
}
