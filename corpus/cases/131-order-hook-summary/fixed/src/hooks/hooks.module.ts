import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { AuditWriter } from './audit.writer.js';
import { OrderHooksService } from './order-hooks.service.js';
import { WebhookClient } from './webhook.client.js';

@Module({
  imports: [PrismaModule],
  providers: [WebhookClient, AuditWriter, OrderHooksService],
  exports: [OrderHooksService, WebhookClient],
})
export class HooksModule {}
