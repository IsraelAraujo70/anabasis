import { Body, Controller, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface StartPaymentBody {
  orderRef: string;
  amountCents: number;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  start(@Body() body: StartPaymentBody) {
    return this.payments.start(body.orderRef, body.amountCents);
  }
}
