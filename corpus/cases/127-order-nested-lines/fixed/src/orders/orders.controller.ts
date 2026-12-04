import { Body, Controller, Param, Post } from '@nestjs/common';
import type { CreateOrderLineInput } from './orders.repo.js';
import { OrdersService } from './orders.service.js';

interface CreateOrderBody {
  customerId: string;
  totalCents: number;
  lines: CreateOrderLineInput[];
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: CreateOrderBody) {
    return this.orders.create(body.customerId, body.totalCents, body.lines);
  }

  @Post(':id/lines')
  addLines(@Param('id') id: string, @Body() body: { lines: CreateOrderLineInput[] }) {
    return this.orders.addLines(id, body.lines);
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.orders.pay(id);
  }

  @Post(':id/ship')
  ship(@Param('id') id: string) {
    return this.orders.ship(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string, @Body() body: { reason: string }) {
    return this.orders.cancel(id, body.reason);
  }
}
