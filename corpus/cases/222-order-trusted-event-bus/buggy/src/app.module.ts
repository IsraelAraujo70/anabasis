import { Module } from '@nestjs/common';
import { OrdersModule } from './orders/orders.module.js';
import { WebhooksModule } from './webhooks/webhooks.module.js';

@Module({
  imports: [OrdersModule, WebhooksModule],
})
export class AppModule {}
