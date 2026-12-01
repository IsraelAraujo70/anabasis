import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';

interface CreateOrderBody {
  customerId: string;
  totalCents: number;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: CreateOrderBody) {
    return this.orders.create(body.customerId, body.totalCents);
  }

  /** Called by the payment provider's webhook relay once the charge settles. */
  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.orders.pay(id);
  }

  @Post(':id/ship')
  ship(@Param('id') id: string) {
    return this.orders.ship(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }

  @Post(':id/deliver')
  deliver(@Param('id') id: string) {
    return this.orders.deliver(id);
  }
}
