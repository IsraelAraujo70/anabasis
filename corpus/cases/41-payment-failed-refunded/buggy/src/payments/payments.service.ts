import { Injectable } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  /** Holds the customer's credit and waits for the provider. */
  start(orderRef: string, amountCents: number) {
    return this.prisma.payment.create({ data: { orderRef, amountCents } });
  }

  capture(id: string) {
    return this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.CAPTURED },
    });
  }

  /** The provider declined: the payment fails and the held credit goes back. */
  async decline(id: string) {
    const failed = await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.FAILED },
    });
    if (failed.count === 0) return;
    await this.prisma.refund.create({ data: { paymentId: id } });
  }
}
