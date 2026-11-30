import { ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
import { PaymentGateway } from './payment-gateway.js';

export interface NewBooking {
  guestId: string;
  roomId: string;
  checkIn: Date;
  checkOut: Date;
  amountCents: number;
}

@Injectable()
export class BookingsService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly gateway: PaymentGateway,
  ) {}

  create(booking: NewBooking) {
    return this.prisma.booking.create({
      data: {
        guestId: booking.guestId,
        roomId: booking.roomId,
        checkIn: booking.checkIn,
        checkOut: booking.checkOut,
        amountCents: booking.amountCents,
      },
    });
  }

  /** Starts payment. The provider confirms later through the payment webhook. */
  async checkout(id: string) {
    const booking = await this.prisma.booking.findUniqueOrThrow({ where: { id } });
    if (booking.status !== 'PENDING') {
      throw new ConflictException(`booking ${id} is ${booking.status}`);
    }
    const intent = await this.gateway.createIntent(booking.id, booking.amountCents);
    const { count } = await this.prisma.booking.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'AWAITING_PAYMENT', paymentIntentId: intent.id },
    });
    if (count === 0) throw new ConflictException(`booking ${id} changed during checkout`);
    return { clientSecret: intent.clientSecret };
  }

  /** Free cancellation, as long as the guest has not started paying. */
  async cancel(id: string) {
    const { count } = await this.prisma.booking.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'CANCELLED' },
    });
    if (count === 0) throw new ConflictException(`booking ${id} can no longer be cancelled`);
  }
}
