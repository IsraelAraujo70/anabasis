import { Injectable } from '@nestjs/common';
import { Cron, CronExpression } from '@nestjs/schedule';
import { PrismaService } from '../prisma/prisma.service.js';

const PERIOD_MS = 30 * 24 * 60 * 60 * 1000;

@Injectable()
export class BillingCron {
  constructor(private readonly prisma: PrismaService) {}

  /** Trials that ran out become paying subscriptions. */
  @Cron(CronExpression.EVERY_HOUR)
  async endTrials(): Promise<number> {
    const { count } = await this.prisma.subscription.updateMany({
      where: { status: 'TRIALING', currentPeriodEnd: { lt: new Date() } },
      data: { status: 'ACTIVE' },
    });
    return count;
  }

  /** Invoices every active subscription whose period ended, once per period. */
  @Cron(CronExpression.EVERY_HOUR)
  async invoiceDueSubscriptions(): Promise<number> {
    const due = await this.prisma.subscription.findMany({
      where: { status: 'ACTIVE', currentPeriodEnd: { lt: new Date() } },
    });
    let invoiced = 0;
    for (const subscription of due) {
      const periodEnd = subscription.currentPeriodEnd;
      invoiced += await this.prisma.$transaction(async (tx) => {
        // Advancing the period first makes a second run skip this one.
        const { count } = await tx.subscription.updateMany({
          where: { id: subscription.id, status: 'ACTIVE', currentPeriodEnd: periodEnd },
          data: { currentPeriodEnd: new Date(periodEnd.getTime() + PERIOD_MS) },
        });
        if (count === 0) return 0;
        await tx.invoice.create({
          data: { subscriptionId: subscription.id, amountCents: subscription.priceCents, periodEnd },
        });
        return 1;
      });
    }
    return invoiced;
  }
}
