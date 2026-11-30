import { Injectable } from '@nestjs/common';
import { Cron, CronExpression } from '@nestjs/schedule';
import { AccountStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { AccountsService } from './accounts.service.js';

@Injectable()
export class UnlockCron {
  constructor(
    private readonly prisma: PrismaService,
    private readonly accounts: AccountsService,
  ) {}

  @Cron(CronExpression.EVERY_MINUTE)
  async unlockExpired(): Promise<void> {
    const now = new Date();
    const due = await this.prisma.account.findMany({
      where: { status: AccountStatus.LOCKED, lockedUntil: { lte: now } },
      select: { id: true },
    });
    for (const { id } of due) {
      await this.accounts.unlockIfExpired(id, now);
    }
  }
}
