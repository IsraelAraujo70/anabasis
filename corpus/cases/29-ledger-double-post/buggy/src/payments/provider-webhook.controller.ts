import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

/**
 * Events from the payment provider. The provider retries until it gets a 2xx,
 * so the same event can arrive twice, even while the first delivery is still
 * being handled.
 */
interface ProviderEvent {
  type: 'payment.settled' | 'payment.failed';
  paymentId: string;
}

@Controller('webhooks/provider')
export class ProviderWebhookController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: ProviderEvent) {
    switch (event.type) {
      case 'payment.settled':
        await this.payments.settle(event.paymentId);
        break;
      case 'payment.failed':
        await this.payments.fail(event.paymentId);
        break;
    }
    return { received: true };
  }
}
