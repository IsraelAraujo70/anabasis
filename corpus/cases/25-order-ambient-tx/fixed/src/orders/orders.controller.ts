import { Body, Controller, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';

interface PlaceOrderBody {
  productId: string;
  quantity: number;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  place(@Body() body: PlaceOrderBody) {
    return this.orders.place(body.productId, body.quantity);
  }
}
