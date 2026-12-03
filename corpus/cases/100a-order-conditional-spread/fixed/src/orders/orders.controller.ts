import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: { customerId: string; totalCents: number }) {
    return this.orders.create(body.customerId, body.totalCents);
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.orders.pay(id);
  }

  @Post(':id/fulfill')
  fulfill(
    @Param('id') id: string,
    @Body() body: { markShipped: boolean; trackingCode?: string },
  ) {
    return this.orders.fulfill(id, body.markShipped, body.trackingCode);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }
}
