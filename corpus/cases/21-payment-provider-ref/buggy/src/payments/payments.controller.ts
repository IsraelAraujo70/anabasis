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

  @Post(':id/submit')
  submit(@Param('id') id: string) {
    return this.payments.submit(id);
  }
}
