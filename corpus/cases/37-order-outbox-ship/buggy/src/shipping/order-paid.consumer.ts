import { Controller } from '@nestjs/common';
import { EventPattern, Payload } from '@nestjs/microservices';
import { PrismaService } from '../prisma/prisma.service.js';

/** An `OutboxMessage` row of topic `order.paid`, as the connector publishes it. */
export interface OrderPaidMessage {
  id: string;
  orderId: string;
}

@Controller()
export class OrderPaidConsumer {
  constructor(private readonly prisma: PrismaService) {}

  /** Books the parcel for a paid order. Kafka delivers at least once. */
  @EventPattern('order.paid')
  async onOrderPaid(@Payload() message: OrderPaidMessage): Promise<void> {
    await this.prisma.shipment.create({ data: { orderId: message.orderId } });
  }
}
