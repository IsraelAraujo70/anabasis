import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import type { ChargeOutcome } from './gateway.client.js';
import { PaymentsService } from './payments.service.js';

/**
 * Events from the card gateway. It retries until it gets a 2xx, so an event
 * can arrive twice, and late.
 */
export interface GatewayEvent {
  paymentId: string;
  status: ChargeOutcome;
}

@Controller('webhooks/gateway')
export class GatewayWebhookController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  @HttpCode(200)
  async handle(@Body() event: GatewayEvent) {
    if (event.status === 'PAID') {
      await this.payments.settle(event.paymentId);
    } else {
      await this.payments.fail(event.paymentId);
    }
    return { received: true };
  }
}
