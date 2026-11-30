import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

interface PaymentEvent {
  type: 'payment_intent.succeeded' | 'payment_intent.payment_failed';
  intentId: string;
}

/** The provider retries until it gets a 2xx, so handling an event twice must be harmless. */
@Controller('webhooks/payments')
export class PaymentWebhookController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: PaymentEvent) {
    if (event.type === 'payment_intent.succeeded') {
      await this.prisma.booking.updateMany({
        where: { paymentIntentId: event.intentId, status: 'AWAITING_PAYMENT' },
        data: { status: 'CONFIRMED' },
      });
    }
    return { received: true };
  }
}
