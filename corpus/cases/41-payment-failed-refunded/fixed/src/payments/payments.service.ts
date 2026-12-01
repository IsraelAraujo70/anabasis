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
  decline(id: string) {
    // Both writes commit together or not at all: a crash between them would
    // leave a failed payment whose credit never goes back.
    return this.prisma.$transaction(async (tx) => {
      const failed = await tx.payment.updateMany({
        where: { id, status: PaymentStatus.PENDING },
        data: { status: PaymentStatus.FAILED },
      });
      if (failed.count === 0) return;
      await tx.refund.create({ data: { paymentId: id } });
    });
  }
}
