import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

/** Events from the payment provider about a charge it accepted. */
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
        await this.prisma.payment.updateMany({
          where: { providerRef: event.providerRef, status: 'PENDING' },
          data: { status: 'FAILED' },
        });
        break;
    }
    return { received: true };
  }
}
