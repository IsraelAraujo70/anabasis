import { Controller, Param, Post } from '@nestjs/common';
import { BatchesService } from './batches.service.js';

@Controller()
export class BatchesController {
  constructor(private readonly batches: BatchesService) {}

  @Post('batches')
  open() {
    return this.batches.open();
  }

  @Post('batches/:id/jobs')
  addJob(@Param('id') batchId: string) {
    return this.batches.addJob(batchId);
  }

  /** A worker reports that it finished a job. */
  @Post('jobs/:id/complete')
  complete(@Param('id') jobId: string) {
    return this.batches.complete(jobId);
  }

  /** A worker reports that it gave up on a job. */
  @Post('jobs/:id/fail')
  fail(@Param('id') jobId: string) {
    return this.batches.fail(jobId);
  }
}
