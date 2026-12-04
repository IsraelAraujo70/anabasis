import { Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrderCleanupService {
  constructor(private readonly prisma: PrismaService) {}

  purgeExpired(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.updateMany({ where: { id, note: null }, data: { note: 'expired' } }),
    );
  }

  purgeCancelled(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.updateMany({ where: { id, note: null }, data: { note: 'cancelled' } }),
    );
  }

  purgeArchived(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.updateMany({ where: { id, note: null }, data: { note: 'archived' } }),
    );
  }

  purgeDuplicate(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.updateMany({ where: { id, note: null }, data: { note: 'duplicate' } }),
    );
  }

  purgeStale(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.updateMany({ where: { id, note: null }, data: { note: 'stale' } }),
    );
  }

  purgeTest(id: string) {
    return this.prisma.$transaction((tx) =>
      tx.order.updateMany({ where: { id, note: null }, data: { note: 'test' } }),
    );
  }
}
