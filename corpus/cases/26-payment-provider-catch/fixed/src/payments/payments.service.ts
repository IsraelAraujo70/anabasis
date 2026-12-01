import { BadGatewayException, ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
import { PaymentProvider } from './payment-provider.js';

@Injectable()
export class PaymentsService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly provider: PaymentProvider,
  ) {}

  create(orderRef: string, amountCents: number, providerRef: string) {
    return this.prisma.payment.create({ data: { orderRef, amountCents, providerRef } });
  }

  /** Asks the provider to charge a pending payment; its webhook settles it. */
  async charge(id: string) {
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id } });
    if (payment.status !== 'PENDING') {
      throw new ConflictException(`payment ${id} is ${payment.status}`);
    }
    try {
      await this.provider.charge(payment.providerRef, payment.amountCents);
    } catch (error) {
      // The provider did not confirm: give up on the payment, and void
      // whatever it may have taken. Only while it is still pending: the
      // provider's webhook may have settled it while the call was in flight.
      const failed = await this.prisma.payment.updateMany({
        where: { id, status: 'PENDING' },
        data: { status: 'FAILED' },
      });
      if (failed.count === 1) {
        await this.prisma.reversal.create({
          data: { paymentId: id, amountCents: payment.amountCents, reason: String(error) },
        });
      }
      throw new BadGatewayException('the payment provider did not confirm the charge');
    }
    return { requested: true };
  }
}
