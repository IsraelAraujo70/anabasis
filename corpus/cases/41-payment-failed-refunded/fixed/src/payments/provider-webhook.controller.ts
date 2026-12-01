import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

/**
 * Events from the payment provider. The provider retries until it gets a 2xx,
 * so an event can arrive twice.
 */
interface ProviderEvent {
  type: 'payment.captured' | 'payment.declined';
  paymentId: string;
}

@Controller('webhooks/provider')
export class ProviderWebhookController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: ProviderEvent) {
    if (event.type === 'payment.captured') {
      await this.payments.capture(event.paymentId);
    } else {
      await this.payments.decline(event.paymentId);
    }
    return { received: true };
  }
}
