import { Body, Controller, Param, Post } from '@nestjs/common';
import { JobsService } from './jobs.service.js';

interface EnqueueBody {
  kind: string;
}

/**
 * Clients enqueue and cancel jobs; workers claim a job, then report how the
 * attempt ended; operators retry the jobs that stopped.
 */
@Controller('jobs')
export class JobsController {
  constructor(private readonly jobs: JobsService) {}

  @Post()
  enqueue(@Body() body: EnqueueBody) {
    return this.jobs.enqueue(body.kind);
  }

  @Post(':id/start')
  start(@Param('id') id: string) {
    return this.jobs.start(id);
  }

  @Post(':id/finish')
  finish(@Param('id') id: string) {
    return this.jobs.finish(id);
  }

  @Post(':id/fail')
  fail(@Param('id') id: string) {
    return this.jobs.fail(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.jobs.cancel(id);
  }

  @Post(':id/retry')
  retry(@Param('id') id: string) {
    return this.jobs.retry(id);
  }
}
