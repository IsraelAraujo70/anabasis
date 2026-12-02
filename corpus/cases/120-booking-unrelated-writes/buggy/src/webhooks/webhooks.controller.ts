import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { BookingsService } from '../bookings/bookings.service.js';

export interface DepositEvent {
  type: 'deposit.succeeded' | 'deposit.failed';
  bookingId: string;
}

/** The payment provider posts here, at least once. */
@Controller('webhooks')
export class WebhooksController {
  constructor(private readonly bookings: BookingsService) {}

  @Post('deposits')
  @HttpCode(200)
  async deposit(@Body() event: DepositEvent) {
    if (event.type === 'deposit.succeeded') {
      await this.bookings.confirm(event.bookingId);
    }
    return { received: true };
  }
}
