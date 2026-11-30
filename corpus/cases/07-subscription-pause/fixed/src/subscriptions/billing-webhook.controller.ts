import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

interface BillingEvent {
  type: 'invoice.payment_failed' | 'invoice.paid';
  subscriptionId: string;
}

/** The card processor reports each invoice attempt, possibly more than once. */
@Controller('webhooks/billing')
export class BillingWebhookController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: BillingEvent) {
    if (event.type === 'invoice.payment_failed') {
      await this.prisma.subscription.updateMany({
        where: { id: event.subscriptionId, status: 'ACTIVE' },
        data: { status: 'PAST_DUE' },
      });
    } else {
      await this.prisma.subscription.updateMany({
        where: { id: event.subscriptionId, status: 'PAST_DUE' },
        data: { status: 'ACTIVE' },
      });
    }
    return { received: true };
  }
}
