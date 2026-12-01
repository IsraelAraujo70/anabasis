import { Body, Controller, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface PayBody {
  payerId: string;
  amount: number;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  pay(@Body() body: PayBody) {
    return this.payments.pay(body.payerId, body.amount);
  }
}
