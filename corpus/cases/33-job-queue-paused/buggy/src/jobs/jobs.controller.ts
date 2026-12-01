import { Body, Controller, Param, Post } from '@nestjs/common';
import { JobsService } from './jobs.service.js';

interface CreateQueueBody {
  name: string;
}

interface EnqueueBody {
  payload: string;
}

@Controller('queues')
export class JobsController {
  constructor(private readonly jobs: JobsService) {}

  @Post()
  createQueue(@Body() body: CreateQueueBody) {
    return this.jobs.createQueue(body.name);
  }

  @Post(':queueId/pause')
  pause(@Param('queueId') queueId: string) {
    return this.jobs.pause(queueId);
  }

  @Post(':queueId/resume')
  resume(@Param('queueId') queueId: string) {
    return this.jobs.resume(queueId);
  }

  @Post(':queueId/jobs')
  enqueue(@Param('queueId') queueId: string, @Body() body: EnqueueBody) {
    return this.jobs.enqueue(queueId, body.payload);
  }

  @Post(':queueId/jobs/:jobId/claim')
  claim(@Param('queueId') queueId: string, @Param('jobId') jobId: string) {
    return this.jobs.claim(queueId, jobId);
  }

  @Post(':queueId/jobs/:jobId/finish')
  finish(@Param('queueId') queueId: string, @Param('jobId') jobId: string) {
    return this.jobs.finish(queueId, jobId);
  }
}
