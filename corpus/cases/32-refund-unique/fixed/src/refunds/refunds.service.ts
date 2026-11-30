import { BadRequestException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class RefundsService {
  constructor(private readonly prisma: PrismaService) {}

  /** `refund.created`: the provider accepted a refund. A replay fails on the refund's unique key. */
  created(providerRefundId: string, paymentId: string, amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('refund a positive amount');
    }
    return this.prisma.refund.create({ data: { providerRefundId, paymentId, amount } });
  }

  /** `refund.succeeded`: the money went back; credit the customer's balance once. */
  async succeeded(providerRefundId: string) {
    const refund = await this.prisma.refund.findUniqueOrThrow({ where: { providerRefundId } });
    const credited = await this.prisma.credit.findFirst({ where: { providerRefundId } });
    if (credited) {
      return { credited: 0 };
    }
    // Two deliveries can both pass the check above before either inserts:
    // only the unique key on Credit makes the second insert a no-op.
    const { count } = await this.prisma.credit.createMany({
      data: [{ refundId: refund.id, providerRefundId, amount: refund.amount }],
      skipDuplicates: true,
    });
    return { credited: count };
  }
}
