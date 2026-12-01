import { Controller } from '@nestjs/common';
import { EventPattern, Payload } from '@nestjs/microservices';
import { OrderStatus } from '../generated/prisma/enums.js';
import { BaseConsumer } from '../messaging/base.consumer.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { CarrierClient } from './carrier.client.js';
import { NotificationsClient } from './notifications.client.js';

/** Published by the orders service on the `order.paid` Kafka topic. */
export interface OrderPaid {
  orderId: string;
}

@Controller()
export class ShipmentConsumer extends BaseConsumer<OrderPaid> {
  constructor(
    private readonly prisma: PrismaService,
    private readonly carrier: CarrierClient,
    private readonly notifications: NotificationsClient,
  ) {
    super();
  }

  @EventPattern('order.paid')
  async onOrderPaid(@Payload() message: OrderPaid): Promise<void> {
    await this.consume(message);
  }

  /** Books a parcel, ships the order (which must still be PAID) and tells the customer. */
  protected async handle({ orderId }: OrderPaid): Promise<void> {
    const parcel = await this.carrier.book(orderId);
    await this.prisma.$transaction(async (tx) => {
      await tx.order.update({
        where: { id: orderId, status: OrderStatus.PAID },
        data: { status: OrderStatus.SHIPPED },
      });
      await tx.shipment.create({ data: { orderId, trackingCode: parcel.trackingCode } });
    });
    await this.notifications.orderShipped(orderId, parcel.trackingCode);
  }

  /**
   * Puts the order on hold for someone to look at, if it is still waiting to
   * ship: a redelivered message for an order already shipped or cancelled
   * fails too, and must leave it alone.
   */
  protected async onFailure({ orderId }: OrderPaid): Promise<void> {
    await this.prisma.order.updateMany({
      where: { id: orderId, status: OrderStatus.PAID },
      data: { status: OrderStatus.ON_HOLD },
    });
  }
}
