import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';

interface CreateOrderBody {
  code: string;
  remaining: number;
}

interface QuantityBody {
  quantity: number;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: CreateOrderBody) {
    return this.orders.create(body.code, body.remaining);
  }

  @Post(':id/restock')
  restock(@Param('id') id: string, @Body() body: QuantityBody) {
    return this.orders.restock(id, body.quantity);
  }

  @Post(':id/allocate')
  allocate(@Param('id') id: string, @Body() body: QuantityBody) {
    return this.orders.allocate(id, body.quantity);
  }
}
