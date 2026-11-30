import { Body, Controller, HttpCode, NotFoundException, Post } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

export interface ChargeEvent {
  type: 'charge.succeeded' | 'charge.failed';
  /** The provider's id for the charge. */
  providerRef: string;
  /** Our payment id, echoed back from the charge's metadata. */
  paymentId: string;
}

/** The provider posts the outcome of a charge here, at least once, and it may beat the answer to `charge`. */
@Controller('webhooks/provider')
export class ProviderWebhookController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: ChargeEvent) {
    switch (event.type) {
      case 'charge.succeeded':
        await this.settle(event, PaymentStatus.PAID);
        break;
      case 'charge.failed':
        await this.settle(event, PaymentStatus.FAILED);
        break;
    }
    return { received: true };
  }

  private async settle(event: ChargeEvent, to: PaymentStatus) {
    const settled = await this.prisma.payment.updateMany({
      where: { providerRef: event.providerRef, status: { in: [PaymentStatus.SUBMITTING, PaymentStatus.PROCESSING] } },
      data: { status: to },
    });
    if (settled.count === 0) {
      // Not ours, or not recorded yet: the provider retries until we answer 200.
      throw new NotFoundException(`no open payment for charge ${event.providerRef}`);
    }
  }
}
