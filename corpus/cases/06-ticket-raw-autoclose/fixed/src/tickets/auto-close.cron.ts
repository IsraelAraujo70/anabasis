import { Injectable } from '@nestjs/common';
import { Cron, CronExpression } from '@nestjs/schedule';
import { PrismaService } from '../prisma/prisma.service.js';

const WEEK_MS = 7 * 24 * 60 * 60 * 1000;

@Injectable()
export class AutoCloseCron {
  constructor(private readonly prisma: PrismaService) {}

  /**
   * Closes tickets that are waiting on the customer or resolved and that
   * nobody touched for a week. One statement, because the table is large.
   */
  @Cron(CronExpression.EVERY_HOUR)
  async closeIdleTickets(): Promise<number> {
    const { count } = await this.prisma.ticket.updateMany({
      where: { status: { in: ['WAITING_ON_CUSTOMER', 'RESOLVED'] }, updatedAt: { lt: new Date(Date.now() - WEEK_MS) } },
      data: { status: 'CLOSED' },
    });
    return count;
  }
}
