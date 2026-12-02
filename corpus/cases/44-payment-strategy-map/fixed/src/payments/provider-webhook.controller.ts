import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface AuthorizationEvent {
  paymentId: string;
  approved: boolean;
}

/** The payment provider posts its authorization answer here. */
@Controller('webhooks/payments')
export class ProviderWebhookController {
  constructor(private readonly payments: PaymentsService) {}

  @Post('authorization')
  @HttpCode(200)
  async authorization(@Body() event: AuthorizationEvent) {
    await this.payments.authorize(event.paymentId, event.approved);
    return { received: true };
  }
}
