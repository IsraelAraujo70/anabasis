import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { BillingWebhookController } from './billing-webhook.controller.js';
import { BillingCron } from './billing.cron.js';
import { SubscriptionsController } from './subscriptions.controller.js';
import { SubscriptionsService } from './subscriptions.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [SubscriptionsController, BillingWebhookController],
  providers: [SubscriptionsService, BillingCron],
})
export class SubscriptionsModule {}
