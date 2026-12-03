import { Module } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
import { JobWorkerService } from './job-worker.service.js';
import { JobsController } from './jobs.controller.js';
import { JobsService } from './jobs.service.js';

@Module({
  controllers: [JobsController],
  providers: [PrismaService, JobWorkerService, JobsService],
})
export class JobsModule {}
