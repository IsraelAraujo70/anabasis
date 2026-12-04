import { Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class AuditWriter {
  constructor(private readonly prisma: PrismaService) {}

  record(orderId: string, event: string, externalRef: string | undefined, detail: string) {
    return this.prisma.auditLog.create({
      data: { orderId, event, externalRef, detail },
    });
  }

  /** Stamps the untracked `syncedAt` column once the webhook accepts the event. */
  markSynced(orderId: string) {
    return this.prisma.order.update({
      where: { id: orderId },
      data: { syncedAt: new Date() },
    });
  }
}
