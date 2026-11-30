import { Injectable } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class CompleteStaysCron {
  constructor(private readonly prisma: PrismaService) {}

  /** Every night, bookings whose guests have checked out are done. */
  @Cron('0 3 * * *')
  async completeFinishedStays(): Promise<number> {
    const { count } = await this.prisma.booking.updateMany({
      where: { status: 'CONFIRMED', checkOut: { lt: new Date() } },
      data: { status: 'COMPLETED' },
    });
    return count;
  }
}
