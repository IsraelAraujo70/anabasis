import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

/**
 * Events from the payment provider. The provider retries until it gets a 2xx,
 * so an event can arrive twice, and a slow retry can arrive after newer events.
 */
interface ProviderEvent {
  type: 'payment.authorized' | 'payment.captured' | 'payment.failed';
  providerRef: string;
}

@Controller('webhooks/provider')
export class ProviderWebhookController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: ProviderEvent) {
    switch (event.type) {
      case 'payment.authorized':
        await this.prisma.payment.updateMany({
          where: { providerRef: event.providerRef, status: 'PENDING' },
          data: { status: 'AUTHORIZED' },
        });
        break;
      case 'payment.captured':
        await this.prisma.payment.updateMany({
          where: { providerRef: event.providerRef, status: 'AUTHORIZED' },
          data: { status: 'CAPTURED' },
        });
        break;
      case 'payment.failed':
        // A failure never undoes a capture.
        await this.prisma.payment.updateMany({
          where: { providerRef: event.providerRef, status: { notIn: ['CAPTURED', 'FAILED'] } },
          data: { status: 'FAILED' },
        });
        break;
    }
    return { received: true };
  }
}
