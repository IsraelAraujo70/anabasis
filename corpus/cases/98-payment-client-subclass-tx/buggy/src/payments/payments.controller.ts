import { Body, Controller, Param, Post } from '@nestjs/common';
import { PaymentsService } from './payments.service.js';

interface AuthorizeBody {
  amount: number;
  gatewayRef: string;
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post()
  authorize(@Body() body: AuthorizeBody) {
    return this.payments.authorize(body.amount, body.gatewayRef);
  }

  @Post(':id/capture')
  capture(@Param('id') id: string) {
    return this.payments.capture(id);
  }

  @Post(':id/void')
  void(@Param('id') id: string) {
    return this.payments.void(id);
  }

  @Post(':id/refund')
  refund(@Param('id') id: string) {
    return this.payments.refund(id);
  }
}
