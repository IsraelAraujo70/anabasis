import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { GatewayClient } from './gateway.client.js';
import { GatewayWebhookController } from './gateway-webhook.controller.js';
import { PaymentsController } from './payments.controller.js';
import { PaymentsService } from './payments.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [PaymentsController, GatewayWebhookController],
  providers: [PaymentsService, GatewayClient],
})
export class PaymentsModule {}
