import { Controller, Param, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create() {
    return this.orders.create();
  }

  /** Called by the payment provider's webhook handler once the charge settles. */
  @Post(':id/paid')
  markPaid(@Param('id') id: string) {
    return this.orders.markPaid(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }
}
