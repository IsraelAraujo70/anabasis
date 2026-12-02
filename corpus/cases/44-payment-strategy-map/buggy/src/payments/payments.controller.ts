import { Body, Controller, Param, Post } from '@nestjs/common';
import type { PaymentMethod } from '../generated/prisma/enums.js';
import { PaymentsService } from './payments.service.js';

interface CreatePaymentBody {
  orderRef: string;
  amountCents: number;
  method: PaymentMethod;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  create(@Body() body: CreatePaymentBody) {
    return this.payments.create(body.orderRef, body.amountCents, body.method);
  }

  /** The warehouse ships the order. */
  @Post(':id/capture')
  capture(@Param('id') id: string) {
    return this.payments.capture(id);
  }

  @Post(':id/void')
  void(@Param('id') id: string) {
    return this.payments.void(id);
  }
}
