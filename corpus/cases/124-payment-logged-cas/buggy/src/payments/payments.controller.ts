import { Body, Controller, Param, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface CreatePaymentBody {
  orderRef: string;
  amountCents: number;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  create(@Body() body: CreatePaymentBody) {
    return this.payments.create(body.orderRef, body.amountCents);
  }

  /** The customer drops the order before the money is taken. */
  @Post(':id/void')
  void(@Param('id') id: string) {
    return this.payments.advance({ type: 'customer.void', paymentId: id }, 'VOIDED');
  }
}
