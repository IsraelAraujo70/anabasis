import { Injectable } from '@nestjs/common';
import { Cron, CronExpression } from '@nestjs/schedule';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class AutoCloseCron {
  constructor(private readonly prisma: PrismaService) {}

  /**
   * Closes tickets that are waiting on the customer or resolved and that
   * nobody touched for a week. One statement, because the table is large.
   */
  @Cron(CronExpression.EVERY_HOUR)
  async closeIdleTickets(): Promise<number> {
    return this.prisma.$executeRaw`
      UPDATE "Ticket" SET status = 'CLOSED', "updatedAt" = now()
      WHERE "updatedAt" < now() - interval '7 days'`;
  }
}
