import { ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

const TRIAL_DAYS = 14;
const DAY_MS = 24 * 60 * 60 * 1000;

@Injectable()
export class SubscriptionsService {
  constructor(private readonly prisma: PrismaService) {}

  start(customerId: string, priceCents: number) {
    return this.prisma.subscription.create({
      data: { customerId, priceCents, currentPeriodEnd: new Date(Date.now() + TRIAL_DAYS * DAY_MS) },
    });
  }

  /** The customer takes a break: no invoices until they resume. */
  pause(id: string) {
    return this.prisma.subscription.update({
      where: { id, status: 'ACTIVE' },
      data: { status: 'PAUSED', pausedAt: new Date() },
    });
  }

  resume(id: string) {
    return this.prisma.subscription.update({
      where: { id, status: 'PAUSED' },
      data: { status: 'ACTIVE', pausedAt: null },
    });
  }

  async cancel(id: string) {
    const { count } = await this.prisma.subscription.updateMany({
      where: { id, status: { not: 'CANCELED' } },
      data: { status: 'CANCELED' },
    });
    if (count === 0) throw new ConflictException(`subscription ${id} is already canceled`);
  }
}
