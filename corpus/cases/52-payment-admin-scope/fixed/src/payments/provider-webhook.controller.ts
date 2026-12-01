import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

/**
 * Events from the payment provider. It retries until it gets a 2xx, so a
 * slow retry of an old event can land after newer ones.
 */
interface ProviderEvent {
  type: 'charge.succeeded' | 'charge.failed';
  providerRef: string;
}

@Controller('webhooks/provider')
export class ProviderWebhookController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: ProviderEvent) {
    switch (event.type) {
      case 'charge.succeeded':
        await this.prisma.payment.updateMany({
          where: { providerRef: event.providerRef, status: 'PENDING' },
          data: { status: 'PAID' },
        });
        break;
      case 'charge.failed':
        // The charge never went through: the payment failed, unless it was
        // settled since (a slow retry of an old event).
        await this.prisma.payment.updateMany({
          where: { providerRef: event.providerRef, status: 'PENDING' },
          data: { status: 'FAILED' },
        });
        break;
    }
    return { received: true };
  }
}
