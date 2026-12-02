import { Injectable } from '@nestjs/common';
import { DatabaseService } from '../database/database.service.js';
import { MailerClient } from './mailer.client.js';
import { NotificationsRepo } from './notifications.repo.js';

/** Deliveries tried before a message is given up on. */
const MAX_ATTEMPTS = 3;

@Injectable()
export class NotificationsService {
  constructor(
    private readonly database: DatabaseService,
    private readonly notifications: NotificationsRepo,
    private readonly mailer: MailerClient,
  ) {}

  /** Records the message about an order's change and delivers it once that commits. */
  orderChanged(orderId: string, kind: string) {
    return this.database.runTransaction(async () => {
      const notification = await this.notifications.create(orderId, kind);
      await this.database.afterCommit(async () => {
        void this.deliver(notification.id);
      });
    });
  }

  /**
   * Sends the message. A failure is counted, and the delivery tried again
   * once the count has committed, until it has failed `MAX_ATTEMPTS` times.
   */
  async deliver(id: string): Promise<void> {
    const notification = await this.notifications.find(id);
    try {
      await this.mailer.send(notification.orderId, notification.kind);
    } catch {
      await this.database.runTransaction(async () => {
        const attempts = await this.notifications.recordFailure(id);
        if (attempts < MAX_ATTEMPTS) {
          await this.database.afterCommit(async () => {
            void this.deliver(id);
          });
        }
      });
      return;
    }
    await this.notifications.markOrderNotified(notification.orderId);
    await this.notifications.markSent(id);
  }
}
