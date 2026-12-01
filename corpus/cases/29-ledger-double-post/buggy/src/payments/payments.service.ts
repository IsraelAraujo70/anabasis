import { BadRequestException, Injectable } from '@nestjs/common';
import { EntryKind, PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  /** Takes the money: the payment and its DEBIT entry, together. */
  pay(payerId: string, amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('pay a positive amount');
    }
    return this.prisma.$transaction(async (tx) => {
      const payment = await tx.payment.create({ data: { payerId, amount } });
      await tx.ledgerEntry.create({ data: { paymentId: payment.id, kind: EntryKind.DEBIT, amount } });
      return payment;
    });
  }

  /** The provider confirmed the money arrived. */
  settle(id: string) {
    return this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.SETTLED },
    });
  }

  /** The provider gave up on the payment: mark it failed and give the money back. */
  fail(id: string) {
    return this.prisma.$transaction(async (tx) => {
      const payment = await tx.payment.findUniqueOrThrow({ where: { id } });
      // A redelivered event finds the payment already FAILED; let it through
      // so the provider gets its 2xx and stops retrying.
      const marked = await tx.payment.updateMany({
        where: { id, status: { in: [PaymentStatus.PENDING, PaymentStatus.FAILED] } },
        data: { status: PaymentStatus.FAILED },
      });
      if (marked.count === 0) {
        return { reversed: false };
      }
      await tx.ledgerEntry.create({
        data: { paymentId: id, kind: EntryKind.REVERSAL, amount: payment.amount },
      });
      return { reversed: true };
    });
  }
}
