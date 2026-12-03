import { Body, Controller, Param, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post('accounts')
  createAccount(@Body() body: { owner: string }) {
    return this.payments.createAccount(body.owner);
  }

  @Post('accounts/:accountId/freeze')
  freezeAccount(@Param('accountId') accountId: string) {
    return this.payments.freezeAccount(accountId);
  }

  @Post('accounts/:accountId/payments')
  createPayment(@Param('accountId') accountId: string, @Body() body: { amountCents: number }) {
    return this.payments.createPayment(accountId, body.amountCents);
  }

  @Post(':id/authorize')
  authorize(@Param('id') id: string) {
    return this.payments.authorize(id);
  }

  @Post('accounts/:accountId/payments/:id/capture')
  capture(
    @Param('accountId') accountId: string,
    @Param('id') id: string,
    @Body() body?: { merchantId?: string },
  ) {
    return this.payments.capture(accountId, id, body?.merchantId);
  }

  @Post(':id/void')
  voidPayment(@Param('id') id: string) {
    return this.payments.voidPayment(id);
  }
}
