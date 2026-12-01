import { ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '@shop/db';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  create(orderId: string, amountCents: number) {
    return this.prisma.payment.create({ data: { orderId, amountCents } });
  }

  async authorize(id: string) {
    const moved = await this.prisma.payment.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'AUTHORIZED' },
    });
    if (moved.count === 0) throw new ConflictException(`payment ${id} is not pending`);
  }

  /** Takes the held funds. The warehouse calls this when the parcel leaves. */
  async capture(id: string) {
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id } });
    if (payment.status !== 'AUTHORIZED') {
      throw new ConflictException(`payment ${id} is ${payment.status}; only an authorized payment is captured`);
    }
    const moved = await this.prisma.payment.updateMany({
      where: { id, status: 'AUTHORIZED' },
      data: { status: 'CAPTURED' },
    });
    if (moved.count === 0) throw new ConflictException(`payment ${id} changed while it was being captured`);
  }

  /** Releases the hold. The customer cancels the order before it ships. */
  async void(id: string) {
    const moved = await this.prisma.payment.updateMany({
      where: { id, status: { in: ['PENDING', 'AUTHORIZED'] } },
      data: { status: 'VOIDED' },
    });
    if (moved.count === 0) throw new ConflictException(`payment ${id} can no longer be voided`);
  }

  async refund(id: string) {
    const moved = await this.prisma.payment.updateMany({
      where: { id, status: 'CAPTURED' },
      data: { status: 'REFUNDED' },
    });
    if (moved.count === 0) throw new ConflictException(`payment ${id} is not captured`);
  }
}
