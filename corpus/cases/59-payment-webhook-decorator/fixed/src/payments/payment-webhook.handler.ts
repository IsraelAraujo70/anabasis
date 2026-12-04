import { ConflictException, Injectable } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { WebhookHandler } from '../webhooks/webhook-decorator.js';

export interface PaymentSettledEvent {
  paymentId: string;
}

@Injectable()
export class PaymentWebhookHandler {
  constructor(private readonly prisma: PrismaService) {}

  @WebhookHandler('payment.settled')
  async onSettled(event: PaymentSettledEvent) {
    const payment = await this.prisma.payment.findUniqueOrThrow({
      where: { id: event.paymentId },
    });
    if (payment.status !== PaymentStatus.AUTHORIZED) {
      return;
    }
    const updated = await this.prisma.payment.updateMany({
      where: { id: event.paymentId, status: payment.status },
      data: { status: PaymentStatus.SETTLED },
    });
    if (updated.count === 0) {
      throw new ConflictException(`payment ${event.paymentId} status changed concurrently`);
    }
  }
}
