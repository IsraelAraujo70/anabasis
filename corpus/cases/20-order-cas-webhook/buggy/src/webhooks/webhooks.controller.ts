import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { OrdersService } from '../orders/orders.service.js';

export interface FulfilmentEvent {
  type: 'payment.succeeded' | 'parcel.shipped' | 'parcel.delivered';
  orderId: string;
}

/** The payment provider and the carrier post here, at least once and in any order. */
@Controller('webhooks')
export class WebhooksController {
  constructor(private readonly orders: OrdersService) {}

  @Post('fulfilment')
  @HttpCode(200)
  async handle(@Body() event: FulfilmentEvent) {
    switch (event.type) {
      case 'payment.succeeded':
        await this.orders.advance(event.orderId, 'PAID');
        break;
      case 'parcel.shipped':
        await this.orders.advance(event.orderId, 'SHIPPED');
        break;
      case 'parcel.delivered':
        await this.orders.advance(event.orderId, 'DELIVERED');
        break;
    }
    return { received: true };
  }
}
