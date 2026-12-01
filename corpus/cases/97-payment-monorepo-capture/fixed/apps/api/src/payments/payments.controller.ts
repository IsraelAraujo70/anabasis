import { Body, Controller, Param, Post } from '@nestjs/common';
import { PaymentsService } from '@shop/payments';

interface CreatePaymentBody {
  orderId: string;
  amountCents: number;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  create(@Body() body: CreatePaymentBody) {
    return this.payments.create(body.orderId, body.amountCents);
  }

  @Post(':id/authorize')
  authorize(@Param('id') id: string) {
    return this.payments.authorize(id);
  }

  /** The customer cancels the order. */
  @Post(':id/void')
  void(@Param('id') id: string) {
    return this.payments.void(id);
  }

  @Post(':id/refund')
  refund(@Param('id') id: string) {
    return this.payments.refund(id);
  }
}
