import { Body, Controller, HttpCode, Logger, Post } from '@nestjs/common';
import { type PaymentEvent, PaymentsService } from '../payments/payments.service.js';

/** The card provider posts here, at least once and in any order. */
@Controller('webhooks')
export class WebhooksController {
  private readonly logger = new Logger(WebhooksController.name);

  constructor(private readonly payments: PaymentsService) {}

  @Post('payments')
  @HttpCode(200)
  async handle(@Body() event: PaymentEvent) {
    this.logger.log({ msg: 'provider event', paymentId: event.paymentId, type: event.type });
    switch (event.type) {
      case 'payment.authorized':
        await this.payments.advance(event, 'AUTHORIZED');
        break;
      case 'payment.failed':
        await this.payments.advance(event, 'FAILED');
        break;
      case 'payment.captured':
        await this.payments.advance(event, 'CAPTURED');
        break;
    }
    return { received: true };
  }
}
