import { BullModule } from '@nestjs/bullmq';
import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { CarrierEventsProcessor } from './carrier-events.processor.js';
import { CarrierWebhookController } from './carrier-webhook.controller.js';
import { ShipmentsController } from './shipments.controller.js';

@Module({
  imports: [PrismaModule, BullModule.registerQueue({ name: 'carrier-events' })],
  controllers: [ShipmentsController, CarrierWebhookController],
  providers: [CarrierEventsProcessor],
})
export class ShipmentsModule {}
