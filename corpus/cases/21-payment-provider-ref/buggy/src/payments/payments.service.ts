import { ConflictException, Injectable } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { PaymentProvider } from './payment-provider.js';

@Injectable()
export class PaymentsService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly provider: PaymentProvider,
  ) {}

  create(orderRef: string, amountCents: number) {
    return this.prisma.payment.create({ data: { orderRef, amountCents } });
  }

  /** Sends the charge to the provider, once. */
  async submit(id: string) {
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id } });
    const claimed = await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.CREATED },
      data: { status: PaymentStatus.SUBMITTING },
    });
    if (claimed.count === 0) {
      throw new ConflictException(`payment ${id} was already submitted`);
    }
    const { ref } = await this.provider.charge(payment.id, payment.amountCents);
    // A decline may already be in by now: do not hide it behind PROCESSING.
    await this.prisma.payment.updateMany({
      where: { id, status: { not: PaymentStatus.FAILED } },
      data: { status: PaymentStatus.PROCESSING, providerRef: ref },
    });
    return { id, providerRef: ref };
  }
}
