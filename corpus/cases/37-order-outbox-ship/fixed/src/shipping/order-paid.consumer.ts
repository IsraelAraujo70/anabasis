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
    await this.prisma.$transaction(async (tx) => {
      // The marker and the parcel commit together. A second delivery of the
      // same message waits on the marker's unique index, then inserts nothing.
      const marked = await tx.processedMessage.createMany({
        data: [{ messageId: message.id }],
        skipDuplicates: true,
      });
      if (marked.count === 0) return;
      await tx.shipment.create({ data: { orderId: message.orderId } });
    });
  }
}
