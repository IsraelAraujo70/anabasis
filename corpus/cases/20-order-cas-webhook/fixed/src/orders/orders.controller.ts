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

  /** The customer gives up on the order before it leaves the warehouse. */
  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.advance(id, 'CANCELLED');
  }
}
