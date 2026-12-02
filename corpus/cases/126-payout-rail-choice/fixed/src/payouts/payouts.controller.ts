import { Body, Controller, Param, Post } from '@nestjs/common';
import type { PayoutRail } from '../generated/prisma/enums.js';
import { PayoutsService } from './payouts.service.js';

interface CreatePayoutBody {
  accountRef: string;
  amountCents: number;
  rail: PayoutRail;
}

@Controller('payouts')
export class PayoutsController {
  constructor(private readonly payouts: PayoutsService) {}

  @Post()
  create(@Body() body: CreatePayoutBody) {
    return this.payouts.create(body.accountRef, body.amountCents, body.rail);
  }

  @Post(':id/send')
  send(@Param('id') id: string) {
    return this.payouts.send(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.payouts.cancel(id);
  }

  /** The finance team feeds the nightly bank statement, one arrived payout at a time. */
  @Post(':id/arrived')
  arrived(@Param('id') id: string) {
    return this.payouts.settleFromStatement(id);
  }
}
