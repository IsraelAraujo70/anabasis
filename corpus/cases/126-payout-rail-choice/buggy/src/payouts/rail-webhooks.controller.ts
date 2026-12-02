import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PayoutsService } from './payouts.service.js';

interface RailEvent {
  payoutId: string;
}

/** The payout provider posts here, at least once and in any order. */
@Controller('webhooks/payouts')
export class RailWebhooksController {
  constructor(private readonly payouts: PayoutsService) {}

  @Post('settled')
  @HttpCode(200)
  async settled(@Body() event: RailEvent) {
    await this.payouts.settle(event.payoutId);
    return { received: true };
  }

  @Post('returned')
  @HttpCode(200)
  async returned(@Body() event: RailEvent) {
    await this.payouts.giveBack(event.payoutId);
    return { received: true };
  }
}
