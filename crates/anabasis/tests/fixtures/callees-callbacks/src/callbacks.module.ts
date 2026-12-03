import { Module } from '@nestjs/common';
import { CallbacksController } from './callbacks.controller.js';
import { PrismaService } from './prisma.service.js';
import { DoneWorker, FailWorker, WorkerHelper } from './worker.helper.js';

@Module({
  controllers: [CallbacksController],
  providers: [PrismaService, WorkerHelper, DoneWorker, FailWorker],
})
export class CallbacksModule {}
