import { Body, Controller, Param, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  create(@Body() body: { orderId: string; amountCents: number }) {
    return this.payments.create(body.orderId, body.amountCents);
  }

  @Post(':id/authorize')
  authorize(@Param('id') id: string) {
    return this.payments.authorize(id);
  }

  @Post(':id/refund')
  refund(@Param('id') id: string) {
    return this.payments.refund(id);
  }
}
