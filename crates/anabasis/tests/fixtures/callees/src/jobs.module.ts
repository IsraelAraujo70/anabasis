import { Module } from '@nestjs/common';
import { JobsController } from './jobs.controller.js';
import { PrismaService } from './prisma.service.js';
import { DoneWorker, FailWorker } from './workers.js';

@Module({
  controllers: [JobsController],
  providers: [PrismaService, DoneWorker, FailWorker],
})
export class JobsModule {}
