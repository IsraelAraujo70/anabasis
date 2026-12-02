import { ConflictException, Injectable } from '@nestjs/common';
import type { PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { PAYMENT_PREDECESSORS } from './payment-transitions.js';

/** What moves a payment: a provider event, or the customer. */
export interface PaymentEvent {
  type: string;
  paymentId: string;
}

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  create(orderRef: string, amountCents: number) {
    return this.prisma.payment.create({ data: { orderRef, amountCents } });
  }

  /** Moves the event's payment to `to` when the table allows it from the status it has now. */
  async advance(event: PaymentEvent, to: PaymentStatus) {
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id: event.paymentId } });
    if (!PAYMENT_PREDECESSORS[to].includes(payment.status)) {
      throw new ConflictException(`payment ${event.paymentId} is ${payment.status}; it cannot become ${to}`);
    }
    const moved = await this.prisma.payment.updateMany({
      where: { id: event.paymentId, status: payment.status },
      data: { status: to },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payment ${event.paymentId} changed while it was being moved to ${to}`);
    }
    return { id: event.paymentId, from: payment.status, to };
  }
}
