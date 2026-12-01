import { Body, Controller, HttpCode, Param, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface CreatePaymentBody {
  orderRef: string;
  amountCents: number;
  providerRef: string;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  create(@Body() body: CreatePaymentBody) {
    return this.payments.create(body.orderRef, body.amountCents, body.providerRef);
  }

  @Post(':id/charge')
  @HttpCode(202)
  charge(@Param('id') id: string) {
    return this.payments.charge(id);
  }
}
