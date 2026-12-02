import { Module } from '@nestjs/common';
import { MetricsService } from '../metrics/metrics.service.js';
import { PrismaModule } from '../prisma/prisma.module.js';
import { WebhooksController } from '../webhooks/webhooks.controller.js';
import { BookingsController } from './bookings.controller.js';
import { BookingsService } from './bookings.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [BookingsController, WebhooksController],
  providers: [BookingsService, MetricsService],
})
export class BookingsModule {}
