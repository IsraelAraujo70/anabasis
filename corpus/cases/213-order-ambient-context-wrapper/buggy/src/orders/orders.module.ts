import { Module } from '@nestjs/common';
import { DatabaseModule } from '../database/database.module.js';
import { NotifierClient } from './notifier.client.js';
import { OrdersController } from './orders.controller.js';
import { OrdersRepo } from './orders.repo.js';
import { OrdersService } from './orders.service.js';

@Module({
  imports: [DatabaseModule],
  controllers: [OrdersController],
  providers: [OrdersRepo, OrdersService, NotifierClient],
})
export class OrdersModule {}
