import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { PaymentsService } from '@shop/payments';

export interface ParcelEvent {
  type: 'parcel.dispatched';
  paymentId: string;
}

/** The warehouse posts here, at least once, when a parcel leaves. */
@Controller('warehouse')
export class WarehouseController {
  constructor(private readonly payments: PaymentsService) {}

  @Post('events')
  @HttpCode(200)
  async handle(@Body() event: ParcelEvent) {
    await this.payments.capture(event.paymentId);
    return { received: true };
  }
}
