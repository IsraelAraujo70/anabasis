import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

interface PaymentEvent {
  type: 'payment.succeeded' | 'payment.failed';
  orderId: string;
}

interface CarrierEvent {
  type: 'parcel.in_transit' | 'parcel.delivered';
  orderId: string;
}

/** Providers deliver each event at least once and in no particular order. */
@Controller('webhooks')
export class WebhooksController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('payments')
  @HttpCode(200)
  async payment(@Body() event: PaymentEvent) {
    if (event.type === 'payment.succeeded') {
      await this.prisma.order.updateMany({
        where: { id: event.orderId, status: OrderStatus.PENDING },
        data: { status: OrderStatus.PAID },
      });
    }
    return { received: true };
  }

  @Post('carrier')
  @HttpCode(200)
  async carrier(@Body() event: CarrierEvent) {
    if (event.type === 'parcel.delivered') {
      await this.prisma.order.updateMany({
        where: { id: event.orderId, status: OrderStatus.SHIPPED },
        data: { status: OrderStatus.DELIVERED },
      });
    }
    return { received: true };
  }
}
