import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { BookingsController } from './bookings.controller.js';
import { BookingsService } from './bookings.service.js';
import { CompleteStaysCron } from './complete-stays.cron.js';
import { PaymentGateway } from './payment-gateway.js';
import { PaymentWebhookController } from './payment-webhook.controller.js';

@Module({
  imports: [PrismaModule],
  controllers: [BookingsController, PaymentWebhookController],
  providers: [BookingsService, PaymentGateway, CompleteStaysCron],
})
export class BookingsModule {}
