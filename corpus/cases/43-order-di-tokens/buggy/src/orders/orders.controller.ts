import { Body, Controller, Param, Post } from '@nestjs/common';
import type { Order } from '../generated/prisma/client.js';
import { OrdersService } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: { customerId: string; totalCents: number }): Promise<Order> {
    return this.orders.create(body);
  }

  @Post(':id/pay')
  pay(@Param('id') id: string): Promise<void> {
    return this.orders.pay(id);
  }

  @Post(':id/ship')
  ship(@Param('id') id: string): Promise<void> {
    return this.orders.ship(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string): Promise<void> {
    return this.orders.cancel(id);
  }
}
