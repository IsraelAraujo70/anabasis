import { BadRequestException, Body, Controller, Post } from '@nestjs/common';
import { RefundsService } from './refunds.service.js';

/**
 * What the payment provider posts. It delivers each event at least once, and
 * retries a delivery that did not answer 2xx, so the same event may arrive
 * twice, also at the same time.
 */
type RefundEvent =
  | { type: 'refund.created'; providerRefundId: string; paymentId: string; amount: number }
  | { type: 'refund.succeeded'; providerRefundId: string };

@Controller('webhooks/refunds')
export class RefundsController {
  constructor(private readonly refunds: RefundsService) {}

  @Post()
  receive(@Body() event: RefundEvent) {
    switch (event.type) {
      case 'refund.created':
        return this.refunds.created(event.providerRefundId, event.paymentId, event.amount);
      case 'refund.succeeded':
        return this.refunds.succeeded(event.providerRefundId);
      default:
        throw new BadRequestException('unknown event');
    }
  }
}
