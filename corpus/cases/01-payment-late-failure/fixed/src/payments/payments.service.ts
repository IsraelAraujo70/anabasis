import { ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  create(orderRef: string, amountCents: number, providerRef: string) {
    return this.prisma.payment.create({ data: { orderRef, amountCents, providerRef } });
  }

  /** Gives the money back for a captured payment. */
  async refund(id: string) {
    const { count } = await this.prisma.payment.updateMany({
      where: { id, status: 'CAPTURED' },
      data: { status: 'REFUNDED' },
    });
    if (count === 0) throw new ConflictException(`payment ${id} is not captured`);
  }
}
