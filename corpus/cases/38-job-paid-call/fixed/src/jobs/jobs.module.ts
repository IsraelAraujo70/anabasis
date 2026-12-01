import { BullModule } from '@nestjs/bullmq';
import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { GeocodeProcessor } from './geocode.processor.js';
import { GeocoderClient } from './geocoder.client.js';
import { JobsController } from './jobs.controller.js';
import { GEOCODE_QUEUE } from './jobs.queue.js';
import { JobsService } from './jobs.service.js';

@Module({
  imports: [PrismaModule, BullModule.registerQueue({ name: GEOCODE_QUEUE })],
  controllers: [JobsController],
  providers: [JobsService, GeocodeProcessor, GeocoderClient],
})
export class JobsModule {}
