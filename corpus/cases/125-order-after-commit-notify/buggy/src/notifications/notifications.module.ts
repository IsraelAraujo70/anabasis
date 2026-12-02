import { Module } from '@nestjs/common';
import { DatabaseModule } from '../database/database.module.js';
import { MailerClient } from './mailer.client.js';
import { NotificationsRepo } from './notifications.repo.js';
import { NotificationsService } from './notifications.service.js';

@Module({
  imports: [DatabaseModule],
  providers: [NotificationsRepo, NotificationsService, MailerClient],
  exports: [NotificationsService],
})
export class NotificationsModule {}
