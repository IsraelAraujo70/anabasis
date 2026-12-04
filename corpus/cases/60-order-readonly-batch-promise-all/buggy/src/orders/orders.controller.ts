import { Body, Controller, Get, Param, Post, Query } from '@nestjs/common';
import type { OrderStatus } from '../generated/prisma/enums.js';
import { OrdersService } from './orders.service.js';

interface CreateOrderBody {
  customerId: string;
  totalCents: number;
}

interface ShipOrderBody {
  customerId: string;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Get()
  findAll(@Query('status') status?: OrderStatus) {
    return this.orders.findAll(status);
  }

  @Get(':id/summary')
  summary(@Param('id') id: string) {
    return this.orders.summary(id);
  }

  @Post()
  create(@Body() body: CreateOrderBody) {
    return this.orders.create(body.customerId, body.totalCents);
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.orders.pay(id);
  }

  @Post(':id/ship')
  ship(@Param('id') id: string, @Body() body: ShipOrderBody) {
    return this.orders.ship(id, body.customerId);
  }

  @Post(':id/deliver')
  deliver(@Param('id') id: string) {
    return this.orders.deliver(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }
}
