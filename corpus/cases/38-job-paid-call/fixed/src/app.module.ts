import { BullModule } from '@nestjs/bullmq';
import { Module } from '@nestjs/common';
import { JobsModule } from './jobs/jobs.module.js';

@Module({
  imports: [
    BullModule.forRoot({ connection: { host: process.env.REDIS_HOST ?? 'localhost', port: 6379 } }),
    JobsModule,
  ],
})
export class AppModule {}
