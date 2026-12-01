import { Body, Controller, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface CheckoutBody {
  paymentId: string;
  orderRef: string;
  amount: number;
  storeCredit: number;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  checkout(@Body() body: CheckoutBody) {
    return this.payments.checkout(body.paymentId, body.orderRef, body.amount, body.storeCredit);
  }
}
