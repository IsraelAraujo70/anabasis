import { Body, Controller, Param, Post } from '@nestjs/common';
import type { Job, JobKind } from '../generated/prisma/client.js';
import { JobsService } from './jobs.service.js';

@Controller('jobs')
export class JobsController {
  constructor(private readonly jobs: JobsService) {}

  @Post()
  create(@Body() body: { kind: JobKind }): Promise<Job> {
    return this.jobs.create(body.kind);
  }

  @Post(':id/start')
  start(@Param('id') id: string): Promise<void> {
    return this.jobs.start(id);
  }

  @Post(':id/complete')
  complete(@Param('id') id: string, @Body() body: { kind: JobKind }): Promise<void> {
    return this.jobs.complete(id, body.kind);
  }

  @Post(':id/fail')
  fail(@Param('id') id: string): Promise<void> {
    return this.jobs.fail(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string): Promise<void> {
    return this.jobs.cancel(id);
  }
}
