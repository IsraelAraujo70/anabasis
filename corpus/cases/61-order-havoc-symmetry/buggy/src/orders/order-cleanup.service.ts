import { Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrderCleanupService {
  constructor(private readonly prisma: PrismaService) {}

  purgeExpired(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.deleteMany({ where: { id, note: 'expired' } }),
    );
  }

  purgeCancelled(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.deleteMany({ where: { id, note: 'cancelled' } }),
    );
  }

  purgeArchived(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.deleteMany({ where: { id, note: 'archived' } }),
    );
  }

  purgeDuplicate(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.deleteMany({ where: { id, note: 'duplicate' } }),
    );
  }

  purgeStale(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.deleteMany({ where: { id, note: 'stale' } }),
    );
  }

  purgeTest(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.deleteMany({ where: { id, note: 'test' } }),
    );
  }
}
