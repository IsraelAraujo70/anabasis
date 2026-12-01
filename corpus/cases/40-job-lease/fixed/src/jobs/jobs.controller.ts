import { Body, Controller, Post } from '@nestjs/common';
import { JobsService } from './jobs.service.js';

interface EnqueueBody {
  kind: string;
}

@Controller('jobs')
export class JobsController {
  constructor(private readonly jobs: JobsService) {}

  @Post()
  enqueue(@Body() body: EnqueueBody) {
    return this.jobs.enqueue(body.kind);
  }
}
