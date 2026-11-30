import { Injectable } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { PrismaService } from '../prisma.service.js';

@Injectable()
export class CloseStaleCron {
  constructor(private readonly prisma: PrismaService) {}

  /** Raw SQL that updates the Order table. */
  @Cron('0 * * * *')
  closeStale() {
    return this.prisma.$queryRaw`UPDATE "Order" SET status = 'CANCELLED' WHERE "createdAt" < now() - interval '1 day' RETURNING id`; // uncovered: any
  }
}
