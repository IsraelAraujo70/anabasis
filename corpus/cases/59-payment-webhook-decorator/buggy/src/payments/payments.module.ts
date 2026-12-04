import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { PaymentWebhookHandler } from './payment-webhook.handler.js';
import { PaymentsController } from './payments.controller.js';
import { PaymentsService } from './payments.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [PaymentsController],
  providers: [PaymentsService, PaymentWebhookHandler],
  exports: [PaymentsService, PaymentWebhookHandler],
})
export class PaymentsModule {}
