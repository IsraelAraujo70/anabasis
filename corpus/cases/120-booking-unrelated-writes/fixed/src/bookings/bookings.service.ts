import { ConflictException, Injectable } from '@nestjs/common';
import { groupBy } from '../common/collections.js';
import { PageQuery } from '../common/page-query.js';
import { BookingStatus } from '../generated/prisma/enums.js';
import { MetricsService } from '../metrics/metrics.service.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class BookingsService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly metrics: MetricsService,
  ) {}

  /** Holds a room for a guest until the deposit is paid. */
  hold(guestId: string, roomId: string, nights: number) {
    return this.prisma.booking.create({ data: { guestId, roomId, nights } });
  }

  /** A page of bookings, newest first, grouped by status. */
  async list(query: Partial<PageQuery>) {
    const page = new PageQuery(query);
    const bookings = await this.prisma.booking.findMany({
      orderBy: { createdAt: 'desc' },
      skip: page.offset(),
      take: page.size,
    });
    return groupBy(bookings, (booking) => booking.status);
  }

  /** The deposit was paid: a held room becomes a booking. */
  async confirm(id: string) {
    const booking = await this.prisma.transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Booking" WHERE id = ${id} FOR UPDATE`;
      const held = await tx.booking.findUniqueOrThrow({ where: { id } });
      if (held.status !== BookingStatus.HELD) {
        throw new ConflictException(`booking ${id} is ${held.status}; only a held room can be confirmed`);
      }
      return tx.booking.update({ where: { id }, data: { status: BookingStatus.CONFIRMED } });
    });
    this.metrics.increment('booking.confirmed');
    return booking;
  }

  /** The guest gives the room back, held or booked. */
  cancel(id: string) {
    return this.prisma.transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Booking" WHERE id = ${id} FOR UPDATE`;
      const booking = await tx.booking.findUniqueOrThrow({ where: { id } });
      if (booking.status !== BookingStatus.HELD && booking.status !== BookingStatus.CONFIRMED) {
        throw new ConflictException(`booking ${id} is ${booking.status}; it cannot be cancelled`);
      }
      return tx.booking.update({ where: { id }, data: { status: BookingStatus.CANCELLED } });
    });
  }
}
