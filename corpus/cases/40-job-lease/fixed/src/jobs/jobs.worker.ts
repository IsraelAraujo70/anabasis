import { Controller } from '@nestjs/common';
import { EventPattern, Payload } from '@nestjs/microservices';
import { JobRunner } from './job-runner.js';
import { JobsService } from './jobs.service.js';

/**
 * Published on the `jobs.ready` topic when a job is enqueued, and published
 * again by the broker when the worker handling it stops acknowledging: a job
 * may be delivered more than once, sometimes while its first worker is still
 * running it. `attempt` counts the deliveries of the message, so a later
 * delivery carries a higher one.
 */
export interface JobReady {
  jobId: string;
  attempt: number;
}

@Controller()
export class JobsWorker {
  constructor(
    private readonly jobs: JobsService,
    private readonly runner: JobRunner,
  ) {}

  @EventPattern('jobs.ready')
  async onReady(@Payload() message: JobReady): Promise<void> {
    const job = await this.jobs.take(message.jobId, message.attempt);
    const result = await this.runner.run(job.kind);
    await this.jobs.finish(message.jobId, message.attempt, result);
  }
}
