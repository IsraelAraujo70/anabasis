import { Body, Controller, Param, Post } from '@nestjs/common';
import { BatchesService } from './batches.service.js';

interface FinishBody {
  ok: boolean;
}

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

  /** A worker reports the outcome of a job. */
  @Post('jobs/:id/finish')
  finish(@Param('id') jobId: string, @Body() body: FinishBody) {
    return this.batches.finish(jobId, body.ok);
  }
}
