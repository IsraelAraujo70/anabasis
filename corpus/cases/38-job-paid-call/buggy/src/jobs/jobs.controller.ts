import { Body, Controller, Post } from '@nestjs/common';
import { JobsService } from './jobs.service.js';

interface GeocodeBody {
  address: string;
}

@Controller('jobs')
export class JobsController {
  constructor(private readonly jobs: JobsService) {}

  @Post()
  enqueue(@Body() body: GeocodeBody) {
    return this.jobs.enqueue(body.address);
  }
}
