import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { PaymentsController } from './payments.controller.js';
import { PaymentsService } from './payments.service.js';
import { ProviderWebhookController } from './provider-webhook.controller.js';

@Module({
  imports: [PrismaModule],
  controllers: [PaymentsController, ProviderWebhookController],
  providers: [PaymentsService],
})
export class PaymentsModule {}
