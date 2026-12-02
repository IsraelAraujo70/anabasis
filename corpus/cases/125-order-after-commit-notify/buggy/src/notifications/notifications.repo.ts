import { Injectable } from '@nestjs/common';
import { Db } from '../database/db.js';

@Injectable()
export class NotificationsRepo {
  constructor(private readonly db: Db) {}

  create(orderId: string, kind: string) {
    return this.db.notification.create({ data: { orderId, kind } });
  }

  find(id: string) {
    return this.db.notification.findUniqueOrThrow({ where: { id } });
  }

  /** Counts a failed delivery; returns how many there have been. */
  async recordFailure(id: string): Promise<number> {
    const notification = await this.db.notification.update({
      where: { id },
      data: { attempts: { increment: 1 } },
    });
    return notification.attempts;
  }

  markSent(id: string) {
    return this.db.notification.update({ where: { id }, data: { sentAt: new Date() } });
  }

  /** Stamps the order once its customer has been told. */
  markOrderNotified(orderId: string) {
    return this.db.order.update({ where: { id: orderId }, data: { notifiedAt: new Date() } });
  }
}
