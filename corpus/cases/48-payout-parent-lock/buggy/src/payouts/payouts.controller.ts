import { Body, Controller, Param, Post } from '@nestjs/common';
import { PayoutsService } from './payouts.service.js';

interface ReceiveBody {
  amount: number;
}

interface PlanBody {
  recipientId: string;
  amount: number;
}

@Controller()
export class PayoutsController {
  constructor(private readonly payouts: PayoutsService) {}

  @Post('transfers')
  receive(@Body() body: ReceiveBody) {
    return this.payouts.receive(body.amount);
  }

  @Post('transfers/:id/payouts')
  plan(@Param('id') transferId: string, @Body() body: PlanBody) {
    return this.payouts.plan(transferId, body.recipientId, body.amount);
  }

  @Post('payouts/:id/send')
  send(@Param('id') id: string) {
    return this.payouts.send(id);
  }

  @Post('payouts/:id/cancel')
  cancel(@Param('id') id: string) {
    return this.payouts.cancel(id);
  }
}
