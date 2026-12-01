import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { JobRunner } from './job-runner.js';
import { JobsController } from './jobs.controller.js';
import { JobsService } from './jobs.service.js';
import { JobsWorker } from './jobs.worker.js';

@Module({
  imports: [PrismaModule],
  controllers: [JobsController, JobsWorker],
  providers: [JobsService, JobRunner],
})
export class JobsModule {}
