import { ConflictException, Injectable } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  async create(orderId: string, amountCents: number) {
    return this.prisma.payment.create({
      data: { orderId, amountCents },
    });
  }

  async authorize(id: string) {
    const updated = await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.AUTHORIZED },
    });
    if (updated.count === 0) {
      throw new ConflictException(`payment ${id} cannot be authorized`);
    }
    return updated;
  }

  async refund(id: string) {
    const updated = await this.prisma.payment.updateMany({
      where: {
        id,
        status: { in: [PaymentStatus.AUTHORIZED, PaymentStatus.SETTLED] },
      },
      data: { status: PaymentStatus.REFUNDED },
    });
    if (updated.count === 0) {
      throw new ConflictException(`payment ${id} cannot be refunded`);
    }
    return updated;
  }
}
